// SPDX-License-Identifier: Apache-2.0

//! ACP client over stdio.
//!
//! Frames are newline-delimited JSON-RPC. A `Content-Length` header is accepted
//! on the way in, because a few agents use it; Lumen always writes one JSON
//! object per line. Tool calls are reported by the agent (Grok Build and Hermes
//! both execute them) and shown with status and elapsed time.

use super::{spawn_driver, stderr_status, HarnessDriver};
use crate::config::EndpointConfig;
use crate::events::{
    summarize_json, text_of, truncate, AgentEvent, PermissionOption, PromptCmd, SessionLaunch,
};
use crate::redact::redact;
use crate::server::{force_kill, stop_child};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, BufWriter};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

pub struct AcpHarness;

impl HarnessDriver for AcpHarness {
    fn start(
        self: Box<Self>,
        launch: SessionLaunch,
        cmds: UnboundedReceiver<PromptCmd>,
        events: UnboundedSender<AgentEvent>,
    ) {
        spawn_driver(events.clone(), run_acp(launch, cmds, events));
    }
}

enum Incoming {
    Msg(Value),
    Bad(String),
    End,
}

struct PermWait {
    key: u64,
    rpc_id: Value,
}

struct Guard {
    child: Option<Child>,
}

impl Drop for Guard {
    fn drop(&mut self) {
        if let Some(child) = self.child.as_mut() {
            force_kill(child);
        }
    }
}

pub async fn collect_one_turn(
    command: &[String],
    work_dir: &Path,
    prompt: &str,
) -> Result<Vec<AgentEvent>, String> {
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
    let (ev_tx, mut ev_rx) = tokio::sync::mpsc::unbounded_channel();
    let launch = SessionLaunch {
        command: command.to_vec(),
        work_dir: work_dir.to_path_buf(),
        always_approve: true,
        system_prompt: None,
    };
    Box::new(AcpHarness).start(launch, cmd_rx, ev_tx);
    let mut events = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    loop {
        let event = tokio::time::timeout_at(deadline, ev_rx.recv())
            .await
            .map_err(|_| "timed out waiting for the agent".to_string())?
            .ok_or_else(|| "agent closed the event stream".to_string())?;
        match event {
            AgentEvent::Ready => {
                cmd_tx
                    .send(PromptCmd::User {
                        text: prompt.to_string(),
                        model: String::new(),
                        endpoint: EndpointConfig::fallback(),
                    })
                    .map_err(|_| "agent command channel closed".to_string())?;
                events.push(AgentEvent::Ready);
            }
            AgentEvent::Error(message) => {
                events.push(AgentEvent::Error(message.clone()));
                let _ = cmd_tx.send(PromptCmd::Shutdown);
                return Err(message);
            }
            AgentEvent::TurnFinished { stop_reason } => {
                events.push(AgentEvent::TurnFinished { stop_reason });
                break;
            }
            other => {
                let stop = matches!(other, AgentEvent::Exited);
                events.push(other);
                if stop {
                    break;
                }
            }
        }
    }
    let _ = cmd_tx.send(PromptCmd::Shutdown);
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(event) = ev_rx.recv().await {
            if matches!(event, AgentEvent::Exited) {
                break;
            }
        }
    })
    .await;
    Ok(events)
}

