// SPDX-License-Identifier: Apache-2.0

//! `~/.config/agent-viewer/config.toml`, or `$XDG_CONFIG_HOME/agent-viewer/config.toml`.

use crate::history::home_dir;
use crate::launch::{LaunchSettings, Preset};
use crate::redact::redact;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

pub const EXAMPLE: &str = include_str!("../config/config.example.toml");

fn default_true() -> bool {
    true
}

fn default_interval() -> u64 {
    3000
}

fn default_inkling() -> String {
    "inkling".into()
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Config {
    #[serde(default)]
    pub work_dir: String,
    #[serde(default = "default_true")]
    pub auto_stop_server: bool,
    /// Stop a harness that has been idle for this many minutes. 0 leaves it running.
    #[serde(default)]
    pub idle_stop_minutes: u64,
    /// Opt-in Unix socket at `$XDG_RUNTIME_DIR/lumen/control.sock`. Off by default.
    #[serde(default)]
    pub control_socket: bool,
    #[serde(default = "default_interval")]
    pub stats_interval_ms: u64,
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub endpoints: Vec<EndpointConfig>,
    #[serde(default)]
    pub harnesses: Vec<HarnessConfig>,
    /// Machines the agent process can run on. Local is always offered in the window.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub machines: Vec<MachineConfig>,
    /// `[harness.<id>]` overlays, merged into `harnesses` by id.
    #[serde(
        default,
        rename = "harness",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub harness_overlay: BTreeMap<String, HarnessOverlay>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct HarnessOverlay {
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub model_arg: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct ServerConfig {
    #[serde(default)]
    pub command: Vec<String>,
    #[serde(default = "default_inkling")]
    pub endpoint: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct EndpointConfig {
    pub id: String,
    pub label: String,
    pub base_url: String,
    #[serde(default)]
    pub api_key_env: Option<String>,
    /// Secret Service account under the `lumen` service. A name, never the secret.
    #[serde(default)]
    pub api_key_keyring: Option<String>,
    #[serde(default)]
    pub default_model: Option<String>,
    /// True for a machine reached over the network, including a tailnet host.
    #[serde(default)]
    pub remote: bool,
    /// `user@host` or a hostname. OpenSSH uses the local keys. No password.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ssh_host: String,
    /// Id of a `[[machines]]` entry when this server runs on that machine.
    /// A localhost URL then belongs to the remote agent. Lumen does not probe it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub machine: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remote_command: Vec<String>,
    #[serde(default)]
    pub launch: LaunchSettings,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub presets: Vec<Preset>,
}

impl EndpointConfig {
    pub fn fallback() -> Self {
        Self {
            id: "local".into(),
            label: "Local".into(),
            base_url: "http://127.0.0.1:8080/v1".into(),
            api_key_env: None,
            api_key_keyring: None,
            default_model: None,
            remote: false,
            ssh_host: String::new(),
            machine: String::new(),
            remote_command: Vec::new(),
            launch: LaunchSettings::default(),
            presets: Vec::new(),
        }
    }

    pub fn asks_for_key(&self) -> bool {
        self.api_key_env
            .as_deref()
            .is_some_and(|name| !name.is_empty())
            || self
                .api_key_keyring
                .as_deref()
                .is_some_and(|name| !name.is_empty())
    }

    pub fn is_remote(&self) -> bool {
        if self.remote {
            return true;
        }
        let Ok(url) = crate::http_client::parse_http_url(&self.base_url) else {
            return false;
        };
        !matches!(url.host.as_str(), "127.0.0.1" | "localhost" | "::1")
    }

    /// A llama-server Lumen starts and stops over SSH. A cloud API is remote
    /// but has no process to launch.
    pub fn launches_over_ssh(&self) -> bool {
        !self.ssh_host.is_empty() && !self.remote_command.is_empty()
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct HarnessConfig {
    pub id: String,
    pub label: String,
    pub kind: String,
    #[serde(default)]
    pub command: Vec<String>,
    #[serde(default = "default_true")]
    pub always_approve: bool,
    #[serde(default)]
    pub system_prompt: Option<String>,
    /// Variables passed to this harness process only.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Argv template appended at spawn. `{model}`, `{endpoint}`, `{base_url}`.
    #[serde(default)]
    pub model_arg: Option<String>,
    /// `endpoints`, `native`, or `both`. Empty means endpoints.
    /// Plain chat always uses endpoints.
    #[serde(default)]
    pub models: String,
}

/// Which model list a harness may use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelMode {
    Endpoints,
    Native,
    Both,
}

impl HarnessConfig {
    pub fn model_mode(&self) -> ModelMode {
        if self.kind == "plain" {
            return ModelMode::Endpoints;
        }
        match self.models.as_str() {
            "native" => ModelMode::Native,
            "both" => ModelMode::Both,
            _ => ModelMode::Endpoints,
        }
    }

    pub fn accepts_endpoints(&self) -> bool {
        matches!(self.model_mode(), ModelMode::Endpoints | ModelMode::Both)
    }

    pub fn accepts_native(&self) -> bool {
        matches!(self.model_mode(), ModelMode::Native | ModelMode::Both)
    }
}

/// One computer the ACP harness can run on, reached over SSH stdio.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct MachineConfig {
    pub id: String,
    pub label: String,
    /// SSH destination: a hostname or `user@host`. Never a password.
    pub ssh: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub workdir: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Harness id to argv. A missing id uses that harness's own command.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub harness_command: BTreeMap<String, Vec<String>>,
}

impl MachineConfig {
    pub fn command_for(&self, harness_id: &str, fallback: &[String]) -> Vec<String> {
        self.harness_command
            .get(harness_id)
            .cloned()
            .filter(|argv| !argv.is_empty())
            .unwrap_or_else(|| fallback.to_vec())
    }
}

impl Config {
    pub fn parse(text: &str) -> Result<Self, String> {
        let mut config: Self = toml::from_str(text)
            .map_err(|err| redact(&format!("could not parse config: {err}")))?;
        config.apply_overlays();
        Ok(config)
    }

    fn apply_overlays(&mut self) {
        let overlays = std::mem::take(&mut self.harness_overlay);
        for (id, extra) in overlays {
            let Some(harness) = self.harnesses.iter_mut().find(|item| item.id == id) else {
                continue;
            };
            for (key, value) in extra.env {
                harness.env.insert(key, value);
            }
            if extra.model_arg.is_some() {
                harness.model_arg = extra.model_arg;
            }
        }
    }

    pub fn stats_period(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.stats_interval_ms.max(1000))
    }
}

pub fn config_dir() -> PathBuf {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg).join("agent-viewer");
        }
    }
    home_dir().join(".config").join("agent-viewer")
}

