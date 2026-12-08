// SPDX-License-Identifier: Apache-2.0

//! ACP client over stdio.
//!
//! Frames are newline-delimited JSON-RPC. A `Content-Length` header is accepted
//! on the way in, because a few agents use it; Lumen always writes one JSON
//! object per line. Tool calls are reported by the agent (Grok Build and Hermes
//! both execute them) and shown with status and elapsed time.

use super::{apply_model_arg, capture_stderr, spawn_driver, HarnessDriver, StderrLog};
use crate::config::EndpointConfig;
use crate::events::{
    summarize_json, text_of, truncate, AgentEvent, PermissionOption, PromptCmd, SessionLaunch,
    AUTH_HINT,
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

struct ModelSync {
    reported: String,
    /// Prompt waiting for a model switch to finish.
    queued: Option<(String, crate::launch::RequestParams)>,
    /// Model id the window asked for.
    requested: String,
    /// True once the UI has been told it can send a prompt.
    ready: bool,
    /// Use `session/set_config_option` when the agent advertised one.
    use_config: bool,
    config_id: String,
    /// OpenCode takes a bare string. The spec takes `{ type, value }`.
    string_value: bool,
    /// True after a config-option call failed and we tried `session/set_model`.
    tried_legacy: bool,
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

/// Signals the remote harness after the local ssh child is gone.
struct RemoteKill(Vec<String>);

impl Drop for RemoteKill {
    fn drop(&mut self) {
        crate::launch::detach_stop(std::mem::take(&mut self.0));
    }
}

pub async fn collect_one_turn(
    command: &[String],
    work_dir: &Path,
    prompt: &str,
) -> Result<Vec<AgentEvent>, String> {
    let launch = SessionLaunch {
        command: command.to_vec(),
        work_dir: work_dir.to_path_buf(),
        always_approve: true,
        ..SessionLaunch::default()
    };
    let events = drive_turn(launch, prompt).await;
    if let Some(AgentEvent::Error(message)) = events.iter().find(|event| {
        matches!(event, AgentEvent::Error(_))
            && !events.iter().any(|event| {
                matches!(event, AgentEvent::TurnFinished { stop_reason } if stop_reason == "end_turn")
            })
    }) {
        return Err(message.clone());
    }
    if events.iter().any(|event| {
        matches!(
            event,
            AgentEvent::TurnFinished { .. } | AgentEvent::Exited { .. }
        )
    }) {
        return Ok(events);
    }
    Err("timed out waiting for the agent".into())
}

/// Run one prompt and return every event, including a failure and stderr.
pub async fn drive_turn(launch: SessionLaunch, prompt: &str) -> Vec<AgentEvent> {
    let model = launch.model.clone();
    let endpoint = EndpointConfig {
        id: launch.endpoint_id.clone(),
        label: launch.endpoint_id.clone(),
        base_url: if launch.base_url.is_empty() {
            EndpointConfig::fallback().base_url
        } else {
            launch.base_url.clone()
        },
        ..EndpointConfig::fallback()
    };
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
    let (ev_tx, mut ev_rx) = tokio::sync::mpsc::unbounded_channel();
    Box::new(AcpHarness).start(launch, cmd_rx, ev_tx);
    let mut events = Vec::new();
    let mut sent = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    loop {
        let event = match tokio::time::timeout_at(deadline, ev_rx.recv()).await {
            Ok(Some(event)) => event,
            _ => break,
        };
        let stop = matches!(
            event,
            AgentEvent::Exited { .. } | AgentEvent::TurnFinished { .. }
        );
        let ready = matches!(event, AgentEvent::Ready);
        let failed = matches!(event, AgentEvent::Error(_));
        events.push(event);
        if ready && !sent {
            sent = true;
            if cmd_tx
                .send(PromptCmd::User {
                    text: prompt.to_string(),
                    model: model.clone(),
                    endpoint: endpoint.clone(),
                    request: crate::launch::RequestParams::default(),
                })
                .is_err()
            {
                break;
            }
        }
        if stop || (failed && sent) {
            let _ = cmd_tx.send(PromptCmd::Shutdown);
            let _ = tokio::time::timeout(Duration::from_millis(500), async {
                while let Some(event) = ev_rx.recv().await {
                    let done = matches!(event, AgentEvent::Exited { .. });
                    events.push(event);
                    if done {
                        break;
                    }
                }
            })
            .await;
            break;
        }
        if failed && !sent {
            break;
        }
    }
    events
}

async fn run_acp(
    launch: SessionLaunch,
    mut cmds: UnboundedReceiver<PromptCmd>,
    events: UnboundedSender<AgentEvent>,
) -> Result<Option<i32>, String> {
    let remote = !launch.remote_host.is_empty();
    if launch.command.is_empty() {
        return Err(if remote {
            "command missing".into()
        } else {
            "harness command is empty".into()
        });
    }
    let model_argv = apply_model_arg(
        &launch.command,
        launch.model_arg.as_deref(),
        &launch.model,
        &launch.endpoint_id,
        &launch.base_url,
    );
    if model_argv.is_empty() {
        return Err(if remote {
            "command missing".into()
        } else {
            "harness command is empty".into()
        });
    }
    let (argv, cwd, local_env) = if remote {
        let wrapped = crate::launch::ssh_stdio(
            &launch.remote_host,
            &model_argv,
            &launch.work_dir.to_string_lossy(),
            &launch.env,
        )?;
        (
            wrapped,
            std::env::temp_dir(),
            std::collections::BTreeMap::new(),
        )
    } else {
        let cwd = std::path::absolute(&launch.work_dir).unwrap_or_else(|_| launch.work_dir.clone());
        (model_argv, cwd, launch.env.clone())
    };
    let mut command = Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .current_dir(&cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (key, value) in &local_env {
        if crate::config::is_env_name(key) {
            command.env(key, value);
        }
    }
    #[cfg(unix)]
    {
        command.process_group(0);
    }
    let mut child = command.spawn().map_err(|err| {
        let raw = format!("could not start {}: {err}", argv[0]);
        crate::launch::explain_ssh(&raw).unwrap_or(raw)
    })?;
    let _remote_kill = RemoteKill(if remote {
        launch.remote_stop.clone()
    } else {
        Vec::new()
    });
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
    let stderr_log = std::sync::Arc::new(StderrLog::new());
    let stderr_task = stderr_log.clone();
    tokio::spawn(async move {
        capture_stderr(stderr, stderr_task).await;
    });

    let mut next_id: i64 = 1;
    let mut pending: HashMap<i64, &'static str> = HashMap::new();
    let mut session_id: Option<String> = None;
    let mut tool_started: HashMap<String, Instant> = HashMap::new();
    let mut perm_seq: u64 = 1;
    let mut perms: Vec<PermWait> = Vec::new();
    let mut models = ModelSync {
        reported: String::new(),
        queued: None,
        requested: launch.model.clone(),
        ready: false,
        use_config: false,
        config_id: "model".into(),
        string_value: false,
        tried_legacy: false,
    };
    let mut closed_by_client = false;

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
                    "terminal": false,
                    "_meta": {"parameterizedModelPicker": true}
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
                            &mut models,
                        ).await? {
                            let message = match finish_early(&events, &stderr_log, &err).await {
                                Err(message) => message,
                                Ok(()) => err,
                            };
                            let _ = events.send(AgentEvent::Error(crate::redact::redact(&message)));
                            let code = match guard.child.take() {
                                Some(child) => reap(child).await,
                                None => None,
                            };
                            return Ok(code);
                        }
                    }
                }
            }
            cmd = cmds.recv() => {
                match cmd {
                    None | Some(PromptCmd::Shutdown) => {
                        closed_by_client = true;
                        break;
                    }
                    Some(PromptCmd::Cancel) => {
                        if remote {
                            if let Some(session_id) = &session_id {
                                let _ = write_msg(
                                    &mut stdin,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "method": "session/cancel",
                                        "params": {"sessionId": session_id}
                                    }),
                                )
                                .await;
                            }
                            let _ = events.send(AgentEvent::TurnFinished {
                                stop_reason: "cancelled".into(),
                            });
                            closed_by_client = true;
                            break;
                        }
                        if session_id.is_none() {
                            closed_by_client = true;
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
                    Some(PromptCmd::User { text, model, request, .. }) => {
                        let Some(session) = session_id.clone() else {
                            let _ = events.send(AgentEvent::Error(
                                "the harness has no session yet".into(),
                            ));
                            let _ = events.send(AgentEvent::TurnFinished {
                                stop_reason: "error".into(),
                            });
                            continue;
                        };
                        if !model.is_empty() && model != models.reported {
                            models.queued = Some((text, request));
                            models.requested = model.clone();
                            send_model_switch(&mut stdin, &mut next_id, &mut pending, &session, &models).await?;
                            continue;
                        }
                        send_prompt(&mut stdin, &mut next_id, &mut pending, &session, &text, &request).await?;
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

    let unexpected = !closed_by_client && (prompt_outstanding(&pending) || !models.ready);
    let code = match guard.child.take() {
        Some(child) => reap(child).await,
        None => None,
    };
    let _ = emit_stderr(&events, &stderr_log).await;
    if unexpected {
        let message = crate::launch::explain_ssh(&stderr_log.snapshot())
            .unwrap_or_else(|| "The harness exited before answering.".into());
        let _ = events.send(AgentEvent::Error(crate::redact::redact(&message)));
    }
    Ok(code)
}

async fn reap(mut child: tokio::process::Child) -> Option<i32> {
    match tokio::time::timeout(std::time::Duration::from_millis(400), child.wait()).await {
        Ok(Ok(status)) => status.code(),
        _ => {
            stop_child(child).await;
            None
        }
    }
}

fn prompt_outstanding(pending: &HashMap<i64, &'static str>) -> bool {
    pending.values().any(|kind| *kind == "prompt")
}

fn current_model_id(result: &Value) -> String {
    result
        .pointer("/models/currentModelId")
        .and_then(Value::as_str)
        .or_else(|| result.pointer("/_meta/model/Ok").and_then(Value::as_str))
        .or_else(|| {
            result
                .pointer("/_meta/x.ai/sessionDetail/currentModelId")
                .and_then(Value::as_str)
        })
        .unwrap_or("")
        .to_string()
}

async fn send_model_switch(
    stdin: &mut BufWriter<ChildStdin>,
    next_id: &mut i64,
    pending: &mut HashMap<i64, &'static str>,
    session: &str,
    models: &ModelSync,
) -> Result<(), String> {
    if models.use_config {
        send_set_config(
            stdin,
            next_id,
            pending,
            session,
            &models.config_id,
            &models.requested,
            models.string_value,
        )
        .await
    } else {
        send_set_model(stdin, next_id, pending, session, &models.requested).await
    }
}

async fn send_set_config(
    stdin: &mut BufWriter<ChildStdin>,
    next_id: &mut i64,
    pending: &mut HashMap<i64, &'static str>,
    session: &str,
    config_id: &str,
    model: &str,
    string_value: bool,
) -> Result<(), String> {
    let id = *next_id;
    *next_id += 1;
    let value = if string_value {
        json!(model)
    } else {
        json!({"type": "id", "value": model})
    };
    write_msg(
        stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "session/set_config_option",
            "params": {"sessionId": session, "configId": config_id, "value": value}
        }),
    )
    .await?;
    pending.insert(id, "session/set_config_option");
    Ok(())
}

