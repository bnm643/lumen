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
    /// Last lines of the harness process's stderr for this run.
    Stderr(String),
    /// Model the harness reported for the session, after selection.
    SessionModel {
        requested: String,
        reported: String,
    },
    Exited,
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
}

pub const AUTH_HINT: &str = "This harness needs its own login, or a local model configured in that harness's own settings. Lumen does not collect API keys.";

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
