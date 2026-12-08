// SPDX-License-Identifier: Apache-2.0

//! OpenAI-compatible `/v1/models` and streaming chat completions.
//!
//! Reasoning is read from `reasoning_content`, `reasoning`, or `thinking`.
//! Tool-call deltas are assembled but not executed: plain chat has no harness.

use crate::config::{bearer, EndpointConfig};
use crate::events::{summarize_json, truncate, AgentEvent};
use crate::http_client::{exchange, get_text, join_url};
use crate::launch::RequestParams;
use crate::redact::redact;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
}

impl ChatMessage {
    fn to_json(&self) -> Value {
        json!({"role": self.role, "content": self.content})
    }
}

#[derive(Clone, Debug, Default)]
pub struct ParsedTool {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Clone, Debug, Default)]
pub struct ChatTurn {
    pub reasoning: String,
    pub content: String,
    pub tool_calls: Vec<ParsedTool>,
    pub finish_reason: Option<String>,
}

pub async fn list_models(endpoint: &EndpointConfig) -> Result<Vec<String>, String> {
    let token = bearer(endpoint)?;
    let url = join_url(&endpoint.base_url, "models");
    let text = get_text(&url, token.as_deref(), Duration::from_secs(4)).await?;
    parse_model_list(&text)
}

pub fn parse_model_list(text: &str) -> Result<Vec<String>, String> {
    let value: Value =
        serde_json::from_str(text).map_err(|_| "model list was not JSON".to_string())?;
    let Some(items) = value
        .get("data")
        .or_else(|| value.get("models"))
        .and_then(Value::as_array)
    else {
        return Err("model list has no data".into());
    };
    let mut models = Vec::new();
    for item in items {
        if let Some(id) = item.get("id").and_then(Value::as_str) {
            if !id.is_empty() {
                models.push(id.to_string());
            }
        } else if let Some(id) = item.as_str() {
            if !id.is_empty() {
                models.push(id.to_string());
            }
        }
    }
    Ok(models)
}

pub fn completion_body(model: &str, messages: &[ChatMessage], params: &RequestParams) -> Value {
    let mut messages: Vec<ChatMessage> = messages.to_vec();
    if let Some(prompt) = params.system_override() {
        if messages
            .first()
            .is_some_and(|message| message.role == "system")
        {
            messages[0].content = prompt.to_string();
        } else {
            messages.insert(
                0,
                ChatMessage {
                    role: "system".into(),
                    content: prompt.to_string(),
                },
            );
        }
    }
    let mut body = json!({
        "model": model,
        "stream": true,
        "messages": messages.iter().map(ChatMessage::to_json).collect::<Vec<_>>(),
    });
    if let Some(effort) = params.reasoning_value() {
        body["reasoning_effort"] = json!(effort);
        body["chat_template_kwargs"] = json!({"reasoning_effort": effort});
    }
    if let Some(value) = params.temperature {
        body["temperature"] = json!(value);
    }
    if let Some(value) = params.top_p {
        body["top_p"] = json!(value);
    }
    if let Some(value) = params.top_k {
        body["top_k"] = json!(value);
    }
    if let Some(value) = params.min_p {
        body["min_p"] = json!(value);
    }
    if let Some(value) = params.max_tokens {
        body["max_tokens"] = json!(value);
    }
    body
}

/// Cloud endpoints are asked for the usage object that already rides on the
/// stream. Local servers keep the body they already accept.
pub fn attach_stream_usage(body: &mut Value, base_url: &str) {
    if base_url.starts_with("https://") {
        body["stream_options"] = json!({"include_usage": true});
    }
}

