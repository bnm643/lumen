// SPDX-License-Identifier: Apache-2.0

//! Start and stop a configured local server, and sample cheap stats.
//!
//! The command comes from the config file and is executed as an argv array,
//! with no shell. VRAM comes from `nvidia-smi` when it is installed.
//! Tokens/sec is the delta of the llama.cpp Prometheus counter.

use crate::http_client::{get_text, origin};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::{Child, Command};

#[derive(Clone, Debug, Default)]
pub struct Probe {
    pub health_ok: bool,
    pub predicted_total: Option<f64>,
    pub vram_used_mib: Option<u64>,
    pub vram_total_mib: Option<u64>,
}

pub fn spawn_server(command: &[String], work_dir: &Path) -> Result<Child, String> {
    if command.is_empty() {
        return Err("server command is empty; set server.command in the config file".into());
    }
    if command.iter().any(|part| part.contains("/path/to/")) {
        return Err(
            "server command still has the example model path; edit the config file before starting"
                .into(),
        );
    }
    let mut cmd = Command::new(&command[0]);
    cmd.args(&command[1..])
        .current_dir(work_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(unix)]
    {
        cmd.process_group(0);
    }
    cmd.spawn()
        .map_err(|err| format!("could not start {}: {err}", command[0]))
}

pub async fn stop_child(mut child: Child) {
    signal_group(&child, true);
    if tokio::time::timeout(Duration::from_secs(2), child.wait())
        .await
        .is_err()
    {
        force_kill(&mut child);
        let _ = child.wait().await;
    }
}

pub fn force_kill(child: &mut Child) {
    signal_group(child, false);
    let _ = child.start_kill();
}

fn signal_group(child: &Child, term: bool) {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        let sig = if term { libc::SIGTERM } else { libc::SIGKILL };
        // Safety: `pid` is the leader of a process group we created with
        // `process_group(0)` for a server or harness this process started.
        unsafe {
            libc::kill(-(pid as i32), sig);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (child, term);
    }
}

pub async fn probe(base_url: &str, query_vram_now: bool) -> Probe {
    let Ok(root) = origin(base_url) else {
        return Probe::default();
    };
    let health_url = format!("{root}/health");
    let health_body = tokio::time::timeout(
        Duration::from_millis(800),
        get_text(&health_url, None, Duration::from_millis(700)),
    )
    .await;
    let health_ok =
        matches!(&health_body, Ok(Ok(body)) if !body.to_ascii_lowercase().contains("unhealthy"));
    let predicted_total = if health_ok {
        let metrics_url = format!("{root}/metrics");
        match tokio::time::timeout(
            Duration::from_millis(800),
            get_text(&metrics_url, None, Duration::from_millis(700)),
        )
        .await
        {
            Ok(Ok(body)) => parse_predicted_total(&body),
            _ => None,
        }
    } else {
        None
    };
    let (vram_used_mib, vram_total_mib) = if query_vram_now {
        match tokio::task::spawn_blocking(query_vram).await {
            Ok(Some((used, total))) => (Some(used), Some(total)),
            _ => (None, None),
        }
    } else {
        (None, None)
    };
    Probe {
        health_ok,
        predicted_total,
        vram_used_mib,
        vram_total_mib,
    }
}

pub fn parse_predicted_total(text: &str) -> Option<f64> {
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let name = parts.next()?;
        if name.starts_with("llamacpp:tokens_predicted_total")
            || name.starts_with("llamacpp_tokens_predicted_total")
        {
            return parts.next()?.parse().ok();
        }
    }
    None
}

pub fn parse_nvidia_csv(text: &str) -> Option<(u64, u64)> {
    let mut best: Option<(u64, u64)> = None;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split(',');
        let used = parts
            .next()?
            .trim()
            .split_whitespace()
            .next()?
            .parse::<u64>()
            .ok()?;
        let total = parts
            .next()?
            .trim()
            .split_whitespace()
            .next()?
            .parse::<u64>()
            .ok()?;
        if total == 0 {
            continue;
        }
        match best {
            Some((_, current)) if current >= total => {}
            _ => best = Some((used, total)),
        }
    }
    best
}

/// Kept out of the UI so a missing `nvidia-smi` is just empty stats.
fn query_vram() -> Option<(u64, u64)> {
    let output = std::process::Command::new("nvidia-smi")
        .args([
            "--query-gpu=memory.used,memory.total",
            "--format=csv,noheader,nounits",
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    parse_nvidia_csv(&text)
}

#[cfg(test)]
mod tests {
    use super::{parse_nvidia_csv, parse_predicted_total};

    #[test]
    fn parses_llama_metrics_counter() {
        let text = "\
# HELP llamacpp:tokens_predicted_total generated tokens
# TYPE llamacpp:tokens_predicted_total counter
llamacpp:tokens_predicted_total 1520
";
        assert_eq!(parse_predicted_total(text), Some(1520.0));
        assert_eq!(
            parse_predicted_total("llamacpp_tokens_predicted_total{gpu=\"0\"} 9\n"),
            Some(9.0)
        );
    }

    #[test]
    fn picks_the_largest_reported_gpu() {
        let text = "512, 2048\n8192, 12288\n";
        assert_eq!(parse_nvidia_csv(text), Some((8192, 12288)));
    }
}