pub fn ensure_example(dir: &Path) -> Result<PathBuf, String> {
    fs::create_dir_all(dir).map_err(|err| err.to_string())?;
    let path = dir.join("config.toml");
    if !path.exists() {
        fs::write(&path, EXAMPLE).map_err(|err| err.to_string())?;
    }
    Ok(path)
}

pub fn load(dir: &Path) -> Result<Config, String> {
    let path = ensure_example(dir)?;
    let text = fs::read_to_string(&path).map_err(|err| err.to_string())?;
    let mut config = Config::parse(&text)?;
    if let Some(value) = read_auto_stop_override(dir) {
        config.auto_stop_server = value;
    }
    Ok(config)
}

pub fn save(dir: &Path, config: &Config) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|err| err.to_string())?;
    let text = toml::to_string_pretty(config)
        .map_err(|err| redact(&format!("could not write config: {err}")))?;
    fs::write(dir.join("config.toml"), text).map_err(|err| err.to_string())
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct StateFile {
    #[serde(default)]
    auto_stop_server: Option<bool>,
    #[serde(default)]
    last_folder: String,
    #[serde(default)]
    recent_folders: Vec<String>,
}

fn read_state(dir: &Path) -> StateFile {
    let text = fs::read_to_string(dir.join("state.toml")).unwrap_or_default();
    toml::from_str(&text).unwrap_or_default()
}