async fn run_acp(
    launch: SessionLaunch,
    mut cmds: UnboundedReceiver<PromptCmd>,
    events: UnboundedSender<AgentEvent>,
) -> Result<(), String> {
    if launch.command.is_empty() {
        return Err("harness command is empty".into());
    }
    let cwd = std::path::absolute(&launch.work_dir).unwrap_or_else(|_| launch.work_dir.clone());
    let mut command = Command::new(&launch.command[0]);
    command
        .args(&launch.command[1..])
        .current_dir(&cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    {
        command.process_group(0);
    }
    let mut child = command
        .spawn()
        .map_err(|err| format!("could not start {}: {err}", launch.command[0]))?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| "harness stdin was not piped".to_string())?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "harness stdout was not piped".to_string())?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "harness stderr was not piped".to_string())?;
    let mut guard = Guard { child: Some(child) };
    let mut stdin = BufWriter::new(stdin);

    let (msg_tx, mut msg_rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        read_stdout(stdout, msg_tx).await;
    });
    let status_tx = events.clone();
    tokio::spawn(async move {
        stderr_status(stderr, status_tx).await;
    });

    let mut next_id: i64 = 1;
    let mut pending: HashMap<i64, &'static str> = HashMap::new();
    let mut session_id: Option<String> = None;
    let mut tool_started: HashMap<String, Instant> = HashMap::new();
    let mut perm_seq: u64 = 1;
    let mut perms: Vec<PermWait> = Vec::new();

    let init_id = next_id;
    next_id += 1;
    write_msg(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": init_id,
            "method": "initialize",
            "params": {
                "protocolVersion": 1,
                "clientInfo": {"name": "lumen", "version": env!("CARGO_PKG_VERSION")},
                "clientCapabilities": {
                    "fs": {"readTextFile": false, "writeTextFile": false},
                    "terminal": false
                }
            }
        }),
    )
    .await?;
    pending.insert(init_id, "initialize");

    loop {
        tokio::select! {
            incoming = msg_rx.recv() => {
                match incoming {
                    None | Some(Incoming::End) => break,
                    Some(Incoming::Bad(message)) => {
                        return Err(message);
                    }
                    Some(Incoming::Msg(message)) => {
                        if let Some(err) = handle_message(
                            message,
                            &mut stdin,
                            &events,
                            &cwd,
                            launch.always_approve,
                            &mut next_id,
                            &mut pending,
                            &mut session_id,
                            &mut tool_started,
                            &mut perm_seq,
                            &mut perms,
                        ).await? {
                            return Err(err);
                        }
                    }
                }
            }
            cmd = cmds.recv() => {
                match cmd {
                    None | Some(PromptCmd::Shutdown) => break,
                    Some(PromptCmd::Cancel) => {
                        if session_id.is_none() {
                            break;
                        }
                        if let Some(session_id) = &session_id {
                            write_msg(&mut stdin, &json!({
                                "jsonrpc": "2.0",
                                "method": "session/cancel",
                                "params": {"sessionId": session_id}
                            })).await?;
                        }
                    }
                    Some(PromptCmd::User { text, .. }) => {
                        let Some(session_id) = &session_id else {
                            let _ = events.send(AgentEvent::Error(
                                "the harness has no session yet".into(),
                            ));
                            let _ = events.send(AgentEvent::TurnFinished {
                                stop_reason: "error".into(),
                            });
                            continue;
                        };
                        let id = next_id;
                        next_id += 1;
                        write_msg(&mut stdin, &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "method": "session/prompt",
                            "params": {
                                "sessionId": session_id,
                                "prompt": [{"type": "text", "text": text}]
                            }
                        })).await?;
                        pending.insert(id, "prompt");
                    }
                    Some(PromptCmd::Permission { request_key, option_id }) => {
                        if let Some(pos) = perms.iter().position(|item| item.key == request_key) {
                            let wait = perms.remove(pos);
                            respond_permission(&mut stdin, &wait.rpc_id, Some(&option_id)).await?;
                        }
                    }
                }
            }
        }
    }

    if let Some(child) = guard.child.take() {
        stop_child(child).await;
    }
    Ok(())
}