pub async fn stream_chat(
    endpoint: &EndpointConfig,
    model: &str,
    messages: &[ChatMessage],
    params: &RequestParams,
    on_event: &mut (dyn FnMut(AgentEvent) + Send),
) -> Result<ChatTurn, String> {
    let token = bearer(endpoint)?;
    let url = join_url(&endpoint.base_url, "chat/completions");
    let mut body = completion_body(model, messages, params);
    attach_stream_usage(&mut body, &endpoint.base_url);
    let payload = serde_json::to_vec(&body).map_err(|err| err.to_string())?;

    let mut parser = SseParser::default();
    let mut raw = Vec::new();
    let result = {
        let parser = &mut parser;
        let raw = &mut raw;
        exchange(
            &url,
            "POST",
            token.as_deref(),
            Some(&payload),
            Duration::from_secs(900),
            |chunk| {
                raw.extend_from_slice(chunk);
                while let Some(pos) = raw.iter().position(|byte| *byte == b'\n') {
                    let mut line = raw.drain(..=pos).collect::<Vec<_>>();
                    line.pop();
                    if line.last() == Some(&b'\r') {
                        line.pop();
                    }
                    let line = String::from_utf8_lossy(&line);
                    parser.push_line(line.trim(), on_event)?;
                }
                if raw.len() > 8_000_000 {
                    return Err("stream line is too large".into());
                }
                Ok(())
            },
        )
        .await
    };
    if !raw.is_empty() {
        let line = String::from_utf8_lossy(&raw);
        parser.push_line(line.trim(), on_event)?;
    }
    result?;
    parser.finish(on_event);
    Ok(parser.into_turn())
}

#[derive(Default)]
struct ToolBuild {
    id: String,
    name: String,
    arguments: String,
    started: Option<Instant>,
}

#[derive(Default)]
struct SseParser {
    reasoning: String,
    content: String,
    tools: BTreeMap<u32, ToolBuild>,
    finish: Option<String>,
    done: bool,
}

impl SseParser {
    fn push_line(
        &mut self,
        line: &str,
        on_event: &mut (dyn FnMut(AgentEvent) + Send),
    ) -> Result<(), String> {
        if self.done || line.is_empty() || line.starts_with(':') {
            return Ok(());
        }
        let Some(data) = line.strip_prefix("data:") else {
            return Ok(());
        };
        let data = data.trim();
        if data == "[DONE]" {
            self.emit_tools_final(on_event);
            self.done = true;
            return Ok(());
        }
        let value: Value = match serde_json::from_str(data) {
            Ok(value) => value,
            Err(_) => return Ok(()),
        };
        if let Some(err) = value.get("error") {
            let message = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("the endpoint returned an error");
            return Err(redact(message));
        }
        if let Some((input_tokens, output_tokens)) = crate::events::usage_counts(&value) {
            on_event(AgentEvent::Usage {
                input_tokens,
                output_tokens,
            });
        }
        let Some(choice) = value
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|items| items.first())
        else {
            return Ok(());
        };
        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
            if !reason.is_empty() {
                self.finish = Some(reason.to_string());
            }
        }
        let delta = choice
            .get("delta")
            .or_else(|| choice.get("message"))
            .cloned()
            .unwrap_or(Value::Null);
        if let Some(text) = first_text(&delta, &["reasoning_content", "reasoning", "thinking"]) {
            if !text.is_empty() {
                self.reasoning.push_str(text);
                on_event(AgentEvent::ReasoningDelta(text.to_string()));
            }
        }
        if let Some(text) = delta.get("content").and_then(Value::as_str) {
            if !text.is_empty() {
                self.content.push_str(text);
                on_event(AgentEvent::MessageDelta(text.to_string()));
            }
        }
        if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
            for call in calls {
                self.absorb_tool(call, on_event);
            }
        }
        Ok(())
    }

    fn absorb_tool(&mut self, call: &Value, on_event: &mut (dyn FnMut(AgentEvent) + Send)) {
        let index = call.get("index").and_then(Value::as_u64).unwrap_or(0) as u32;
        let tool = self.tools.entry(index).or_default();
        if tool.started.is_none() {
            tool.started = Some(Instant::now());
        }
        if let Some(id) = call.get("id").and_then(Value::as_str) {
            if !id.is_empty() {
                tool.id = id.to_string();
            }
        }
        let function = call.get("function").cloned().unwrap_or(Value::Null);
        if let Some(name) = function.get("name").and_then(Value::as_str) {
            if !name.is_empty() {
                tool.name = name.to_string();
            }
        }
        if let Some(arguments) = function.get("arguments").and_then(Value::as_str) {
            tool.arguments.push_str(arguments);
        }
        if tool.id.is_empty() {
            tool.id = format!("tool-{index}");
        }
        let args = summarize_args(&tool.arguments);
        on_event(AgentEvent::ToolUpsert {
            id: tool.id.clone(),
            name: nonempty(&tool.name),
            title: nonempty(&tool.name),
            args_summary: nonempty(&args),
            status: Some("streaming".into()),
            result_summary: None,
            elapsed_ms: None,
        });
    }

    fn emit_tools_final(&mut self, on_event: &mut (dyn FnMut(AgentEvent) + Send)) {
        let tools: Vec<_> = self
            .tools
            .iter()
            .map(|(index, tool)| {
                (
                    *index,
                    tool.id.clone(),
                    tool.name.clone(),
                    tool.arguments.clone(),
                    tool.started,
                )
            })
            .collect();
        for (index, mut id, name, arguments, started) in tools {
            if id.is_empty() {
                id = format!("tool-{index}");
            }
            on_event(AgentEvent::ToolUpsert {
                id,
                name: nonempty(&name),
                title: nonempty(&name),
                args_summary: nonempty(&summarize_args(&arguments)),
                status: Some("proposed".into()),
                result_summary: Some("plain chat does not run tools".into()),
                elapsed_ms: started.map(|start| start.elapsed().as_millis()),
            });
        }
    }

    fn finish(&mut self, on_event: &mut (dyn FnMut(AgentEvent) + Send)) {
        if !self.done {
            self.emit_tools_final(on_event);
            self.done = true;
        }
        on_event(AgentEvent::TurnFinished {
            stop_reason: self.finish.clone().unwrap_or_else(|| "end_turn".into()),
        });
    }

    fn into_turn(self) -> ChatTurn {
        ChatTurn {
            reasoning: self.reasoning,
            content: self.content,
            tool_calls: self
                .tools
                .into_values()
                .map(|tool| ParsedTool {
                    id: tool.id,
                    name: tool.name,
                    arguments: tool.arguments,
                })
                .collect(),
            finish_reason: self.finish,
        }
    }
}

