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

use crate::events::{AgentEvent, PromptCmd, SessionLaunch};
use std::time::Duration;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

pub use acp::collect_one_turn;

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
    F: std::future::Future<Output = Result<(), String>> + Send + 'static,
{
    tokio::spawn(async move {
        if let Err(err) = work.await {
            let _ = events.send(AgentEvent::Error(crate::redact::redact(&err)));
        }
        let _ = events.send(AgentEvent::Exited);
    });
}

pub(crate) async fn stderr_status(
    stderr: tokio::process::ChildStderr,
    events: UnboundedSender<AgentEvent>,
) {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let mut lines = BufReader::new(stderr).lines();
    let mut pending: Option<String> = None;
    loop {
        tokio::select! {
            line = lines.next_line() => {
                match line {
                    Ok(Some(line)) => {
                        let line = crate::redact::redact(&line);
                        let line = crate::events::truncate(line.trim(), 180);
                        if !line.is_empty() {
                            pending = Some(line);
                        }
                    }
                    _ => {
                        if let Some(line) = pending.take() {
                            let _ = events.send(AgentEvent::Status(line));
                        }
                        break;
                    }
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(250)), if pending.is_some() => {
                if let Some(line) = pending.take() {
                    let _ = events.send(AgentEvent::Status(line));
                }
            }
        }
    }
}
