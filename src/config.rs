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
    #[serde(default = "default_interval")]
    pub stats_interval_ms: u64,
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub endpoints: Vec<EndpointConfig>,
    #[serde(default)]
    pub harnesses: Vec<HarnessConfig>,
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
    #[serde(default)]
    pub default_model: Option<String>,
    /// True for a machine reached over the network, including a tailnet host.
    #[serde(default)]
    pub remote: bool,
    /// `user@host` or a hostname. OpenSSH uses the local keys. No password.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ssh_host: String,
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
            default_model: None,
            remote: false,
            ssh_host: String::new(),
            remote_command: Vec::new(),
            launch: LaunchSettings::default(),
            presets: Vec::new(),
        }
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

pub fn write_auto_stop(dir: &Path, value: bool) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|err| err.to_string())?;
    fs::write(
        dir.join("state.toml"),
        format!("auto_stop_server = {value}\n"),
    )
    .map_err(|err| err.to_string())
}

fn read_auto_stop_override(dir: &Path) -> Option<bool> {
    let text = fs::read_to_string(dir.join("state.toml")).ok()?;
    let value: toml::Value = toml::from_str(&text).ok()?;
    value.get("auto_stop_server").and_then(toml::Value::as_bool)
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

/// Read a bearer token from the environment variable named in the config.
/// The value is not logged. A missing variable is not an error.
pub fn bearer(endpoint: &EndpointConfig) -> Result<Option<String>, String> {
    let Some(name) = endpoint.api_key_env.as_deref() else {
        return Ok(None);
    };
    if name.is_empty() {
        return Ok(None);
    }
    if !is_env_name(name) {
        return Err(
            "api_key_env must be an environment variable name, not the secret itself".into(),
        );
    }
    match std::env::var(name) {
        Ok(value) if !value.is_empty() => Ok(Some(value)),
        _ => Ok(None),
    }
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
    use super::Config;

    #[test]
    fn example_documents_local_defaults_and_no_secrets() {
        let text = include_str!("../config/config.example.toml");
        let lower = text.to_ascii_lowercase();
        assert!(!lower.contains("sk-"));
        assert!(!text.contains("BEGIN "));
        assert!(!lower.contains("api_key ="));
        let config = Config::parse(text).unwrap();
        assert!(config.auto_stop_server);
        assert_eq!(config.endpoints[0].id, "inkling");
        assert_eq!(config.endpoints[0].base_url, "http://127.0.0.1:8080/v1");
        assert!(config.endpoints.iter().any(|item| item.id == "ollama"));
        assert_eq!(config.harnesses.len(), 3);
        assert_eq!(config.harnesses[0].kind, "acp");
        assert_eq!(config.harnesses[2].kind, "plain");
        assert!(config
            .server
            .command
            .iter()
            .any(|part| part.contains("/path/to/")));
        assert!(config.endpoints.iter().any(|item| item.presets.len() == 2));
        assert!(config.endpoints.iter().any(|item| item.is_remote()));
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