async fn handle_message(
    message: Value,
    stdin: &mut BufWriter<ChildStdin>,
    events: &UnboundedSender<AgentEvent>,
    cwd: &Path,
    always_approve: bool,
    next_id: &mut i64,
    pending: &mut HashMap<i64, &'static str>,
    session_id: &mut Option<String>,
    tool_started: &mut HashMap<String, Instant>,
    perm_seq: &mut u64,
    perms: &mut Vec<PermWait>,
) -> Result<Option<String>, String> {
    if let Some(method) = message.get("method").and_then(Value::as_str) {
        if message.get("id").is_some() && !message.get("id").unwrap().is_null() {
            handle_request(
                method,
                message.get("id").cloned().unwrap_or(Value::Null),
                message.get("params").cloned().unwrap_or(Value::Null),
                stdin,
                events,
                always_approve,
                perm_seq,
                perms,
            )
            .await?;
        } else if method == "session/update" {
            if let Some(update) = message
                .get("params")
                .and_then(|params| params.get("update"))
            {
                apply_update(update, events, tool_started);
            }
        }
        return Ok(None);
    }

    let Some(id) = message.get("id").and_then(Value::as_i64) else {
        return Ok(None);
    };
    let kind = pending.remove(&id).unwrap_or("response");
    if let Some(err) = message.get("error") {
        let fatal = matches!(kind, "initialize" | "session/new");
        let text = if is_auth(err) {
            "This harness requires authentication. Sign in with its own command, then try again. Lumen does not collect API keys.".to_string()
        } else {
            let detail = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("the harness returned an error");
            redact(&truncate(detail, 180))
        };
        if fatal {
            return Ok(Some(text));
        }
        let _ = events.send(AgentEvent::Error(text));
        if kind == "prompt" {
            let _ = events.send(AgentEvent::TurnFinished {
                stop_reason: "error".into(),
            });
        }
        return Ok(None);
    }
    let result = message.get("result").cloned().unwrap_or(Value::Null);
    match kind {
        "initialize" => {
            let id = *next_id;
            *next_id += 1;
            let mut params = json!({
                "cwd": cwd.display().to_string(),
                "mcpServers": [],
            });
            if always_approve {
                params["_meta"] = json!({"yoloMode": true});
            }
            write_msg(
                stdin,
                &json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "method": "session/new",
                    "params": params
                }),
            )
            .await?;
            pending.insert(id, "session/new");
            let _ = result;
        }
        "session/new" => {
            let id = result
                .get("sessionId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if id.is_empty() {
                return Ok(Some("the harness did not return a session id".into()));
            }
            *session_id = Some(id);
            let _ = events.send(AgentEvent::Ready);
        }
        "prompt" => {
            let stop = result
                .get("stopReason")
                .and_then(Value::as_str)
                .unwrap_or("end_turn");
            let _ = events.send(AgentEvent::TurnFinished {
                stop_reason: stop.to_string(),
            });
        }
        _ => {}
    }
    Ok(None)
}

async fn handle_request(
    method: &str,
    id: Value,
    params: Value,
    stdin: &mut BufWriter<ChildStdin>,
    events: &UnboundedSender<AgentEvent>,
    always_approve: bool,
    perm_seq: &mut u64,
    perms: &mut Vec<PermWait>,
) -> Result<(), String> {
    if method == "session/request_permission" {
        let (title, options) = parse_permission(&params);
        if always_approve {
            let choice = pick_option(&options, true);
            respond_permission(stdin, &id, choice).await?;
            return Ok(());
        }
        let key = *perm_seq;
        *perm_seq += 1;
        perms.push(PermWait { key, rpc_id: id });
        let _ = events.send(AgentEvent::Permission {
            request_key: key,
            title,
            options,
        });
        return Ok(());
    }
    write_msg(
        stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": -32601, "message": "method not supported by this client"}
        }),
    )
    .await
}

fn parse_permission(params: &Value) -> (String, Vec<PermissionOption>) {
    let tool = params.get("toolCall");
    let title = tool
        .and_then(|item| item.get("title"))
        .and_then(Value::as_str)
        .or_else(|| {
            tool.and_then(|item| item.get("name"))
                .and_then(Value::as_str)
        })
        .unwrap_or("tool")
        .to_string();
    let options = params
        .get("options")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    Some(PermissionOption {
                        id: item.get("optionId")?.as_str()?.to_string(),
                        label: item
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("option")
                            .to_string(),
                        kind: item
                            .get("kind")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    (title, options)
}

fn pick_option(options: &[PermissionOption], allow: bool) -> Option<&str> {
    let preferred: &[&str] = if allow {
        &["allow_once", "allow_always"]
    } else {
        &["reject_once", "reject_always"]
    };
    for kind in preferred {
        if let Some(option) = options.iter().find(|option| option.kind == *kind) {
            return Some(option.id.as_str());
        }
    }
    let prefix = if allow { "allow" } else { "reject" };
    options
        .iter()
        .find(|option| option.kind.starts_with(prefix))
        .map(|option| option.id.as_str())
}

async fn respond_permission(
    stdin: &mut BufWriter<ChildStdin>,
    id: &Value,
    option_id: Option<&str>,
) -> Result<(), String> {
    let outcome = match option_id {
        Some(option_id) => json!({"outcome": "selected", "optionId": option_id}),
        None => json!({"outcome": "cancelled"}),
    };
    write_msg(
        stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {"outcome": outcome}
        }),
    )
    .await
}

