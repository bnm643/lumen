// SPDX-License-Identifier: Apache-2.0

use lumen::events::AgentEvent;
use lumen::harness::collect_one_turn;

#[tokio::test]
async fn fake_acp_streams_reasoning_and_completes_a_tool_call() {
    let command = vec![env!("CARGO_BIN_EXE_fake_acp").to_string()];
    let work = std::env::temp_dir();
    let events = collect_one_turn(&command, &work, "Read the notes.")
        .await
        .expect("fake ACP turn");

    let reasoning: String = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::ReasoningDelta(text) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(reasoning.contains("Looking at the notes"));
    assert!(reasoning.contains("notes.md"));

    let mut name = String::new();
    let mut status = String::new();
    let mut args = String::new();
    let mut result = String::new();
    let mut elapsed = None;
    for event in &events {
        if let AgentEvent::ToolUpsert {
            id,
            name: tool_name,
            status: tool_status,
            args_summary,
            result_summary,
            elapsed_ms,
            ..
        } = event
        {
            if id != "call-1" {
                continue;
            }
            if let Some(tool_name) = tool_name {
                name = tool_name.clone();
            }
            if let Some(tool_status) = tool_status {
                status = tool_status.clone();
            }
            if let Some(args_summary) = args_summary {
                args = args_summary.clone();
            }
            if let Some(result_summary) = result_summary {
                result = result_summary.clone();
            }
            if elapsed_ms.is_some() {
                elapsed = *elapsed_ms;
            }
        }
    }
    assert_eq!(name, "read_file");
    assert_eq!(status, "completed");
    assert!(args.contains("notes.md"));
    assert!(result.contains("3 lines"));
    assert!(elapsed.unwrap_or(0) >= 5, "elapsed was {elapsed:?}");

    let reply: String = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::MessageDelta(text) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(reply.contains("Notes loaded"));
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::TurnFinished { stop_reason } if stop_reason == "end_turn"
    )));
}