fn first_text<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a str> {
    for key in keys {
        if let Some(text) = value.get(*key).and_then(Value::as_str) {
            return Some(text);
        }
    }
    None
}

fn nonempty(text: &str) -> Option<String> {
    if text.is_empty() {
        None
    } else {
        Some(text.to_string())
    }
}

fn summarize_args(arguments: &str) -> String {
    if arguments.is_empty() {
        return String::new();
    }
    match serde_json::from_str::<Value>(arguments) {
        Ok(value) => summarize_json(&value),
        Err(_) => truncate(arguments, 180),
    }
}

#[cfg(test)]
mod tests {
    use super::{list_models, stream_chat};
    use crate::config::EndpointConfig;
    use crate::events::AgentEvent;
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn https_requests_ask_for_usage_and_counts_parse() {
        let mut body =
            super::completion_body("grok-4", &[], &crate::launch::RequestParams::default());
        super::attach_stream_usage(&mut body, "http://127.0.0.1:8080/v1");
        assert!(body.get("stream_options").is_none());
        super::attach_stream_usage(&mut body, "https://api.x.ai/v1");
        assert_eq!(body["stream_options"]["include_usage"], true);
        let counts = crate::events::usage_counts(&json!({
            "usage": {"prompt_tokens": 12, "completion_tokens": 4}
        }));
        assert_eq!(counts, Some((12, 4)));
        let acp = crate::events::usage_counts(&json!({
            "stopReason": "end_turn",
            "usage": {"inputTokens": 3, "outputTokens": 1}
        }));
        assert_eq!(acp, Some((3, 1)));
    }

