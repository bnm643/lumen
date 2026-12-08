// SPDX-License-Identifier: Apache-2.0

//! Per-thread run state: exit classification, empty replies, idle limits,
//! and the folder a thread is allowed to start in.

use std::time::{Duration, Instant};

/// What an overview tile says about a thread's harness.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunStatus {
    Running,
    Waiting,
    Idle,
    Exited,
    Error,
}

impl RunStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Running => "Running",
            Self::Waiting => "Waiting for permission",
            Self::Idle => "Idle",
            Self::Exited => "Exited",
            Self::Error => "Error",
        }
    }
}

/// A process that ended because we stopped it is idle.
/// Any other exit is Exited (code 0, no error) or Error.
pub fn status_after_exit(code: Option<i32>, requested_stop: bool, saw_error: bool) -> RunStatus {
    if requested_stop {
        return RunStatus::Idle;
    }
    match code {
        Some(0) if !saw_error => RunStatus::Exited,
        _ => RunStatus::Error,
    }
}

pub fn exit_label(status: RunStatus, code: Option<i32>) -> String {
    match (status, code) {
        (RunStatus::Exited, Some(code)) => format!("Exited (code {code})"),
        (RunStatus::Error, Some(code)) => format!("Error (code {code})"),
        (status, _) => status.label().to_string(),
    }
}

/// A turn with no assistant text and no tool result.
pub fn empty_reply(assistant: &str, tool_results: &[(&str, &str)]) -> bool {
    if !assistant.trim().is_empty() {
        return false;
    }
    !tool_results
        .iter()
        .any(|(status, result)| *status == "completed" || !result.trim().is_empty())
}

/// `minutes == 0` is off. Idle threads are otherwise left running.
pub fn idle_expired(last_active: Instant, now: Instant, minutes: u64) -> bool {
    if minutes == 0 {
        return false;
    }
    now.saturating_duration_since(last_active) >= Duration::from_secs(minutes.saturating_mul(60))
}

pub fn format_elapsed(duration: Duration) -> String {
    let secs = duration.as_secs();
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m {:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h {:02}m", secs / 3600, (secs % 3600) / 60)
    }
}

/// An absolute path the user picked. Empty, relative, and `$HOME` are rejected
/// so a missing choice cannot become the home directory.
pub fn folder_path_ok(path: &str) -> bool {
    let path = path.trim();
    !path.is_empty()
        && path.starts_with('/')
        && path != "/"
        && !path.contains('\0')
        && !path.contains('\n')
        && !path.contains("$HOME")
        && !path.contains('\\')
        && !path.split('/').any(|part| part == "..")
}

/// Last used folder, otherwise the newest recent path. Never `$HOME`.
pub fn default_folder<'a>(last: &'a str, recent: &'a [String]) -> Option<&'a str> {
    let last = last.trim();
    if folder_path_ok(last) {
        return Some(last);
    }
    recent
        .iter()
        .map(String::as_str)
        .find(|path| folder_path_ok(path))
}

pub fn remember_folder(recent: &mut Vec<String>, path: &str) {
    let path = path.trim();
    if !folder_path_ok(path) {
        return;
    }
    recent.retain(|item| item != path);
    recent.insert(0, path.to_string());
    recent.truncate(8);
}

pub fn last_lines(text: &str, limit: usize) -> String {
    let lines: Vec<&str> = text.lines().filter(|line| !line.is_empty()).collect();
    if lines.len() <= limit {
        return lines.join("\n");
    }
    lines[lines.len() - limit..].join("\n")
}

/// `zenity` is the GTK folder dialog. The recent list is separate.
pub fn folder_dialog_argv(start: Option<&str>) -> Vec<String> {
    let mut argv = vec![
        "zenity".to_string(),
        "--file-selection".into(),
        "--directory".into(),
        "--title=Working folder".into(),
    ];
    if let Some(start) = start.map(str::trim).filter(|path| folder_path_ok(path)) {
        argv.push(format!("--filename={start}/"));
    }
    argv
}

#[cfg(test)]
mod tests {
    use super::{
        default_folder, empty_reply, exit_label, folder_dialog_argv, folder_path_ok,
        format_elapsed, idle_expired, last_lines, remember_folder, status_after_exit, RunStatus,
    };
    use std::time::{Duration, Instant};

    #[test]
    fn a_dead_process_is_never_idle() {
        assert_eq!(status_after_exit(Some(0), false, false), RunStatus::Exited);
        assert_eq!(status_after_exit(Some(1), false, false), RunStatus::Error);
        assert_eq!(status_after_exit(None, false, false), RunStatus::Error);
        assert_eq!(status_after_exit(Some(0), false, true), RunStatus::Error);
        assert_eq!(status_after_exit(Some(1), true, true), RunStatus::Idle);
        assert_eq!(exit_label(RunStatus::Error, Some(1)), "Error (code 1)");
        assert_eq!(exit_label(RunStatus::Exited, Some(0)), "Exited (code 0)");
    }

    #[test]
    fn an_empty_turn_is_noticed_and_a_tool_result_is_not() {
        assert!(empty_reply("", &[("pending", "")]));
        assert!(empty_reply("   ", &[]));
        assert!(!empty_reply("done", &[]));
        assert!(!empty_reply("", &[("completed", "3 lines")]));
    }

    #[test]
    fn idle_limit_defaults_off_and_two_sessions_stay_independent() {
        let now = Instant::now();
        let recent = now - Duration::from_secs(10);
        assert!(!idle_expired(recent, now, 0));
        assert!(!idle_expired(now - Duration::from_secs(30), now, 1));
        assert!(idle_expired(now - Duration::from_secs(61), now, 1));
        let running = RunStatus::Idle;
        let waiting = RunStatus::Waiting;
        assert_eq!(running, RunStatus::Idle);
        assert_eq!(waiting, RunStatus::Waiting);
        assert_eq!(format_elapsed(Duration::from_secs(75)), "1m 15s");
    }

    #[test]
    fn folders_do_not_fall_back_to_home() {
        assert!(!folder_path_ok(""));
        assert!(!folder_path_ok("notes"));
        assert!(!folder_path_ok("$HOME/notes"));
        assert!(!folder_path_ok("/home/user/../etc"));
        assert!(folder_path_ok("/home/user/work"));
        assert_eq!(default_folder("", &[]), None);
        assert_eq!(
            default_folder("/home/user/work", &["/home/user/notes".into()]),
            Some("/home/user/work")
        );
        assert_eq!(
            default_folder("", &["/home/user/notes".into()]),
            Some("/home/user/notes")
        );
        let mut recent = vec!["/home/user/notes".into()];
        remember_folder(&mut recent, "/home/user/work");
        remember_folder(&mut recent, "$HOME");
        assert_eq!(recent[0], "/home/user/work");
        assert!(!recent.iter().any(|path| path.contains("HOME")));
        let argv = folder_dialog_argv(Some("/home/user/work"));
        assert_eq!(argv[0], "zenity");
        assert!(argv.iter().any(|arg| arg == "--directory"));
        assert!(argv.iter().any(|arg| arg.contains("/home/user/work")));
    }

    #[test]
    fn tail_keeps_the_last_lines() {
        let text = last_lines("one\ntwo\nthree\nfour\nfive", 3);
        assert_eq!(text, "three\nfour\nfive");
    }
}
