// SPDX-License-Identifier: Apache-2.0

//! Per-request sampling and the llama-server command built from a base argv.
//!
//! The base command keeps every flag this module does not own. Owned flags are
//! removed and written again from the launch settings, so a preset cannot
//! leave a stale context size beside the new one.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const REMOTE_UNREACHABLE: &str = "remote unreachable";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RequestParams {
    /// `off`, `low`, `medium`, or `high`.
    #[serde(default = "reasoning_off")]
    pub reasoning: String,
    #[serde(default = "default_true")]
    pub show_reasoning: bool,
    #[serde(default)]
    pub temperature: Option<f32>,
    #[serde(default)]
    pub top_p: Option<f32>,
    #[serde(default)]
    pub top_k: Option<u32>,
    #[serde(default)]
    pub min_p: Option<f32>,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    #[serde(default)]
    pub system_prompt: String,
}

fn reasoning_off() -> String {
    "off".into()
}

fn default_true() -> bool {
    true
}

impl Default for RequestParams {
    fn default() -> Self {
        Self {
            reasoning: reasoning_off(),
            show_reasoning: true,
            temperature: None,
            top_p: None,
            top_k: None,
            min_p: None,
            max_tokens: None,
            system_prompt: String::new(),
        }
    }
}

impl RequestParams {
    pub fn reasoning_value(&self) -> Option<&str> {
        match self.reasoning.as_str() {
            "low" | "medium" | "high" => Some(self.reasoning.as_str()),
            _ => None,
        }
    }

    pub fn system_override(&self) -> Option<&str> {
        let text = self.system_prompt.trim();
        if text.is_empty() {
            None
        } else {
            Some(text)
        }
    }

