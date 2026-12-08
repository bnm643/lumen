// SPDX-License-Identifier: Apache-2.0

use lumen::control;
use serde_json::Value;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

#[tokio::test]
async fn socket_drives_a_fake_harness_through_new_send_tail_and_close() {
    let root = std::env::temp_dir().join(format!("lumen-ctl-{}-sock", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let folder = root.join("project");
    std::fs::create_dir_all(&folder).unwrap();
    let path = root.join("runtime").join("lumen").join("control.sock");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let guard = control::listen(path.clone(), tx).expect("listen");
    assert_eq!(control::mode_bits(path.parent().unwrap()).unwrap(), 0o700);
    assert_eq!(control::mode_bits(&path).unwrap(), 0o600);

    let engine = std::sync::Arc::new(Mutex::new(control::Engine::new(vec![env!(
        "CARGO_BIN_EXE_fake_acp"
    )
    .to_string()])));
    let worker = {
        let engine = engine.clone();
        tokio::spawn(async move {
            while let Some(job) = rx.recv().await {
                let value = engine.lock().await.handle(job.request);
                job.reply.send(value);
            }
        })
    };

    let bad = roundtrip(
        &path,
        &serde_json::json!({
            "cmd": "new",
            "harness": "agent",
            "machine": "local",
            "folder": "notes"
        }),
    )
    .await;
    assert_eq!(bad["ok"], false);

    let created = roundtrip(
        &path,
        &serde_json::json!({
            "cmd": "new",
            "harness": "agent",
            "machine": "local",
            "folder": folder,
            "title": "Notes",
            "prompt": "Read the notes."
        }),
    )
    .await;
    assert_eq!(created["ok"], true, "{created}");
    let id = created["thread"].as_u64().expect("thread id");

    let mut saw_message = false;
    let mut saw_tool = false;
    let mut saw_status = false;
    let mut cursor = 0_u64;
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline && !(saw_message && saw_tool && saw_status) {
        let page = roundtrip(
            &path,
            &serde_json::json!({"cmd": "tail", "thread": id, "since": cursor}),
        )
        .await;
        assert_eq!(page["ok"], true, "{page}");
        cursor = page["cursor"].as_u64().unwrap_or(cursor);
        for event in page["events"].as_array().cloned().unwrap_or_default() {
            match event["kind"].as_str() {
                Some("message") => {
                    if event["text"]
                        .as_str()
                        .unwrap_or("")
                        .contains("Notes loaded")
                    {
                        saw_message = true;
                    }
                }
                Some("tool") => {
                    if event["name"] == "read_file" {
                        saw_tool = true;
                    }
                }
                Some("status") => saw_status = true,
                _ => {}
            }
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!(saw_message, "tail never returned the assistant text");
    assert!(saw_tool, "tail never returned the tool call");
    assert!(saw_status, "tail never returned a status change");

    let sent = roundtrip(
        &path,
        &serde_json::json!({"cmd": "send", "thread": id, "prompt": "Second note."}),
    )
    .await;
    assert_eq!(sent["ok"], true, "{sent}");

    let closed = roundtrip(&path, &serde_json::json!({"cmd": "close", "thread": id})).await;
    assert_eq!(closed["ok"], true, "{closed}");
    assert_eq!(closed["closed"], true);

    let listed = roundtrip(&path, &serde_json::json!({"cmd": "list"})).await;
    let threads = listed["threads"].as_array().cloned().unwrap_or_default();
    assert!(threads.iter().any(|thread| {
        thread["id"] == id
            && thread["origin"] == "remote"
            && thread["title"] == "Notes"
            && thread["folder"] == folder.display().to_string()
    }));

    let kept = roundtrip(
        &path,
        &serde_json::json!({"cmd": "tail", "thread": id, "since": 0}),
    )
    .await;
    let text = kept.to_string();
    assert!(
        text.contains("Notes loaded"),
        "close deleted the transcript: {kept}"
    );

    drop(guard);
    worker.abort();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!path.exists(), "socket was left behind");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test(flavor = "current_thread")]
async fn second_prompt_is_queued_while_the_first_is_pending() {
    let root = std::env::temp_dir().join(format!("lumen-ctl-{}-queue", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let folder = root.join("project");
    std::fs::create_dir_all(&folder).unwrap();
    let mut engine = control::Engine::new(vec![env!("CARGO_BIN_EXE_fake_acp").to_string()]);
    let created = engine.handle(
        control::parse_request(&format!(
            r#"{{"cmd":"new","harness":"agent","machine":"local","folder":"{}"}}"#,
            folder.display()
        ))
        .unwrap(),
    );
    let id = created["thread"].as_u64().unwrap();
    let first = engine.handle(
        control::parse_request(&format!(
            r#"{{"cmd":"send","thread":{id},"prompt":"Read the notes."}}"#
        ))
        .unwrap(),
    );
    assert_eq!(first["queued"], false);
    let second = engine.handle(
        control::parse_request(&format!(
            r#"{{"cmd":"send","thread":{id},"prompt":"Second note."}}"#
        ))
        .unwrap(),
    );
    assert_eq!(second["ok"], true, "{second}");
    assert_eq!(second["queued"], true);
    let closed = engine
        .handle(control::parse_request(&format!(r#"{{"cmd":"close","thread":{id}}}"#)).unwrap());
    assert_eq!(closed["closed"], true);
    let listed = engine.handle(control::parse_request(r#"{"cmd":"list"}"#).unwrap());
    assert_eq!(listed["threads"][0]["origin"], "remote");
    drop(engine);
    tokio::time::sleep(Duration::from_millis(50)).await;
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn quit_over_the_socket_keeps_the_thread_and_stops_the_harness() {
    let root = std::env::temp_dir().join(format!("lumen-ctl-{}-quit", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let folder = root.join("project");
    std::fs::create_dir_all(&folder).unwrap();
    let path = root.join("runtime").join("lumen").join("control.sock");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let guard = control::listen(path.clone(), tx).expect("listen");
    let engine = std::sync::Arc::new(Mutex::new(control::Engine::new(vec![env!(
        "CARGO_BIN_EXE_fake_acp"
    )
    .to_string()])));
    let worker = {
        let engine = engine.clone();
        tokio::spawn(async move {
            while let Some(job) = rx.recv().await {
                let value = engine.lock().await.handle(job.request);
                job.reply.send(value);
            }
        })
    };
    let created = roundtrip(
        &path,
        &serde_json::json!({
            "cmd": "new",
            "harness": "agent",
            "machine": "local",
            "folder": folder,
            "prompt": "Read the notes."
        }),
    )
    .await;
    assert_eq!(created["ok"], true, "{created}");
    let id = created["thread"].as_u64().unwrap();
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut saw_user = false;
    while Instant::now() < deadline && !saw_user {
        let page = roundtrip(
            &path,
            &serde_json::json!({"cmd": "tail", "thread": id, "since": 0}),
        )
        .await;
        saw_user = page["events"].as_array().is_some_and(|events| {
            events
                .iter()
                .any(|event| event["kind"] == "message" && event["role"] == "user")
        });
        if !saw_user {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    assert!(saw_user, "the prompt was not stored");
    assert!(engine.lock().await.harness_running(id));
    let quit = roundtrip(&path, &serde_json::json!({"cmd": "quit"})).await;
    assert_eq!(quit["ok"], true, "{quit}");
    assert_eq!(quit["quitting"], true);
    assert!(!engine.lock().await.harness_running(id));
    let listed = roundtrip(&path, &serde_json::json!({"cmd": "list"})).await;
    assert_eq!(listed["threads"][0]["id"], id);
    assert_eq!(listed["threads"][0]["status"], "idle");
    let page = roundtrip(
        &path,
        &serde_json::json!({"cmd": "tail", "thread": id, "since": 0}),
    )
    .await;
    assert!(page["events"].as_array().is_some_and(|events| {
        events
            .iter()
            .any(|event| event["kind"] == "message" && event["role"] == "user")
    }));
    drop(guard);
    worker.abort();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn open_dry_run_prints_the_launch_command() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_lumen"))
        .args(["ctl", "open", "--dry-run"])
        .output()
        .expect("dry-run");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: Value = serde_json::from_slice(&output.stdout).expect("json");
    assert_eq!(value["ok"], true);
    assert_eq!(value["dry_run"], true);
    let argv = value["argv"].as_array().expect("argv");
    let argv: Vec<&str> = argv.iter().filter_map(|item| item.as_str()).collect();
    assert!(
        argv.first() == Some(&"systemd-run") || argv.first() == Some(&"setsid"),
        "{argv:?}"
    );
    assert!(argv.iter().any(|arg| *arg == "--control-socket"));
    assert!(argv.iter().any(|arg| arg.contains("lumen")));
    if argv.first() == Some(&"systemd-run") {
        assert!(argv.iter().any(|arg| *arg == "--user"));
        assert!(argv.iter().any(|arg| *arg == "--collect"));
        assert!(argv.iter().any(|arg| arg.starts_with("--unit=lumen-gui-")));
    }
    let help = std::process::Command::new(env!("CARGO_BIN_EXE_lumen"))
        .args(["ctl", "help"])
        .output()
        .expect("help");
    assert!(help.status.success());
    let text = String::from_utf8_lossy(&help.stdout);
    assert!(text.contains("lumen ctl open"));
    assert!(text.contains("lumen ctl quit"));
    let flag = std::process::Command::new(env!("CARGO_BIN_EXE_lumen"))
        .args(["ctl", "--help"])
        .output()
        .expect("help flag");
    assert!(flag.status.success());
}

async fn roundtrip(path: &PathBuf, request: &Value) -> Value {
    let path = path.clone();
    let request = request.clone();
    tokio::task::spawn_blocking(move || {
        let mut stream = std::os::unix::net::UnixStream::connect(&path).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let line = serde_json::to_string(&request).unwrap();
        stream.write_all(format!("{line}\n").as_bytes()).unwrap();
        stream.flush().unwrap();
        let mut reader = std::io::BufReader::new(stream);
        let mut response = String::new();
        reader.read_line(&mut response).unwrap();
        serde_json::from_str(response.trim()).unwrap()
    })
    .await
    .unwrap()
}