async fn send_set_model(
    stdin: &mut BufWriter<ChildStdin>,
    next_id: &mut i64,
    pending: &mut HashMap<i64, &'static str>,
    session: &str,
    model: &str,
) -> Result<(), String> {
    let id = *next_id;
    *next_id += 1;
    write_msg(
        stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "session/set_model",
            "params": {"sessionId": session, "modelId": model}
        }),
    )
    .await?;
    pending.insert(id, "session/set_model");
    Ok(())
}

fn note_catalog(result: &Value, models: &mut ModelSync, events: &UnboundedSender<AgentEvent>) {
    let catalog = crate::models::session_models(result);
    if !catalog.models.is_empty() {
        let _ = events.send(AgentEvent::NativeModels {
            models: catalog
                .models
                .iter()
                .map(|model| (model.id.clone(), model.name.clone()))
                .collect(),
        });
    }
    if !catalog.current.is_empty() {
        models.reported = catalog.current;
    }
    if let crate::models::ModelSwitch::Config {
        config_id,
        string_value,
    } = catalog.switch
    {
        if !catalog.models.is_empty() {
            models.use_config = true;
            models.config_id = config_id;
            models.string_value = string_value;
        }
    }
    // Always ask for the selected id. An id that is missing from the catalog
    // is still sent: skipping it left the agent on its default while the
    // window showed the selection. The label uses only an id the agent returns.
    let want = models.requested.trim();
    models.ready = want.is_empty() || want == models.reported;
}

