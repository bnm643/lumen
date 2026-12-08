// SPDX-License-Identifier: Apache-2.0

//! In-process script used by `--demo`. It does not open a socket.

use super::{spawn_driver, HarnessDriver};
use crate::events::{AgentEvent, PromptCmd, SessionLaunch};
use std::time::Duration;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

pub struct DemoHarness;

impl HarnessDriver for DemoHarness {
    fn start(
        self: Box<Self>,
        launch: SessionLaunch,
        cmds: UnboundedReceiver<PromptCmd>,
        events: UnboundedSender<AgentEvent>,
    ) {
        let _ = launch;
        spawn_driver(events.clone(), run(cmds, events));
    }
}

async fn run(
    mut cmds: UnboundedReceiver<PromptCmd>,
    events: UnboundedSender<AgentEvent>,
) -> Result<Option<i32>, String> {
    let _ = events.send(AgentEvent::Ready);
    while let Some(cmd) = cmds.recv().await {
        match cmd {
            PromptCmd::Shutdown => break,
            PromptCmd::Cancel => {
                let _ = events.send(AgentEvent::TurnFinished {
                    stop_reason: "cancelled".into(),
                });
            }
            PromptCmd::Permission { .. } => {}
            PromptCmd::User { .. } => {
                for piece in ["Looking at the request. ", "A local read is enough."] {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    let _ = events.send(AgentEvent::ReasoningDelta(piece.into()));
                }
                let _ = events.send(AgentEvent::ToolUpsert {
                    id: "call-demo".into(),
                    name: Some("read_file".into()),
                    title: Some("Read notes.md".into()),
                    args_summary: Some("{\"path\":\"notes.md\"}".into()),
                    status: Some("in_progress".into()),
                    result_summary: None,
                    elapsed_ms: None,
                });
                tokio::time::sleep(Duration::from_millis(30)).await;
                let _ = events.send(AgentEvent::ToolUpsert {
                    id: "call-demo".into(),
                    name: Some("read_file".into()),
                    title: Some("Read notes.md".into()),
                    args_summary: Some("{\"path\":\"notes.md\"}".into()),
                    status: Some("completed".into()),
                    result_summary: Some("3 lines".into()),
                    elapsed_ms: Some(30),
                });
                for piece in [
                    "## Status\n\n",
                    "The notes file is short.\n\n",
                    "- Item one is done.\n",
                    "- Item two is open.\n\n",
                    "```\nready\n```\n",
                ] {
                    tokio::time::sleep(Duration::from_millis(15)).await;
                    let _ = events.send(AgentEvent::MessageDelta(piece.into()));
                }
                let _ = events.send(AgentEvent::TurnFinished {
                    stop_reason: "end_turn".into(),
                });
            }
        }
    }
    Ok(None)
}
