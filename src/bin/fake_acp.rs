// SPDX-License-Identifier: Apache-2.0

//! Tiny ACP agent used by `cargo test`. Not installed.

use serde_json::{json, Value};
use std::io::{self, BufRead, Write};
use std::thread;
use std::time::Duration;

fn main() {
    let stdin = io::stdin();
    let mut reader = stdin.lock();
    let mut stdout = io::stdout();
    loop {
        let Some(message) = read_message(&mut reader) else {
            break;
        };
        let method = message.get("method").and_then(Value::as_str).unwrap_or("");
        let id = message.get("id").cloned();
        match method {
            "initialize" => {
                respond(
                    &mut stdout,
                    &id,
                    json!({
                        "protocolVersion": 1,
                        "agentInfo": {"name": "fake-acp", "version": "0"},
                        "agentCapabilities": {},
                        "authMethods": []
                    }),
                );
            }
            "session/new" => {
                respond(&mut stdout, &id, json!({"sessionId": "sess-demo"}));
            }
            "session/prompt" => {
                script(&mut reader, &mut stdout, &id);
            }
            "session/cancel" => {}
            _ => {
                if id.is_some() {
                    write_line(
                        &mut stdout,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {"code": -32601, "message": "unknown method"}
                        }),
                    );
                }
            }
        }
    }
}

fn script(reader: &mut impl BufRead, stdout: &mut impl Write, prompt_id: &Option<Value>) {
    notify(
        stdout,
        json!({
            "sessionId": "sess-demo",
            "update": {
                "sessionUpdate": "agent_thought_chunk",
                "content": {"type": "text", "text": "Looking at the notes. "}
            }
        }),
    );
    notify(
        stdout,
        json!({
            "sessionId": "sess-demo",
            "update": {
                "sessionUpdate": "agent_thought_chunk",
                "content": {"type": "text", "text": "I should read notes.md first."}
            }
        }),
    );
    notify(
        stdout,
        json!({
            "sessionId": "sess-demo",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "call-1",
                "title": "Read notes.md",
                "name": "read_file",
                "kind": "read",
                "status": "pending",
                "rawInput": {"path": "notes.md"}
            }
        }),
    );
    write_line(
        stdout,
        &json!({
            "jsonrpc": "2.0",
            "id": 50,
            "method": "session/request_permission",
            "params": {
                "sessionId": "sess-demo",
                "toolCall": {"toolCallId": "call-1", "title": "Read notes.md"},
                "options": [
                    {"optionId": "allow", "name": "Allow", "kind": "allow_once"},
                    {"optionId": "deny", "name": "Deny", "kind": "reject_once"}
                ]
            }
        }),
    );
    let _reply = read_message(reader);
    thread::sleep(Duration::from_millis(30));
    notify(
        stdout,
        json!({
            "sessionId": "sess-demo",
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "call-1",
                "status": "in_progress"
            }
        }),
    );
    notify(
        stdout,
        json!({
            "sessionId": "sess-demo",
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "call-1",
                "status": "completed",
                "rawOutput": {"text": "3 lines"}
            }
        }),
    );
    notify(
        stdout,
        json!({
            "sessionId": "sess-demo",
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": "Notes loaded.\n\n```\nready\n```\n"}
            }
        }),
    );
    respond(stdout, prompt_id, json!({"stopReason": "end_turn"}));
}

fn notify(stdout: &mut impl Write, params: Value) {
    write_line(
        stdout,
        &json!({"jsonrpc": "2.0", "method": "session/update", "params": params}),
    );
}

fn respond(stdout: &mut impl Write, id: &Option<Value>, result: Value) {
    write_line(
        stdout,
        &json!({"jsonrpc": "2.0", "id": id, "result": result}),
    );
}

fn write_line(stdout: &mut impl Write, value: &Value) {
    let _ = writeln!(stdout, "{value}");
    let _ = stdout.flush();
}

fn read_message(reader: &mut impl BufRead) -> Option<Value> {
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line).ok()? == 0 {
            return None;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        return serde_json::from_str(trimmed).ok();
    }
}