async fn settle_model(
    stdin: &mut BufWriter<ChildStdin>,
    next_id: &mut i64,
    pending: &mut HashMap<i64, &'static str>,
    session_id: &Option<String>,
    models: &mut ModelSync,
    events: &UnboundedSender<AgentEvent>,
) -> Result<(), String> {
    let _ = events.send(AgentEvent::SessionModel {
        requested: models.requested.clone(),
        reported: models.reported.clone(),
    });
    if let Some((text, request)) = models.queued.take() {
        if let Some(session) = session_id.clone() {
            send_prompt(stdin, next_id, pending, &session, &text, &request).await?;
        }
    } else {
        models.ready = true;
        let _ = events.send(AgentEvent::Ready);
    }
    Ok(())
}

async fn send_prompt(
    stdin: &mut BufWriter<ChildStdin>,
    next_id: &mut i64,
    pending: &mut HashMap<i64, &'static str>,
    session: &str,
    text: &str,
    request: &crate::launch::RequestParams,
) -> Result<(), String> {
    let id = *next_id;
    *next_id += 1;
    let mut params = json!({
        "sessionId": session,
        "prompt": [{"type": "text", "text": text}]
    });
    if let Some(meta) = request.acp_meta() {
        params["_meta"] = meta;
    }
    write_msg(
        stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "session/prompt",
            "params": params
        }),
    )
    .await?;
    pending.insert(id, "prompt");
    Ok(())
}

