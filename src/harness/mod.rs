// SPDX-License-Identifier: Apache-2.0

//! Harness drivers selected by `kind` in the config file.
//!
//! `acp` speaks the Agent Client Protocol over stdio. Grok Build (`grok agent stdio`)
//! and Hermes (`hermes acp`) both use it. `plain` talks to an OpenAI-compatible
//! endpoint with no tools of its own. Add a kind by implementing [`HarnessDriver`]
//! and registering it in [`load`]. Config files can only name a built-in kind;
//! Lumen does not load plugins from disk.

mod acp;
mod demo;
mod plain;

use crate::events::{truncate, AgentEvent, PromptCmd, SessionLaunch};
use crate::redact::redact;
use std::collections::VecDeque;
use std::time::Duration;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

pub use acp::{collect_one_turn, drive_turn};

pub const STDERR_TAIL: usize = 50;

pub fn push_stderr_line(lines: &mut VecDeque<String>, line: &str) {
    let line = redact(&truncate(line.trim(), 240));
    if line.is_empty() {
        return;
    }
    lines.push_back(line);
    while lines.len() > STDERR_TAIL {
        lines.pop_front();
    }
}

/// Expand `model_arg` and insert it into `command`.
///
/// A trailing `stdio` argument stays last, so `grok agent stdio` becomes
/// `grok agent --model <id> stdio`.
pub fn apply_model_arg(
    command: &[String],
    template: Option<&str>,
    model: &str,
    endpoint_id: &str,
    base_url: &str,
) -> Vec<String> {
    let Some(template) = template.map(str::trim).filter(|item| !item.is_empty()) else {
        return command.to_vec();
    };
    if model.is_empty() && template.contains("{model}") {
        return command.to_vec();
    }
    let rendered = template
        .replace("{model}", model)
        .replace("{endpoint}", endpoint_id)
        .replace("{base_url}", base_url);
    let extra: Vec<String> = rendered.split_whitespace().map(str::to_string).collect();
    if extra.is_empty() {
        return command.to_vec();
    }
    let mut command = command.to_vec();
    if command.last().map(String::as_str) == Some("stdio") {
        let stdio = command.pop().unwrap();
        command.extend(extra);
        command.push(stdio);
    } else {
        command.extend(extra);
    }
    command
}

pub trait HarnessDriver: Send {
    fn start(
        self: Box<Self>,
        launch: SessionLaunch,
        cmds: UnboundedReceiver<PromptCmd>,
        events: UnboundedSender<AgentEvent>,
    );
}

pub fn load(kind: &str) -> Result<Box<dyn HarnessDriver>, String> {
    match kind {
        "acp" => Ok(Box::new(acp::AcpHarness)),
        "plain" => Ok(Box::new(plain::PlainHarness)),
        "demo" => Ok(Box::new(demo::DemoHarness)),
        other => Err(format!(
            "unknown harness kind `{other}`. Built-in kinds are acp and plain"
        )),
    }
}

pub(crate) fn spawn_driver<F>(events: UnboundedSender<AgentEvent>, work: F)
where
    F: std::future::Future<Output = Result<Option<i32>, String>> + Send + 'static,
{
    tokio::spawn(async move {
        let code = match work.await {
            Ok(code) => code,
            Err(err) => {
                let _ = events.send(AgentEvent::Error(crate::redact::redact(&err)));
                None
            }
        };
        let _ = events.send(AgentEvent::Exited { code });
    });
}

pub(crate) struct StderrLog {
    lines: std::sync::Mutex<VecDeque<String>>,
    closed: std::sync::atomic::AtomicBool,
    notify: tokio::sync::Notify,
}

impl StderrLog {
    pub(crate) fn new() -> Self {
        Self {
            lines: std::sync::Mutex::new(VecDeque::new()),
            closed: std::sync::atomic::AtomicBool::new(false),
            notify: tokio::sync::Notify::new(),
        }
    }

    pub(crate) fn snapshot(&self) -> String {
        let lines = self.lines.lock().unwrap_or_else(|err| err.into_inner());
        lines.iter().cloned().collect::<Vec<_>>().join("\n")
    }

    pub(crate) fn mark_closed(&self) {
        self.closed
            .store(true, std::sync::atomic::Ordering::Release);
        self.notify.notify_waiters();
    }

    pub(crate) async fn wait_closed(&self) {
        if self.closed.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        let _ = tokio::time::timeout(Duration::from_millis(400), self.notify.notified()).await;
    }
}

pub(crate) async fn capture_stderr(
    stderr: tokio::process::ChildStderr,
    log: std::sync::Arc<StderrLog>,
) {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let mut lines = BufReader::new(stderr).lines();
    loop {
        match lines.next_line().await {
            Ok(Some(line)) => {
                let mut buf = log.lines.lock().unwrap_or_else(|err| err.into_inner());
                push_stderr_line(&mut buf, &line);
            }
            _ => break,
        }
    }
    log.mark_closed();
}

#[cfg(test)]
mod tests {
    use super::{apply_model_arg, push_stderr_line, STDERR_TAIL};
    use std::collections::VecDeque;

    #[test]
    fn stderr_tail_keeps_the_last_fifty_lines() {
        let mut lines = VecDeque::new();
        for index in 0..60 {
            push_stderr_line(&mut lines, &format!("line {index}"));
        }
        assert_eq!(lines.len(), STDERR_TAIL);
        assert_eq!(lines.front().map(String::as_str), Some("line 10"));
        assert_eq!(lines.back().map(String::as_str), Some("line 59"));
    }

    #[test]
    fn model_arg_inserts_the_selection_before_stdio() {
        let command = apply_model_arg(
            &["grok".into(), "agent".into(), "stdio".into()],
            Some("--model {model} --endpoint {endpoint}"),
            "inkling",
            "inkling",
            "http://127.0.0.1:8080/v1",
        );
        assert_eq!(
            command,
            vec![
                "grok".to_string(),
                "agent".to_string(),
                "--model".to_string(),
                "inkling".to_string(),
                "--endpoint".to_string(),
                "inkling".to_string(),
                "stdio".to_string(),
            ]
        );
        let unchanged = apply_model_arg(
            &["grok".into(), "stdio".into()],
            Some("--model {model}"),
            "",
            "",
            "",
        );
        assert_eq!(unchanged, vec!["grok".to_string(), "stdio".to_string()]);
    }
}
