// SPDX-License-Identifier: Apache-2.0

use super::{spawn_driver, HarnessDriver};
use crate::events::{AgentEvent, PromptCmd, SessionLaunch};
use crate::openai::{stream_chat, ChatMessage};
use crate::redact::redact;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

pub struct PlainHarness;

impl HarnessDriver for PlainHarness {
    fn start(
        self: Box<Self>,
        launch: SessionLaunch,
        cmds: UnboundedReceiver<PromptCmd>,
        events: UnboundedSender<AgentEvent>,
    ) {
        spawn_driver(events.clone(), run(launch, cmds, events));
    }
}

async fn run(
    launch: SessionLaunch,
    mut cmds: UnboundedReceiver<PromptCmd>,
    events: UnboundedSender<AgentEvent>,
) -> Result<Option<i32>, String> {
    let mut messages = Vec::new();
    if let Some(prompt) = launch.system_prompt.as_ref() {
        if !prompt.trim().is_empty() {
            messages.push(ChatMessage {
                role: "system".into(),
                content: prompt.clone(),
            });
        }
    }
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
            PromptCmd::User {
                text,
                model,
                endpoint,
                request,
            } => {
                messages.push(ChatMessage {
                    role: "user".into(),
                    content: text,
                });
                let mut forwarded = |event| {
                    if !request.show_reasoning && matches!(event, AgentEvent::ReasoningDelta(_)) {
                        return;
                    }
                    let _ = events.send(event);
                };
                match stream_chat(&endpoint, &model, &messages, &request, &mut forwarded).await {
                    Ok(turn) => {
                        if !turn.content.is_empty() {
                            messages.push(ChatMessage {
                                role: "assistant".into(),
                                content: turn.content,
                            });
                        } else if !turn.tool_calls.is_empty() {
                            let names = turn
                                .tool_calls
                                .iter()
                                .map(|tool| tool.name.as_str())
                                .filter(|name| !name.is_empty())
                                .collect::<Vec<_>>()
                                .join(", ");
                            messages.push(ChatMessage {
                                role: "assistant".into(),
                                content: format!("Tool request: {names}"),
                            });
                        }
                    }
                    Err(err) => {
                        messages.pop();
                        let _ = events.send(AgentEvent::Error(redact(&err)));
                        let _ = events.send(AgentEvent::TurnFinished {
                            stop_reason: "error".into(),
                        });
                    }
                }
            }
        }
    }
    Ok(None)
}