fn write_state(dir: &Path, state: &StateFile) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|err| err.to_string())?;
    let text = toml::to_string_pretty(state).map_err(|err| err.to_string())?;
    fs::write(dir.join("state.toml"), text).map_err(|err| err.to_string())
}

pub fn write_auto_stop(dir: &Path, value: bool) -> Result<(), String> {
    let mut state = read_state(dir);
    state.auto_stop_server = Some(value);
    write_state(dir, &state)
}

pub fn read_folders(dir: &Path) -> (String, Vec<String>) {
    let state = read_state(dir);
    (state.last_folder, state.recent_folders)
}

pub fn write_folders(dir: &Path, last: &str, recent: &[String]) -> Result<(), String> {
    let mut state = read_state(dir);
    state.last_folder = last.to_string();
    state.recent_folders = recent.to_vec();
    write_state(dir, &state)
}

fn read_auto_stop_override(dir: &Path) -> Option<bool> {
    read_state(dir).auto_stop_server
}

pub fn resolve_work_dir(config: &Config) -> PathBuf {
    let configured = config.work_dir.trim();
    if configured.is_empty() {
        return std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    }
    let path = PathBuf::from(configured);
    if path.is_absolute() {
        path
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    }
}

/// Read a bearer token from the named environment variable, then from the
/// Secret Service account named in the config. The value is not logged.
/// A missing variable or keyring entry is not an error.
pub fn bearer(endpoint: &EndpointConfig) -> Result<Option<String>, String> {
    if let Some(name) = endpoint.api_key_env.as_deref() {
        if !name.is_empty() {
            if !is_env_name(name) {
                return Err(
                    "api_key_env must be an environment variable name, not the secret itself"
                        .into(),
                );
            }
            if let Ok(value) = std::env::var(name) {
                if !value.is_empty() {
                    return Ok(Some(value));
                }
            }
        }
    }
    if let Some(account) = endpoint.api_key_keyring.as_deref() {
        if !account.is_empty() {
            if !is_key_name(account) {
                return Err("api_key_keyring must be a name, not the secret itself".into());
            }
            if let Some(value) = keyring_secret(account) {
                return Ok(Some(value));
            }
        }
    }
    Ok(None)
}

/// `Key found` or `Key missing` when this endpoint names a key source.
/// The text never includes the secret.
pub fn key_line(endpoint: &EndpointConfig) -> Option<&'static str> {
    if !endpoint.asks_for_key() {
        return None;
    }
    match bearer(endpoint) {
        Ok(Some(_)) => Some("Key found"),
        _ => Some("Key missing"),
    }
}

fn keyring_secret(account: &str) -> Option<String> {
    let (tx, rx) = std::sync::mpsc::channel();
    let account = account.to_string();
    std::thread::Builder::new()
        .name("keyring".into())
        .spawn(move || {
            let value = keyring::Entry::new("lumen", &account)
                .ok()
                .and_then(|entry| entry.get_password().ok())
                .filter(|value| !value.is_empty());
            let _ = tx.send(value);
        })
        .ok()?;
    rx.recv_timeout(std::time::Duration::from_millis(400))
        .ok()
        .flatten()
}

pub fn is_key_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
}

pub fn is_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_') && name.len() <= 128
}

