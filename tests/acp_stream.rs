// SPDX-License-Identifier: Apache-2.0

use lumen::events::{AgentEvent, SessionLaunch, AUTH_HINT};
use lumen::harness::{collect_one_turn, drive_turn};
use std::collections::BTreeMap;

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

#[tokio::test]
async fn harness_exit_before_an_answer_keeps_the_stderr_tail() {
    let command = vec![env!("CARGO_BIN_EXE_fake_acp").to_string(), "exit".into()];
    let launch = SessionLaunch {
        command,
        work_dir: std::env::temp_dir(),
        always_approve: true,
        ..SessionLaunch::default()
    };
    let events = drive_turn(launch, "Read the notes.").await;
    let error = events.iter().find_map(|event| match event {
        AgentEvent::Error(text) => Some(text.as_str()),
        _ => None,
    });
    assert!(
        error.unwrap_or("").contains("exited before answering"),
        "events: {events:?}"
    );
    let stderr = events.iter().find_map(|event| match event {
        AgentEvent::Stderr(text) => Some(text.as_str()),
        _ => None,
    });
    let stderr = stderr.unwrap_or("");
    assert!(stderr.contains("line one"));
    assert!(stderr.contains("line three"));
    assert!(!stderr.contains("Stopped"));
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AgentEvent::Exited { code: Some(1) })),
        "events: {events:?}"
    );
}

#[tokio::test]
async fn two_fake_acp_sessions_run_at_once() {
    let launch = || SessionLaunch {
        command: vec![env!("CARGO_BIN_EXE_fake_acp").to_string()],
        work_dir: std::env::temp_dir(),
        always_approve: true,
        ..SessionLaunch::default()
    };
    let (left, right) = tokio::join!(
        drive_turn(launch(), "Read the notes."),
        drive_turn(launch(), "Read the notes."),
    );
    for events in [&left, &right] {
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AgentEvent::TurnFinished { .. })),
            "events: {events:?}"
        );
        let reply: String = events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::MessageDelta(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(reply.contains("Notes loaded"), "events: {events:?}");
    }
}

#[tokio::test]
async fn auth_error_points_at_the_harness_login() {
    let launch = SessionLaunch {
        command: vec![env!("CARGO_BIN_EXE_fake_acp").to_string(), "auth".into()],
        work_dir: std::env::temp_dir(),
        always_approve: true,
        ..SessionLaunch::default()
    };
    let events = drive_turn(launch, "Hello.").await;
    let error = events.iter().find_map(|event| match event {
        AgentEvent::Error(text) => Some(text.as_str()),
        _ => None,
    });
    assert_eq!(error, Some(AUTH_HINT));
}

#[tokio::test]
async fn harness_env_is_applied_when_the_process_starts() {
    let mut env = BTreeMap::new();
    env.insert("GROK_HOME".into(), "grok-home-fixture".into());
    let launch = SessionLaunch {
        command: vec![env!("CARGO_BIN_EXE_fake_acp").to_string(), "env".into()],
        work_dir: std::env::temp_dir(),
        always_approve: true,
        env,
        ..SessionLaunch::default()
    };
    let events = drive_turn(launch, "Hello.").await;
    let reply: String = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::MessageDelta(text) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(reply, "grok-home-fixture");
}

#[tokio::test]
async fn session_model_is_selected_and_reported() {
    let launch = SessionLaunch {
        command: vec![env!("CARGO_BIN_EXE_fake_acp").to_string(), "model".into()],
        work_dir: std::env::temp_dir(),
        always_approve: true,
        model: "inkling".into(),
        endpoint_id: "inkling".into(),
        base_url: "http://127.0.0.1:8080/v1".into(),
        model_arg: Some("--model {model}".into()),
        ..SessionLaunch::default()
    };
    let events = drive_turn(launch, "Hello.").await;
    let reported = events.iter().find_map(|event| match event {
        AgentEvent::SessionModel {
            requested,
            reported,
        } => Some((requested.as_str(), reported.as_str())),
        _ => None,
    });
    assert_eq!(reported, Some(("inkling", "inkling")));
    let reply: String = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::MessageDelta(text) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(reply, "inkling");
}