async fn emit_stderr(events: &UnboundedSender<AgentEvent>, log: &StderrLog) -> bool {
    log.wait_closed().await;
    let tail = log.snapshot();
    if tail.is_empty() {
        return false;
    }
    events.send(AgentEvent::Stderr(tail)).is_ok()
}

async fn finish_early(
    events: &UnboundedSender<AgentEvent>,
    log: &StderrLog,
    message: &str,
) -> Result<(), String> {
    let _ = emit_stderr(events, log).await;
    let message =
        crate::launch::explain_ssh(&log.snapshot()).unwrap_or_else(|| message.to_string());
    Err(message)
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
    models: &mut ModelSync,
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
        if kind == "session/set_config_option" && !models.tried_legacy {
            let code = err.get("code").and_then(Value::as_i64).unwrap_or(0);
            if code == -32601 || code == -32602 {
                models.tried_legacy = true;
                models.use_config = false;
                if let Some(session) = session_id.clone() {
                    send_set_model(stdin, next_id, pending, &session, &models.requested).await?;
                    return Ok(None);
                }
            }
        }
        if kind == "session/set_model" || kind == "session/set_config_option" {
            settle_model(stdin, next_id, pending, session_id, models, events).await?;
            return Ok(None);
        }
        let fatal = matches!(kind, "initialize" | "session/new");
        let text = if is_auth(err) {
            AUTH_HINT.to_string()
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
            *session_id = Some(id.clone());
            note_catalog(&result, models, events);
            if models.reported.is_empty() {
                models.reported = current_model_id(&result);
            }
            if models.ready {
                settle_model(stdin, next_id, pending, session_id, models, events).await?;
            } else {
                send_model_switch(stdin, next_id, pending, &id, models).await?;
            }
        }
        "session/set_model" | "session/set_config_option" => {
            let catalog = crate::models::session_models(&result);
            if !catalog.models.is_empty() {
                let _ = events.send(AgentEvent::NativeModels {
                    models: catalog
                        .models
                        .iter()
                        .map(|model| (model.id.clone(), model.name.clone()))
                        .collect(),
                });
            }
            let echoed = current_model_id(&result);
            if !catalog.current.is_empty() {
                models.reported = catalog.current;
            } else if !echoed.is_empty() {
                models.reported = echoed;
            }
            settle_model(stdin, next_id, pending, session_id, models, events).await?;
        }
        "prompt" => {
            if let Some((input_tokens, output_tokens)) = crate::events::usage_counts(&result) {
                let _ = events.send(AgentEvent::Usage {
                    input_tokens,
                    output_tokens,
                });
            }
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

#[cfg(test)]
mod tests {
    use super::{note_catalog, ModelSync};
    use serde_json::json;

    fn sync(requested: &str) -> ModelSync {
        ModelSync {
            reported: String::new(),
            queued: None,
            requested: requested.into(),
            ready: false,
            use_config: false,
            config_id: String::new(),
            string_value: false,
            tried_legacy: false,
        }
    }

    #[test]
    fn a_model_missing_from_the_catalog_is_still_requested() {
        let result = json!({
            "configOptions": [{
                "id": "model",
                "category": "model",
                "currentValue": "opencode/big-pickle",
                "options": [{
                    "value": "opencode/big-pickle",
                    "name": "opencode/big-pickle"
                }]
            }]
        });
        let mut models = sync("grok-4");
        let (events, _rx) = tokio::sync::mpsc::unbounded_channel();
        note_catalog(&result, &mut models, &events);
        assert!(!models.ready, "the selected id has to be sent");
        assert!(models.use_config);
        assert!(models.string_value);
        assert_eq!(models.reported, "opencode/big-pickle");
    }

    #[test]
    fn a_matching_report_does_not_send_another_switch() {
        let result = json!({
            "models": {
                "currentModelId": "inkling",
                "availableModels": [{"modelId": "inkling", "name": "Inkling"}]
            }
        });
        let mut models = sync("inkling");
        let (events, _rx) = tokio::sync::mpsc::unbounded_channel();
        note_catalog(&result, &mut models, &events);
        assert!(models.ready);
        assert_eq!(models.reported, "inkling");
    }
}
