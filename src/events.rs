// SPDX-License-Identifier: Apache-2.0

//! Events shared by every harness and the window.

use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;

/// Something the user (or the window) asked the running harness to do.
#[derive(Clone, Debug)]
pub enum PromptCmd {
    User {
        text: String,
        model: String,
        endpoint: crate::config::EndpointConfig,
        request: crate::launch::RequestParams,
    },
    Cancel,
    Shutdown,
    Permission {
        request_key: u64,
        option_id: String,
    },
}

/// One choice on an ACP permission request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PermissionOption {
    pub id: String,
    pub label: String,
    pub kind: String,
}

/// Progress from a harness. Deltas are streamed as they arrive.
#[derive(Clone, Debug, PartialEq)]
pub enum AgentEvent {
    Ready,
    Status(String),
    Error(String),
    ReasoningDelta(String),
    MessageDelta(String),
    ToolUpsert {
        id: String,
        name: Option<String>,
        title: Option<String>,
        args_summary: Option<String>,
        status: Option<String>,
        result_summary: Option<String>,
        elapsed_ms: Option<u128>,
    },
    Permission {
        request_key: u64,
        title: String,
        options: Vec<PermissionOption>,
    },
    TurnFinished {
        stop_reason: String,
    },
    /// Token counts from a provider usage object. Counts only, never a key.
    Usage {
        input_tokens: u64,
        output_tokens: u64,
    },
    /// Last lines of the harness process's stderr for this run.
    Stderr(String),
    /// Model the harness reported for the session, after selection.
    SessionModel {
        requested: String,
        reported: String,
    },
    /// Catalog from `session/new` or `session/set_config_option`. Id, then label.
    NativeModels {
        models: Vec<(String, String)>,
    },
    /// The harness process ended. `None` means the stdio pipe closed
    /// before a wait status was available.
    Exited {
        code: Option<i32>,
    },
}

/// Launch parameters copied out of the config file.
#[derive(Clone, Debug, Default)]
pub struct SessionLaunch {
    pub command: Vec<String>,
    pub work_dir: PathBuf,
    pub always_approve: bool,
    pub system_prompt: Option<String>,
    /// Environment applied only to this harness process.
    pub env: BTreeMap<String, String>,
    pub model: String,
    pub endpoint_id: String,
    pub base_url: String,
    /// Argv template such as `--model {model}`. Empty skips it.
    pub model_arg: Option<String>,
    /// Empty means the harness runs on this machine. Otherwise an SSH target.
    pub remote_host: String,
    /// Second SSH invocation that signals the remote harness after the pipe closes.
    pub remote_stop: Vec<String>,
}

pub const AUTH_HINT: &str = "This harness needs its own login, or a local model configured in that harness's own settings. Lumen does not collect API keys.";

/// Read OpenAI or ACP usage fields. Returns nothing when the object has no counts.
pub fn usage_counts(value: &Value) -> Option<(u64, u64)> {
    let usage = if value.get("usage").is_some() {
        value.get("usage")?
    } else if value.get("prompt_tokens").is_some()
        || value.get("input_tokens").is_some()
        || value.get("inputTokens").is_some()
    {
        value
    } else {
        return None;
    };
    let input = json_u64(usage, &["prompt_tokens", "input_tokens", "inputTokens"]);
    let output = json_u64(
        usage,
        &["completion_tokens", "output_tokens", "outputTokens"],
    );
    if input.is_none() && output.is_none() {
        return None;
    }
    Some((input.unwrap_or(0), output.unwrap_or(0)))
}

fn json_u64(value: &Value, keys: &[&str]) -> Option<u64> {
    for key in keys {
        if let Some(number) = value.get(*key).and_then(Value::as_u64) {
            return Some(number);
        }
    }
    None
}

pub fn truncate(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    let trimmed: String = text.chars().take(max_chars).collect();
    format!("{trimmed}…")
}

pub fn summarize_json(value: &Value) -> String {
    if value.is_null() {
        return String::new();
    }
    let raw = if let Some(text) = value.as_str() {
        text.to_string()
    } else {
        serde_json::to_string(value).unwrap_or_default()
    };
    if raw == "{}" || raw == "[]" {
        return String::new();
    }
    truncate(&raw, 180)
}

pub fn text_of(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Object(map) => map
            .get("text")
            .and_then(|item| item.as_str())
            .unwrap_or("")
            .to_string(),
        Value::Array(items) => items.iter().map(text_of).collect(),
        _ => String::new(),
    }
}