#[cfg(test)]
mod tests {
    use super::{bearer, key_line, Config, EndpointConfig};

    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn example_documents_local_defaults_and_no_secrets() {
        let text = include_str!("../config/config.example.toml");
        let lower = text.to_ascii_lowercase();
        assert!(!lower.contains("sk-"));
        assert!(!text.contains("BEGIN "));
        assert!(!lower.contains("api_key ="));
        let config = Config::parse(text).unwrap();
        assert!(config.auto_stop_server);
        assert_eq!(config.idle_stop_minutes, 0);
        assert!(!config.control_socket);
        assert!(text.contains("control_socket = false"));
        assert_eq!(config.endpoints[0].id, "inkling");
        assert_eq!(config.endpoints[0].base_url, "http://127.0.0.1:8080/v1");
        assert!(config.endpoints.iter().any(|item| item.id == "ollama"));
        assert!(config.harnesses.iter().any(|item| item.id == "opencode"));
        assert!(config.harnesses.iter().any(|item| item.id == "cursor"));
        assert!(config
            .harnesses
            .iter()
            .any(|item| item.id == "grok-cloud" && item.label == "Grok Build (cloud)"));
        let cloud = config
            .harnesses
            .iter()
            .find(|item| item.id == "grok-cloud")
            .unwrap();
        assert!(cloud.env.is_empty());
        assert!(cloud.command.iter().all(
            |part| !part.contains("GROK_HOME") && !part.to_ascii_lowercase().contains("token")
        ));
        let opencode = config
            .harnesses
            .iter()
            .find(|item| item.id == "opencode")
            .unwrap();
        assert_eq!(opencode.command, vec!["opencode".to_string(), "acp".into()]);
        assert_eq!(opencode.model_mode(), super::ModelMode::Both);
        assert_eq!(
            config
                .harnesses
                .iter()
                .find(|item| item.id == "grok-cloud")
                .unwrap()
                .model_mode(),
            super::ModelMode::Native
        );
        assert_eq!(
            config
                .harnesses
                .iter()
                .find(|item| item.id == "cursor")
                .unwrap()
                .model_mode(),
            super::ModelMode::Native
        );
        assert!(config
            .harnesses
            .iter()
            .find(|item| item.id == "grok")
            .unwrap()
            .accepts_endpoints());
        assert_eq!(
            config
                .harnesses
                .iter()
                .find(|item| item.id == "cursor")
                .unwrap()
                .command,
            vec!["agent".to_string(), "acp".into()]
        );
        assert_eq!(
            config.harnesses.last().map(|item| item.kind.as_str()),
            Some("plain")
        );
        let xai = config
            .endpoints
            .iter()
            .find(|item| item.id == "xai")
            .unwrap();
        assert!(xai.is_remote());
        assert!(!xai.launches_over_ssh());
        assert!(config.endpoints.iter().any(|item| item.launches_over_ssh()));
        assert!(!text.contains("tailnet"));
        assert!(config
            .server
            .command
            .iter()
            .any(|part| part.contains("/path/to/")));
        assert!(config.endpoints.iter().any(|item| item.presets.len() == 2));
        assert!(config.endpoints.iter().any(|item| item.is_remote()));
        assert!(config
            .machines
            .iter()
            .any(|item| item.ssh == "user@gpu-box.example"));
    }

    #[test]
    fn machines_parse_ssh_target_workdir_env_and_command_override() {
        let text = r#"
[[harnesses]]
id = "grok"
label = "Grok Build"
kind = "acp"
command = ["grok", "agent", "stdio"]

[[machines]]
id = "gpu"
label = "GPU box"
ssh = "user@gpu-box.example"
workdir = "/home/user/work"

[machines.env]
AGENT_HOME = "/home/user/work"

[machines.harness_command]
grok = ["grok", "agent", "--always-approve", "stdio"]

[[endpoints]]
id = "gpu-local"
label = "GPU llama"
base_url = "http://127.0.0.1:8080/v1"
machine = "gpu"
default_model = "local"

[[endpoints]]
id = "gpu"
label = "GPU box"
base_url = "http://gpu-box.example:8091/v1"
remote = true
ssh_host = "user@gpu-box.example"
"#;
        let config = Config::parse(text).unwrap();
        let machine = config
            .machines
            .iter()
            .find(|item| item.id == "gpu")
            .unwrap();
        assert_eq!(machine.label, "GPU box");
        assert_eq!(machine.ssh, "user@gpu-box.example");
        assert_eq!(machine.workdir, "/home/user/work");
        assert_eq!(
            machine.env.get("AGENT_HOME").map(String::as_str),
            Some("/home/user/work")
        );
        assert_eq!(
            machine.command_for("grok", &["fallback".into()]),
            vec![
                "grok".to_string(),
                "agent".into(),
                "--always-approve".into(),
                "stdio".into()
            ]
        );
        assert_eq!(
            machine.command_for("plain", &["plain".into()]),
            vec!["plain".to_string()]
        );
        let local = config
            .endpoints
            .iter()
            .find(|item| item.id == "gpu-local")
            .unwrap();
        assert_eq!(local.machine, "gpu");
        assert!(!local.is_remote());
        let tailnet = config
            .endpoints
            .iter()
            .find(|item| item.id == "gpu")
            .unwrap();
        assert!(tailnet.is_remote());
        assert!(tailnet.base_url.contains("gpu-box.example"));
    }