    #[tokio::test]
    async fn fake_endpoint_streams_reasoning_and_a_tool_call() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    serve_one(socket).await;
                });
            }
        });

        let endpoint = EndpointConfig {
            id: "inkling".into(),
            label: "Inkling".into(),
            base_url: format!("http://127.0.0.1:{port}/v1"),
            ..EndpointConfig::fallback()
        };
        let models = list_models(&endpoint).await.unwrap();
        assert_eq!(models, vec!["inkling".to_string()]);

        let mut events = Vec::new();
        let mut params = crate::launch::RequestParams::default();
        params.reasoning = "low".into();
        params.temperature = Some(0.4);
        params.top_p = Some(0.9);
        params.top_k = Some(40);
        params.min_p = Some(0.05);
        params.max_tokens = Some(256);
        params.system_prompt = "Be brief.".into();
        let body = super::completion_body(
            "inkling",
            &[crate::openai::ChatMessage {
                role: "user".into(),
                content: "Read the notes.".into(),
            }],
            &params,
        );
        assert_eq!(body["reasoning_effort"], "low");
        assert_eq!(body["chat_template_kwargs"]["reasoning_effort"], "low");
        assert!((body["temperature"].as_f64().unwrap() - 0.4).abs() < 1e-5);
        assert!((body["top_p"].as_f64().unwrap() - 0.9).abs() < 1e-5);
        assert_eq!(body["top_k"], 40);
        assert!((body["min_p"].as_f64().unwrap() - 0.05).abs() < 1e-5);
        assert_eq!(body["max_tokens"], 256);
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["messages"][0]["content"], "Be brief.");
        let off = super::completion_body(
            "inkling",
            &[crate::openai::ChatMessage {
                role: "user".into(),
                content: "Hi".into(),
            }],
            &crate::launch::RequestParams::default(),
        );
        assert!(off.get("reasoning_effort").is_none());
        assert!(off.get("chat_template_kwargs").is_none());

        let turn = stream_chat(
            &endpoint,
            "inkling",
            &[crate::openai::ChatMessage {
                role: "user".into(),
                content: "Read the notes.".into(),
            }],
            &crate::launch::RequestParams::default(),
            &mut |event| events.push(event),
        )
        .await
        .unwrap();

        let reasoning: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::ReasoningDelta(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(reasoning.len() >= 2);
        assert!(reasoning.join("").contains("Checking the notes"));
        assert!(turn.content.contains("Draft ready"));

        let mut name = String::new();
        let mut args = String::new();
        let mut status = String::new();
        let mut elapsed = None;
        for event in &events {
            if let AgentEvent::ToolUpsert {
                name: tool_name,
                args_summary,
                status: tool_status,
                elapsed_ms,
                ..
            } = event
            {
                if let Some(tool_name) = tool_name {
                    name = tool_name.clone();
                }
                if let Some(args_summary) = args_summary {
                    args = args_summary.clone();
                }
                if let Some(tool_status) = tool_status {
                    status = tool_status.clone();
                }
                if elapsed_ms.is_some() {
                    elapsed = *elapsed_ms;
                }
            }
        }
        assert_eq!(name, "read_file");
        assert!(args.contains("notes.md"));
        assert_eq!(status, "proposed");
        assert!(elapsed.is_some());
        assert!(events
            .iter()
            .any(|event| matches!(event, AgentEvent::TurnFinished { .. })));
        let reason_at = events
            .iter()
            .position(|event| matches!(event, AgentEvent::ReasoningDelta(_)))
            .unwrap();
        let tool_at = events
            .iter()
            .rposition(|event| {
                matches!(
                    event,
                    AgentEvent::ToolUpsert { status: Some(status), .. } if status == "proposed"
                )
            })
            .unwrap();
        assert!(reason_at < tool_at);
    }

    async fn serve_one(mut socket: tokio::net::TcpStream) {
        let mut buf = vec![0u8; 8192];
        let mut seen = Vec::new();
        loop {
            let n = socket.read(&mut buf).await.unwrap();
            if n == 0 {
                return;
            }
            seen.extend_from_slice(&buf[..n]);
            if seen.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
        }
        let request = String::from_utf8_lossy(&seen);
        let body = if request.contains("/models") {
            let payload = json!({"data": [{"id": "inkling", "object": "model"}]}).to_string();
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            )
        } else {
            let mut chunks = String::new();
            for event in sse_events() {
                chunks.push_str(&format!("{:x}\r\n{event}\r\n", event.len()));
            }
            chunks.push_str("0\r\n\r\n");
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{chunks}"
            )
        };
        socket.write_all(body.as_bytes()).await.unwrap();
    }

    fn sse_events() -> Vec<String> {
        let lines = [
            json!({"choices": [{"index": 0, "delta": {"reasoning_content": "Checking the notes. "}}]}),
            json!({"choices": [{"index": 0, "delta": {"reasoning_content": "Then I will read notes.md."}}]}),
            json!({"choices": [{"index": 0, "delta": {"content": "Draft ready."}}]}),
            json!({"choices": [{"index": 0, "delta": {"tool_calls": [{
                "index": 0,
                "id": "call_1",
                "type": "function",
                "function": {"name": "read_file", "arguments": ""}
            }]}}]}),
            json!({"choices": [{"index": 0, "delta": {"tool_calls": [{
                "index": 0,
                "function": {"arguments": "{\"path\":\"notes.md\"}"}
            }]}}]}),
            json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]}),
        ];
        let mut events: Vec<_> = lines
            .into_iter()
            .map(|line| format!("data: {line}\n\n"))
            .collect();
        events.push("data: [DONE]\n\n".into());
        events
    }
}