    /// Fields an ACP prompt can carry without restarting the harness.
    pub fn acp_meta(&self) -> Option<Value> {
        let mut meta = serde_json::Map::new();
        if let Some(text) = self.system_override() {
            meta.insert("systemPromptOverride".into(), json!(text));
        }
        if let Some(effort) = self.reasoning_value() {
            meta.insert("reasoningEffort".into(), json!(effort));
            meta.insert(
                "chat_template_kwargs".into(),
                json!({"reasoning_effort": effort}),
            );
        }
        if let Some(value) = self.temperature {
            meta.insert("temperature".into(), json!(value));
        }
        if let Some(value) = self.top_p {
            meta.insert("top_p".into(), json!(value));
        }
        if let Some(value) = self.top_k {
            meta.insert("top_k".into(), json!(value));
        }
        if let Some(value) = self.min_p {
            meta.insert("min_p".into(), json!(value));
        }
        if let Some(value) = self.max_tokens {
            meta.insert("max_tokens".into(), json!(value));
        }
        if meta.is_empty() {
            None
        } else {
            Some(Value::Object(meta))
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LaunchSettings {
    #[serde(default = "default_ctx")]
    pub ctx: u32,
    #[serde(default = "default_cache")]
    pub cache_k: String,
    #[serde(default = "default_cache")]
    pub cache_v: String,
    #[serde(default = "default_true")]
    pub flash_attn: bool,
    #[serde(default = "default_layers")]
    pub gpu_layers: u32,
    #[serde(default)]
    pub ot: Vec<String>,
    #[serde(default = "default_threads")]
    pub threads: u32,
    #[serde(default = "default_parallel")]
    pub parallel: u32,
    #[serde(default)]
    pub speculative: bool,
    /// `off`, `cpu`, or `gpu`.
    #[serde(default = "vision_off")]
    pub vision: String,
    #[serde(default = "default_port")]
    pub port: u16,
}

fn default_ctx() -> u32 {
    32768
}
fn default_cache() -> String {
    "q8_0".into()
}
fn default_layers() -> u32 {
    99
}
fn default_threads() -> u32 {
    8
}
fn default_parallel() -> u32 {
    1
}
fn vision_off() -> String {
    "off".into()
}
fn default_port() -> u16 {
    8080
}

impl Default for LaunchSettings {
    fn default() -> Self {
        Self {
            ctx: default_ctx(),
            cache_k: default_cache(),
            cache_v: default_cache(),
            flash_attn: true,
            gpu_layers: default_layers(),
            ot: Vec::new(),
            threads: default_threads(),
            parallel: default_parallel(),
            speculative: false,
            vision: vision_off(),
            port: default_port(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Preset {
    pub name: String,
    #[serde(flatten)]
    pub settings: LaunchSettings,
}

pub const CTX_PRESETS: &[(u32, &str)] = &[
    (8192, "8K"),
    (16384, "16K"),
    (32768, "32K"),
    (65536, "64K"),
    (131072, "128K"),
];

pub fn ctx_label(ctx: u32) -> String {
    CTX_PRESETS
        .iter()
        .find(|(size, _)| *size == ctx)
        .map(|(_, label)| (*label).to_string())
        .unwrap_or_else(|| format!("{ctx}"))
}

/// `exps` becomes `exps=CPU`. A value that already has `=` is kept.
pub fn normalize_ot(items: &[String]) -> Vec<String> {
    items
        .iter()
        .map(|item| item.trim())
        .filter(|item| !item.is_empty())
        .map(|item| {
            if item.contains('=') {
                item.to_string()
            } else {
                format!("{item}=CPU")
            }
        })
        .collect()
}

pub fn parse_ot_list(text: &str) -> Vec<String> {
    normalize_ot(
        &text
            .split([',', '\n'])
            .map(|item| item.trim().to_string())
            .collect::<Vec<_>>(),
    )
}

pub fn vram_hot(used: u64, total: u64) -> bool {
    total > 0 && used.saturating_mul(100) >= total.saturating_mul(95)
}

const VALUE_FLAGS: &[&str] = &[
    "-c",
    "--ctx-size",
    "--cache-type-k",
    "--cache-type-v",
    "-ngl",
    "--n-gpu-layers",
    "-ot",
    "--override-tensor",
    "-t",
    "--threads",
    "-np",
    "--parallel",
    "--spec-type",
    "--port",
    "--mmproj",
];

const BOOL_FLAGS: &[&str] = &["--mmproj-offload", "--no-mmproj-offload"];

fn flag_name(token: &str) -> &str {
    token.split_once('=').map(|(name, _)| name).unwrap_or(token)
}

fn is_switch(token: &str) -> bool {
    token.starts_with('-') && token != "-"
}

/// Rebuild `base` with the launch settings applied.
///
/// Flags this function owns are stripped, including a repeated `-ot` list.
/// Every other token stays in its original place, then the settings are
/// appended.
pub fn build_command(base: &[String], settings: &LaunchSettings) -> Vec<String> {
    let mut kept = Vec::new();
    let mut index = 0;
    while index < base.len() {
        let token = &base[index];
        let name = flag_name(token);
        if name == "--flash-attn" || name == "-fa" {
            index += 1;
            if !token.contains('=') {
                if let Some(next) = base.get(index) {
                    if matches!(next.as_str(), "on" | "off" | "auto") {
                        index += 1;
                    }
                }
            }
            continue;
        }
        if BOOL_FLAGS.contains(&name) {
            index += 1;
            continue;
        }
        if VALUE_FLAGS.contains(&name) {
            let drop_mmproj = name == "--mmproj" && settings.vision == "off";
            let owned = name != "--mmproj" || drop_mmproj;
            if owned {
                index += 1;
                if !token.contains('=') {
                    if base.get(index).is_some_and(|next| !is_switch(next)) {
                        index += 1;
                    }
                }
                continue;
            }
        }
        kept.push(token.clone());
        index += 1;
    }
    kept.push("--ctx-size".into());
    kept.push(settings.ctx.to_string());
    kept.push("--cache-type-k".into());
    kept.push(settings.cache_k.clone());
    kept.push("--cache-type-v".into());
    kept.push(settings.cache_v.clone());
    kept.push("--flash-attn".into());
    kept.push(if settings.flash_attn { "on" } else { "off" }.into());
    kept.push("--n-gpu-layers".into());
    kept.push(settings.gpu_layers.to_string());
    for item in normalize_ot(&settings.ot) {
        kept.push("--override-tensor".into());
        kept.push(item);
    }
    kept.push("--threads".into());
    kept.push(settings.threads.to_string());
    kept.push("--parallel".into());
    kept.push(settings.parallel.to_string());
    kept.push("--spec-type".into());
    kept.push(
        if settings.speculative {
            "draft-simple"
        } else {
            "none"
        }
        .into(),
    );
    if settings.vision == "gpu" {
        kept.push("--mmproj-offload".into());
    } else if settings.vision == "cpu" {
        kept.push("--no-mmproj-offload".into());
    }
    kept.push("--port".into());
    kept.push(settings.port.to_string());
    kept
}

/// Flags read off an existing server command. Missing fields were not present.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CommandSettings {
    pub ctx: Option<u32>,
    pub cache_k: Option<String>,
    pub cache_v: Option<String>,
    pub flash_attn: Option<bool>,
    pub gpu_layers: Option<u32>,
    pub ot: Vec<String>,
    pub threads: Option<u32>,
    pub parallel: Option<u32>,
    pub speculative: Option<bool>,
    pub vision: Option<String>,
    pub port: Option<u16>,
}

fn take_value(argv: &[String], index: &mut usize, glued: Option<&str>) -> Option<String> {
    if let Some(value) = glued {
        return Some(value.to_string());
    }
    let next = argv.get(*index)?;
    if is_switch(next) {
        return None;
    }
    *index += 1;
    Some(next.clone())
}

fn ctx_from_name(token: &str) -> Option<u32> {
    let chars: Vec<char> = token.to_ascii_lowercase().chars().collect();
    let mut index = 0;
    while index < chars.len() {
        if chars[index].is_ascii_digit() {
            let start = index;
            while index < chars.len() && chars[index].is_ascii_digit() {
                index += 1;
            }
            if index < chars.len() && chars[index] == 'k' {
                let number: String = chars[start..index].iter().collect();
                if let Ok(thousands) = number.parse::<u32>() {
                    let size = thousands.saturating_mul(1024);
                    if CTX_PRESETS.iter().any(|(preset, _)| *preset == size) {
                        return Some(size);
                    }
                }
            }
        } else {
            index += 1;
        }
    }
    None
}

/// Read launch flags out of a server argv.
///
/// `--ctx-size` and `-c` win. If those are absent, a token such as
/// `llama-64k` or `start-64k.sh` supplies the context size. `128k` is not
/// read as `8k`.
pub fn parse_command_settings(argv: &[String]) -> CommandSettings {
    let mut parsed = CommandSettings::default();
    let mut index = 0;
    while index < argv.len() {
        let token = &argv[index];
        index += 1;
        let (name, glued) = match token.split_once('=') {
            Some((name, value)) if is_switch(name) => (name, Some(value)),
            _ => (token.as_str(), None),
        };
        if !is_switch(name) {
            continue;
        }
        match name {
            "-c" | "--ctx-size" => {
                if let Some(value) = take_value(argv, &mut index, glued) {
                    if let Ok(ctx) = value.parse::<u32>() {
                        parsed.ctx = Some(ctx);
                    }
                }
            }
            "--cache-type-k" => {
                if let Some(value) = take_value(argv, &mut index, glued) {
                    parsed.cache_k = Some(value);
                }
            }
            "--cache-type-v" => {
                if let Some(value) = take_value(argv, &mut index, glued) {
                    parsed.cache_v = Some(value);
                }
            }
            "--flash-attn" | "-fa" => {
                let value = take_value(argv, &mut index, glued);
                parsed.flash_attn = Some(match value.as_deref() {
                    Some("off") => false,
                    _ => true,
                });
            }
            "-ngl" | "--n-gpu-layers" => {
                if let Some(value) = take_value(argv, &mut index, glued) {
                    if let Ok(layers) = value.parse::<u32>() {
                        parsed.gpu_layers = Some(layers);
                    }
                }
            }
            "-ot" | "--override-tensor" => {
                if let Some(value) = take_value(argv, &mut index, glued) {
                    parsed.ot.push(value);
                }
            }
            "-t" | "--threads" => {
                if let Some(value) = take_value(argv, &mut index, glued) {
                    if let Ok(threads) = value.parse::<u32>() {
                        parsed.threads = Some(threads);
                    }
                }
            }
            "-np" | "--parallel" => {
                if let Some(value) = take_value(argv, &mut index, glued) {
                    if let Ok(parallel) = value.parse::<u32>() {
                        parsed.parallel = Some(parallel);
                    }
                }
            }
            "--spec-type" => {
                if let Some(value) = take_value(argv, &mut index, glued) {
                    parsed.speculative = Some(value != "none");
                }
            }
            "--mmproj-offload" => parsed.vision = Some("gpu".into()),
            "--no-mmproj-offload" => parsed.vision = Some("cpu".into()),
            "--port" => {
                if let Some(value) = take_value(argv, &mut index, glued) {
                    if let Ok(port) = value.parse::<u16>() {
                        parsed.port = Some(port);
                    }
                }
            }
            _ => {}
        }
    }
    if parsed.ctx.is_none() {
        parsed.ctx = argv.iter().find_map(|token| ctx_from_name(token));
    }
    if !parsed.ot.is_empty() {
        parsed.ot = normalize_ot(&parsed.ot);
    }
    parsed
}

/// Copy command flags onto launch settings that are still the defaults.
///
/// A saved context size, preset, or other explicit launch field is left
/// alone. Returns whether anything was copied.
pub fn adopt_command(settings: &mut LaunchSettings, command: &CommandSettings) -> bool {
    if *settings != LaunchSettings::default() || command == &CommandSettings::default() {
        return false;
    }
    if let Some(ctx) = command.ctx {
        settings.ctx = ctx;
    }
    if let Some(cache) = &command.cache_k {
        settings.cache_k = cache.clone();
    }
    if let Some(cache) = &command.cache_v {
        settings.cache_v = cache.clone();
    }
    if let Some(flash) = command.flash_attn {
        settings.flash_attn = flash;
    }
    if let Some(layers) = command.gpu_layers {
        settings.gpu_layers = layers;
    }
    if !command.ot.is_empty() {
        settings.ot = command.ot.clone();
    }
    if let Some(threads) = command.threads {
        settings.threads = threads;
    }
    if let Some(parallel) = command.parallel {
        settings.parallel = parallel;
    }
    if let Some(speculative) = command.speculative {
        settings.speculative = speculative;
    }
    if let Some(vision) = &command.vision {
        settings.vision = vision.clone();
    }
    if let Some(port) = command.port {
        settings.port = port;
    }
    true
}

/// `Some` when the form and the server command name different context sizes.
pub fn ctx_difference(form: u32, command: Option<u32>) -> Option<String> {
    let command = command?;
    if form == command {
        Some(format!(
            "Matches the server command ({}).",
            ctx_label(command)
        ))
    } else {
        Some(format!(
            "Server command uses {}. This form is {}.",
            ctx_label(command),
            ctx_label(form)
        ))
    }
}

pub fn command_preview(argv: &[String]) -> String {
    argv.iter()
        .map(|token| {
            if token.contains(' ') {
                format!("\"{token}\"")
            } else {
                token.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn ssh_host_ok(host: &str) -> bool {
    let host = host.trim();
    if host.is_empty() || host.len() > 200 {
        return false;
    }
    host.chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_' | '@'))
        && !host.contains('@')
        || host.matches('@').count() == 1
            && host
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_' | '@'))
}

fn ssh_base(host: &str) -> Vec<String> {
    vec![
        "ssh".into(),
        "-o".into(),
        "BatchMode=yes".into(),
        "-o".into(),
        "ConnectTimeout=8".into(),
        host.trim().into(),
        "--".into(),
    ]
}

/// Start argv. `-f` asks ssh to background after authentication so the window
/// does not hold the remote process. No password is included.
pub fn ssh_start(host: &str, remote: &[String]) -> Result<Vec<String>, String> {
    if !ssh_host_ok(host) {
        return Err("ssh host must be a hostname, not a password".into());
    }
    if remote.is_empty() {
        return Err("remote command is empty".into());
    }
    let mut argv = vec![
        "ssh".into(),
        "-f".into(),
        "-o".into(),
        "BatchMode=yes".into(),
        "-o".into(),
        "ConnectTimeout=8".into(),
        host.trim().into(),
        "--".into(),
    ];
    argv.extend(remote.iter().cloned());
    Ok(argv)
}

/// Stdio argv. `-T` keeps the session on the pipe so ACP JSON-RPC is unchanged.
/// No `-f`: the local ssh process is the harness child. No password is included.
pub fn ssh_stdio(
    host: &str,
    remote: &[String],
    workdir: &str,
    env: &std::collections::BTreeMap<String, String>,
) -> Result<Vec<String>, String> {
    if !ssh_host_ok(host) {
        return Err("ssh host must be a hostname, not a password".into());
    }
    if remote.is_empty() || remote.iter().any(|part| part.is_empty()) {
        return Err("command missing".into());
    }
    for (key, value) in env {
        if !crate::config::is_env_name(key) {
            return Err(format!("environment name {key} is not valid"));
        }
        if value.chars().any(|ch| ch == '\n' || ch == '\0') {
            return Err(format!("environment value for {key} is not valid"));
        }
    }
    let workdir = workdir.trim();
    if workdir.chars().any(|ch| ch.is_control()) {
        return Err("workdir is not valid".into());
    }
    let mut wrapped = Vec::new();
    if !workdir.is_empty() || !env.is_empty() {
        wrapped.push("env".into());
        if !workdir.is_empty() {
            wrapped.push("-C".into());
            wrapped.push(workdir.to_string());
        }
        for (key, value) in env {
            wrapped.push(format!("{key}={value}"));
        }
        wrapped.push("--".into());
    }
    wrapped.extend(remote.iter().cloned());
    let mut argv = vec![
        "ssh".into(),
        "-T".into(),
        "-o".into(),
        "BatchMode=yes".into(),
        "-o".into(),
        "ConnectTimeout=8".into(),
        host.trim().into(),
        "--".into(),
    ];
    argv.extend(wrapped);
    Ok(argv)
}

/// A short label for an SSH failure, when the text is one of the known cases.
pub fn classify_ssh_error(text: &str) -> Option<&'static str> {
    let lower = text.to_ascii_lowercase();
    if lower.contains("permission denied")
        || lower.contains("auth refused")
        || lower.contains("authentication failed")
        || lower.contains("authentication refused")
        || lower.contains("publickey")
    {
        return Some("auth refused");
    }
    if lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("could not resolve")
        || lower.contains("name or service not known")
        || lower.contains("no route to host")
        || lower.contains("network is unreachable")
        || lower.contains("connection refused")
        || lower.contains("host unreachable")
        || lower.contains("unreachable")
    {
        return Some("host unreachable");
    }
    if lower.contains("command missing")
        || lower.contains("command not found")
        || lower.contains("no such file")
        || lower.contains("not found")
    {
        return Some("command missing");
    }
    None
}

pub fn explain_ssh(text: &str) -> Option<String> {
    let kind = classify_ssh_error(text)?;
    let detail = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or(text)
        .trim();
    let lower = detail.to_ascii_lowercase();
    if lower == kind || lower.starts_with(&format!("{kind}:")) {
        return Some(detail.to_string());
    }
    Some(format!("{kind}: {detail}"))
}

/// Run a stop argv without blocking the window. The connect timeout bounds it.
pub fn detach_stop(argv: Vec<String>) {
    if argv.len() < 2 {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("ssh-stop".into())
        .spawn(move || {
            let _ = std::process::Command::new(&argv[0])
                .args(&argv[1..])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        });
}

/// Confirm a remote directory exists. `test -d` runs over the same BatchMode ssh.
pub fn ssh_test_dir(host: &str, path: &str) -> Result<Vec<String>, String> {
    if !ssh_host_ok(host) {
        return Err("ssh host must be a hostname, not a password".into());
    }
    if !crate::session::folder_path_ok(path) {
        return Err("folder must be an absolute path".into());
    }
    let mut argv = ssh_base(host);
    argv.extend(["test".into(), "-d".into(), "--".into(), path.trim().into()]);
    Ok(argv)
}

/// `ssh host -- test -d -- path`. Ok when the remote directory exists.
pub async fn ssh_dir_exists(host: &str, path: &str) -> Result<(), String> {
    let argv = ssh_test_dir(host, path)?;
    let mut cmd = tokio::process::Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    let output = cmd.output().await.map_err(|err| err.to_string())?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!("No folder {path} on {host}"))
    }
}

/// Stop argv. Signals only the remote program name (`pkill -x`), not a shell.
pub fn ssh_stop(host: &str, remote: &[String]) -> Result<Vec<String>, String> {
    if !ssh_host_ok(host) {
        return Err("ssh host must be a hostname, not a password".into());
    }
    let program = remote
        .first()
        .map(|token| {
            std::path::Path::new(token)
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or(token)
                .to_string()
        })
        .filter(|name| !name.is_empty() && !name.contains('/'))
        .ok_or_else(|| "remote command is empty".to_string())?;
    let mut argv = ssh_base(host);
    argv.extend(["pkill".into(), "-TERM".into(), "-x".into(), program]);
    Ok(argv)
}

#[cfg(test)]
mod tests {
    use super::{
        adopt_command, build_command, classify_ssh_error, normalize_ot, parse_command_settings,
        ssh_start, ssh_stdio, ssh_stop, ssh_test_dir, vram_hot, LaunchSettings, RequestParams,
    };

    #[test]
    fn command_keeps_unknown_flags_and_rewrites_ot() {
        let base = vec![
            "llama-server".into(),
            "--host".into(),
            "127.0.0.1".into(),
            "-m".into(),
            "/path/to/model.gguf".into(),
            "--port".into(),
            "8080".into(),
            "-c".into(),
            "4096".into(),
            "--weird-flag".into(),
            "keep".into(),
            "-ot".into(),
            "old=CPU".into(),
            "--flash-attn".into(),
            "auto".into(),
        ];
        let mut settings = LaunchSettings::default();
        settings.ctx = 32768;
        settings.port = 8091;
        settings.ot = vec!["exps".into(), "blk.12=CPU".into()];
        settings.flash_attn = true;
        settings.speculative = false;
        settings.vision = "off".into();
        let built = build_command(&base, &settings);
        assert_eq!(built[0], "llama-server");
        assert!(built.windows(2).any(|pair| pair == ["--host", "127.0.0.1"]));
        assert!(built
            .windows(2)
            .any(|pair| pair == ["-m", "/path/to/model.gguf"]));
        assert!(built
            .windows(2)
            .any(|pair| pair == ["--weird-flag", "keep"]));
        assert!(built.windows(2).any(|pair| pair == ["--ctx-size", "32768"]));
        assert!(!built.iter().any(|token| token == "4096"));
        assert!(!built.iter().any(|token| token == "old=CPU"));
        let ports: Vec<_> = built
            .windows(2)
            .filter(|pair| pair[0] == "--port")
            .map(|pair| pair[1].as_str())
            .collect();
        assert_eq!(ports, vec!["8091"]);
        assert!(built
            .windows(2)
            .any(|pair| pair == ["--override-tensor", "exps=CPU"]));
        assert!(built
            .windows(2)
            .any(|pair| pair == ["--override-tensor", "blk.12=CPU"]));
        assert!(built.windows(2).any(|pair| pair == ["--flash-attn", "on"]));
        assert!(built.windows(2).any(|pair| pair == ["--spec-type", "none"]));
        assert!(!built.iter().any(|token| token == "--mmproj-offload"));
    }

    #[test]
    fn vision_gpu_keeps_mmproj_and_offloads() {
        let base = vec![
            "llama-server".into(),
            "--mmproj".into(),
            "/path/to/mmproj.gguf".into(),
        ];
        let mut settings = LaunchSettings::default();
        settings.vision = "gpu".into();
        let built = build_command(&base, &settings);
        assert!(built
            .windows(2)
            .any(|pair| pair == ["--mmproj", "/path/to/mmproj.gguf"]));
        assert!(built.iter().any(|token| token == "--mmproj-offload"));
        settings.vision = "off".into();
        let off = build_command(&base, &settings);
        assert!(!off.iter().any(|token| token == "--mmproj"));
        assert!(!off.iter().any(|token| token.contains("mmproj.gguf")));
    }

    #[test]
    fn ot_list_defaults_to_cpu() {
        assert_eq!(
            normalize_ot(&["exps".into(), " blk.3=CPU ".into(), "".into()]),
            vec!["exps=CPU".to_string(), "blk.3=CPU".to_string()]
        );
    }

    #[test]
    fn vram_warns_over_95_percent() {
        assert!(vram_hot(96, 100));
        assert!(vram_hot(9500, 10000));
        assert!(!vram_hot(94, 100));
        assert!(!vram_hot(0, 0));
    }

    #[test]
    fn ssh_uses_keys_and_not_a_password() {
        let start = ssh_start(
            "gpu-box.example",
            &["llama-server".into(), "--port".into(), "8091".into()],
        )
        .unwrap();
        assert!(start.iter().any(|token| token == "BatchMode=yes"));
        assert!(start.iter().any(|token| token == "gpu-box.example"));
        assert!(start.iter().any(|token| token == "llama-server"));
        assert!(!start.iter().any(|token| token.contains("password")));
        let stop = ssh_stop("gpu-box.example", &["/usr/local/bin/llama-server".into()]).unwrap();
        assert!(stop.windows(4).any(|part| {
            part[0] == "pkill" && part[1] == "-TERM" && part[2] == "-x" && part[3] == "llama-server"
        }));
        assert!(ssh_start("bad host", &["llama-server".into()]).is_err());
        let probe = ssh_test_dir("user@gpu-box.example", "/home/user/work").unwrap();
        assert!(probe.iter().any(|token| token == "BatchMode=yes"));
        assert!(probe
            .windows(2)
            .any(|pair| pair[0] == "test" && pair[1] == "-d"));
        assert!(probe.iter().any(|token| token == "/home/user/work"));
        assert!(ssh_test_dir("user@gpu-box.example", "relative").is_err());
        assert!(ssh_test_dir("user@gpu-box.example", "$HOME/work").is_err());
    }

    #[test]
    fn ssh_stdio_holds_the_pipe_and_wraps_the_remote_command() {
        let mut env = std::collections::BTreeMap::new();
        env.insert("AGENT_HOME".into(), "/path/to/work".into());
        let argv = ssh_stdio(
            "gpu-box.example",
            &[
                "grok".into(),
                "agent".into(),
                "--always-approve".into(),
                "stdio".into(),
            ],
            "/path/to/work",
            &env,
        )
        .unwrap();
        assert_eq!(argv[0], "ssh");
        assert!(argv.iter().any(|token| token == "-T"));
        assert!(!argv.iter().any(|token| token == "-f"));
        assert!(argv.iter().any(|token| token == "BatchMode=yes"));
        assert!(argv.iter().any(|token| token == "ConnectTimeout=8"));
        assert!(!argv.iter().any(|token| token.contains("password")));
        let host = argv
            .iter()
            .position(|token| token == "gpu-box.example")
            .unwrap();
        assert_eq!(argv[host + 1], "--");
        let env_at = argv.iter().position(|token| token == "env").unwrap();
        assert!(env_at > host);
        assert!(argv
            .windows(2)
            .any(|pair| pair[0] == "-C" && pair[1] == "/path/to/work"));
        assert!(argv.iter().any(|token| token == "AGENT_HOME=/path/to/work"));
        assert!(argv
            .windows(2)
            .any(|pair| pair[0] == "grok" && pair[1] == "agent"));
        assert_eq!(argv.last().map(String::as_str), Some("stdio"));
        let bare = ssh_stdio("other.example", &["hermes".into(), "acp".into()], "", &env).unwrap();
        assert!(!bare.iter().any(|token| token == "-C"));
        assert!(ssh_stdio("bad host", &["grok".into()], "", &Default::default()).is_err());
        let missing = ssh_stdio("gpu-box.example", &[], "", &Default::default()).unwrap_err();
        assert!(missing.contains("command missing"));
        assert_eq!(
            classify_ssh_error("Permission denied (publickey)."),
            Some("auth refused")
        );
        assert_eq!(
            classify_ssh_error(
                "ssh: connect to host gpu-box.example port 22: Connection timed out"
            ),
            Some("host unreachable")
        );
        assert_eq!(
            classify_ssh_error(
                "Could not resolve hostname gpu-box.example: Name or service not known"
            ),
            Some("host unreachable")
        );
        assert_eq!(
            classify_ssh_error("bash: grok: command not found"),
            Some("command missing")
        );
        let once = super::explain_ssh(
            "ssh: Could not resolve hostname gpu-box.example: Name or service not known",
        )
        .unwrap();
        assert_eq!(
            once,
            "host unreachable: ssh: Could not resolve hostname gpu-box.example: Name or service not known"
        );
        assert_eq!(super::explain_ssh(&once).as_deref(), Some(once.as_str()));
    }

    #[test]
    fn command_context_fills_a_default_form_and_reads_a_64k_script() {
        let flagged = parse_command_settings(&[
            "llama-server".into(),
            "--ctx-size".into(),
            "65536".into(),
            "--port".into(),
            "8091".into(),
        ]);
        assert_eq!(flagged.ctx, Some(65536));
        assert_eq!(flagged.port, Some(8091));
        let script = parse_command_settings(&["llama-64k.sh".into()]);
        assert_eq!(script.ctx, Some(65536));
        assert_eq!(
            parse_command_settings(&["run-128k".into()]).ctx,
            Some(131072)
        );
        let mut settings = LaunchSettings::default();
        assert!(adopt_command(&mut settings, &script));
        assert_eq!(settings.ctx, 65536);
        settings.ctx = 8192;
        assert!(!adopt_command(&mut settings, &flagged));
        assert_eq!(settings.ctx, 8192);
    }

    #[test]
    fn request_meta_skips_reasoning_when_off() {
        let mut params = RequestParams::default();
        assert!(params.acp_meta().is_none());
        params.reasoning = "medium".into();
        params.temperature = Some(0.2);
        let meta = params.acp_meta().unwrap();
        assert_eq!(meta["reasoningEffort"], "medium");
        let temperature = meta["temperature"].as_f64().unwrap();
        assert!((temperature - 0.2).abs() < 1e-5);
    }
}