    #[test]
    fn key_status_names_a_variable_and_never_prints_the_secret() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let endpoint = EndpointConfig {
            id: "xai".into(),
            label: "xAI".into(),
            base_url: "https://api.x.ai/v1".into(),
            api_key_env: Some("LUMEN_TEST_KEY".into()),
            api_key_keyring: Some("xai".into()),
            ..EndpointConfig::fallback()
        };
        unsafe { std::env::remove_var("LUMEN_TEST_KEY") };
        assert_eq!(key_line(&endpoint), Some("Key missing"));
        unsafe { std::env::set_var("LUMEN_TEST_KEY", "supersecretvalue") };
        let line = key_line(&endpoint);
        unsafe { std::env::remove_var("LUMEN_TEST_KEY") };
        assert_eq!(line, Some("Key found"));
        let shown = format!("{line:?}");
        assert!(!shown.contains("supersecretvalue"));
        let bad = EndpointConfig {
            api_key_keyring: Some("not a name".into()),
            api_key_env: None,
            ..endpoint
        };
        assert!(bearer(&bad).unwrap_err().contains("name"));
    }

    #[test]
    fn presets_round_trip_through_toml() {
        let text = r#"
[[endpoints]]
id = "inkling"
label = "Inkling"
base_url = "http://127.0.0.1:8080/v1"

[[endpoints.presets]]
name = "Fast 32K"
ctx = 32768
cache_k = "q8_0"
cache_v = "q4_0"
flash_attn = true
gpu_layers = 99
ot = ["exps=CPU"]
threads = 8
parallel = 1
speculative = false
vision = "off"
port = 8080

[[endpoints.presets]]
name = "Quality 64K"
ctx = 65536
cache_k = "f16"
cache_v = "f16"
flash_attn = true
gpu_layers = 99
ot = []
threads = 8
parallel = 1
speculative = true
vision = "gpu"
port = 8080
"#;
        let config = Config::parse(text).unwrap();
        let presets = &config.endpoints[0].presets;
        assert_eq!(presets[0].name, "Fast 32K");
        assert_eq!(presets[0].settings.ctx, 32768);
        assert_eq!(presets[0].settings.ot, vec!["exps=CPU".to_string()]);
        assert_eq!(presets[1].name, "Quality 64K");
        assert!(presets[1].settings.speculative);
        assert_eq!(presets[1].settings.vision, "gpu");
        let raw = toml::to_string(&config).unwrap();
        let again = Config::parse(&raw).unwrap();
        assert_eq!(again.endpoints[0].presets, presets.clone());
    }

    #[test]
    fn harness_env_table_merges_onto_the_matching_id() {
        let text = r#"
[[harnesses]]
id = "grok_build"
label = "Grok Build"
kind = "acp"
command = ["grok", "agent", "stdio"]

[harness.grok_build.env]
GROK_HOME = "/path/to/grok-home"

[harness.grok_build]
model_arg = "--model {model}"
"#;
        let config = Config::parse(text).unwrap();
        assert!(config.harness_overlay.is_empty());
        let harness = &config.harnesses[0];
        assert_eq!(
            harness.env.get("GROK_HOME").map(String::as_str),
            Some("/path/to/grok-home")
        );
        assert_eq!(harness.model_arg.as_deref(), Some("--model {model}"));
    }
}