fn apply_update(
    update: &Value,
    events: &UnboundedSender<AgentEvent>,
    tool_started: &mut HashMap<String, Instant>,
) {
    let kind = update
        .get("sessionUpdate")
        .and_then(Value::as_str)
        .unwrap_or("");
    match kind {
        "agent_thought_chunk" => {
            let text = text_of(update.get("content").unwrap_or(&Value::Null));
            if !text.is_empty() {
                let _ = events.send(AgentEvent::ReasoningDelta(text));
            }
        }
        "agent_message_chunk" => {
            let text = text_of(update.get("content").unwrap_or(&Value::Null));
            if !text.is_empty() {
                let _ = events.send(AgentEvent::MessageDelta(text));
            }
        }
        "tool_call" | "tool_call_update" => {
            let id = update
                .get("toolCallId")
                .and_then(Value::as_str)
                .unwrap_or("tool")
                .to_string();
            let started = tool_started.entry(id.clone()).or_insert_with(Instant::now);
            let status = update
                .get("status")
                .and_then(Value::as_str)
                .map(str::to_string);
            let elapsed = status.as_deref().and_then(|status| {
                matches!(status, "completed" | "failed").then(|| started.elapsed().as_millis())
            });
            let args = update.get("rawInput").map(summarize_json);
            let result = update
                .get("rawOutput")
                .map(summarize_json)
                .filter(|text| !text.is_empty());
            let _ = events.send(AgentEvent::ToolUpsert {
                id,
                name: update
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                title: update
                    .get("title")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                args_summary: args.filter(|text| !text.is_empty()),
                status,
                result_summary: result,
                elapsed_ms: elapsed,
            });
        }
        "notice" => {
            let title = update
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("notice");
            let detail = update
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("");
            let line = if detail.is_empty() {
                title.to_string()
            } else {
                format!("{title}: {detail}")
            };
            let _ = events.send(AgentEvent::Status(redact(&truncate(&line, 180))));
        }
        _ => {}
    }
}

fn is_auth(err: &Value) -> bool {
    if err.get("code").and_then(Value::as_i64) == Some(-32000) {
        return true;
    }
    err.get("message")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase()
        .contains("auth")
}

async fn write_msg(stdin: &mut BufWriter<ChildStdin>, message: &Value) -> Result<(), String> {
    let mut line = serde_json::to_vec(message).map_err(|err| err.to_string())?;
    line.push(b'\n');
    stdin
        .write_all(&line)
        .await
        .map_err(|_| "lost the harness stdin".to_string())?;
    stdin
        .flush()
        .await
        .map_err(|_| "lost the harness stdin".to_string())?;
    Ok(())
}

async fn read_stdout(stdout: tokio::process::ChildStdout, tx: UnboundedSender<Incoming>) {
    let mut reader = BufReader::new(stdout);
    loop {
        match next_frame(&mut reader).await {
            Ok(Some(bytes)) => {
                if bytes.len() > 8_000_000 {
                    let _ = tx.send(Incoming::Bad("agent message is too large".into()));
                    break;
                }
                match serde_json::from_slice::<Value>(&bytes) {
                    Ok(value) => {
                        if tx.send(Incoming::Msg(value)).is_err() {
                            break;
                        }
                    }
                    Err(_) => {
                        let _ = tx.send(Incoming::Bad(
                            "agent sent a message that was not JSON".into(),
                        ));
                        break;
                    }
                }
            }
            Ok(None) => {
                let _ = tx.send(Incoming::End);
                break;
            }
            Err(err) => {
                let _ = tx.send(Incoming::Bad(err));
                break;
            }
        }
    }
}

async fn next_frame(
    reader: &mut BufReader<tokio::process::ChildStdout>,
) -> Result<Option<Vec<u8>>, String> {
    loop {
        let mut line = String::new();
        let n = reader
            .read_line(&mut line)
            .await
            .map_err(|err| err.to_string())?;
        if n == 0 {
            return Ok(None);
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with('{') {
            return Ok(Some(trimmed.as_bytes().to_vec()));
        }
        if let Some(len) = trimmed
            .strip_prefix("Content-Length:")
            .or_else(|| trimmed.strip_prefix("content-length:"))
        {
            let len: usize = len
                .trim()
                .parse()
                .map_err(|_| "bad content length".to_string())?;
            loop {
                let mut header = String::new();
                if reader
                    .read_line(&mut header)
                    .await
                    .map_err(|err| err.to_string())?
                    == 0
                {
                    return Ok(None);
                }
                if header.trim().is_empty() {
                    break;
                }
            }
            let mut buf = vec![0u8; len];
            reader
                .read_exact(&mut buf)
                .await
                .map_err(|_| "truncated agent frame".to_string())?;
            return Ok(Some(buf));
        }
    }
}
