// SPDX-License-Identifier: Apache-2.0

//! Model catalogs a harness reports over ACP, plus the `opencode models` text.

use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListedModel {
    pub id: String,
    pub name: String,
}

/// How to tell the running agent which model to use.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModelSwitch {
    /// `session/set_config_option`. A string value is what OpenCode accepts.
    /// The spec form is `{ "type": "id", "value": "..." }`.
    Config {
        config_id: String,
        string_value: bool,
    },
    /// Legacy `session/set_model`.
    SetModel,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionModels {
    pub models: Vec<ListedModel>,
    pub current: String,
    pub switch: ModelSwitch,
}

/// Read models from a `session/new` result, a config-option response, or an
/// older Grok `_meta` block. An empty list means the agent did not advertise
/// a catalog; callers keep the previous `session/set_model` behavior.
pub fn session_models(result: &Value) -> SessionModels {
    let mut models = Vec::new();
    let mut current = String::new();
    let mut switch = ModelSwitch::SetModel;
    if let Some(options) = result.get("configOptions").and_then(Value::as_array) {
        take_config_options(options, &mut models, &mut current, &mut switch);
    }
    if models.is_empty() {
        if let Some(list) = result
            .pointer("/models/availableModels")
            .and_then(Value::as_array)
        {
            for item in list {
                push_leaf(item, &mut models);
            }
        }
    }
    if models.is_empty() {
        if let Some(list) = result
            .pointer("/_meta/x.ai~1sessionConfig/options")
            .and_then(Value::as_array)
        {
            for item in list {
                let category = item.get("category").and_then(Value::as_str).unwrap_or("");
                if category == "model" {
                    push_meta_model(item, &mut models, &mut current);
                }
            }
        }
    }
    if current.is_empty() {
        current = result
            .pointer("/models/currentModelId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
    }
    models.retain(|model| !model.id.is_empty());
    dedup(&mut models);
    SessionModels {
        models,
        current,
        switch,
    }
}

/// `opencode models` prints one `provider/model` id per line.
pub fn parse_opencode_models(text: &str) -> Vec<ListedModel> {
    let mut models = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if !is_model_id(line) {
            continue;
        }
        models.push(ListedModel {
            id: line.to_string(),
            name: line.to_string(),
        });
    }
    dedup(&mut models);
    models
}

/// Probe a harness the same way the model menu does.
///
/// The menu runs `<command> models` only when the executable name is
/// `opencode`. Anything else has no standalone probe; the caller treats that
/// as a failed fetch.
pub async fn probe_native_models(command: &[String]) -> Result<Vec<String>, String> {
    let Some(binary) = command.first() else {
        return Err("harness command is empty".into());
    };
    let name = std::path::Path::new(binary)
        .file_name()
        .and_then(|item| item.to_str())
        .unwrap_or("");
    if name != "opencode" {
        return Err("this harness has no model probe".into());
    }
    let listed = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        tokio::process::Command::new(binary).arg("models").output(),
    )
    .await;
    match listed {
        Ok(Ok(output)) if output.status.success() => {
            let models = parse_opencode_models(&String::from_utf8_lossy(&output.stdout))
                .into_iter()
                .map(|model| model.id)
                .collect::<Vec<_>>();
            if models.is_empty() {
                Err("model probe returned no models".into())
            } else {
                Ok(models)
            }
        }
        Ok(Ok(output)) => Err(format!("model probe exited {}", output.status)),
        Ok(Err(error)) => Err(error.to_string()),
        Err(_) => Err("model probe timed out".into()),
    }
}

fn take_config_options(
    options: &[Value],
    models: &mut Vec<ListedModel>,
    current: &mut String,
    switch: &mut ModelSwitch,
) {
    for option in options {
        if !is_model_option(option) {
            continue;
        }
        let config_id = option
            .get("configId")
            .or_else(|| option.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("model")
            .to_string();
        let string_value = option.get("configId").is_none() && option.get("id").is_some();
        *switch = ModelSwitch::Config {
            config_id,
            string_value,
        };
        if let Some(value) = option.get("currentValue").and_then(Value::as_str) {
            *current = value.to_string();
        }
        if let Some(list) = option.get("options").and_then(Value::as_array) {
            collect_leaves(list, models);
        }
    }
}

fn is_model_option(option: &Value) -> bool {
    let category = option.get("category").and_then(Value::as_str).unwrap_or("");
    let id = option
        .get("configId")
        .or_else(|| option.get("id"))
        .and_then(Value::as_str)
        .unwrap_or("");
    category == "model" || id == "model"
}

fn collect_leaves(list: &[Value], models: &mut Vec<ListedModel>) {
    for item in list {
        if let Some(nested) = item.get("options").and_then(Value::as_array) {
            collect_leaves(nested, models);
            continue;
        }
        if let Some(nested) = item.get("values").and_then(Value::as_array) {
            collect_leaves(nested, models);
            continue;
        }
        push_leaf(item, models);
    }
}

fn push_leaf(item: &Value, models: &mut Vec<ListedModel>) {
    let Some(id) = item
        .get("value")
        .or_else(|| item.get("modelId"))
        .and_then(Value::as_str)
    else {
        return;
    };
    let name = item
        .get("name")
        .or_else(|| item.get("label"))
        .and_then(Value::as_str)
        .unwrap_or(id);
    models.push(ListedModel {
        id: id.to_string(),
        name: name.to_string(),
    });
}

fn push_meta_model(item: &Value, models: &mut Vec<ListedModel>, current: &mut String) {
    let Some(id) = item.get("id").and_then(Value::as_str) else {
        return;
    };
    if id == "model" {
        return;
    }
    let name = item
        .get("label")
        .or_else(|| item.get("name"))
        .and_then(Value::as_str)
        .unwrap_or(id);
    if item.get("selected").and_then(Value::as_bool) == Some(true) && current.is_empty() {
        *current = id.to_string();
    }
    models.push(ListedModel {
        id: id.to_string(),
        name: name.to_string(),
    });
}

fn is_model_id(line: &str) -> bool {
    !line.is_empty()
        && line.contains('/')
        && !line.starts_with('{')
        && !line.starts_with('[')
        && !line.starts_with('"')
        && line
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '/' | '-' | '_' | '.' | ':'))
}

fn dedup(models: &mut Vec<ListedModel>) {
    let mut seen = Vec::new();
    models.retain(|model| {
        if seen.iter().any(|id: &String| id == &model.id) {
            return false;
        }
        seen.push(model.id.clone());
        true
    });
}

#[cfg(test)]
mod tests {
    use super::{parse_opencode_models, session_models, ModelSwitch};
    use serde_json::json;

    #[test]
    fn opencode_config_option_uses_a_string_value() {
        let result = json!({
            "sessionId": "ses_1",
            "configOptions": [{
                "id": "model",
                "name": "Model",
                "category": "model",
                "type": "select",
                "currentValue": "opencode/deepseek-v4.1-flash-free",
                "options": [
                    {"value": "opencode/deepseek-v4.1-flash-free", "name": "DeepSeek"},
                    {"value": "opencode/big-pickle", "name": "Big Pickle"}
                ]
            }]
        });
        let parsed = session_models(&result);
        assert_eq!(
            parsed.switch,
            ModelSwitch::Config {
                config_id: "model".into(),
                string_value: true
            }
        );
        assert_eq!(parsed.current, "opencode/deepseek-v4.1-flash-free");
        assert_eq!(parsed.models.len(), 2);
        assert_eq!(parsed.models[1].id, "opencode/big-pickle");
    }

    #[test]
    fn grok_config_option_uses_the_spec_value() {
        let result = json!({
            "sessionId": "s",
            "configOptions": [{
                "configId": "model",
                "name": "Model",
                "category": "model",
                "type": "select",
                "currentValue": "grok-4",
                "options": [
                    {"value": "grok-4", "name": "Grok 4"},
                    {"value": "grok-3", "name": "Grok 3"}
                ]
            }]
        });
        let parsed = session_models(&result);
        assert_eq!(
            parsed.switch,
            ModelSwitch::Config {
                config_id: "model".into(),
                string_value: false
            }
        );
        assert_eq!(parsed.models[0].name, "Grok 4");
    }

    #[test]
    fn cursor_available_models_and_legacy_meta_are_read() {
        let cursor = json!({
            "models": {
                "currentModelId": "default[]",
                "availableModels": [
                    {"modelId": "default[]", "name": "Auto"},
                    {"modelId": "grok-4[fast=false]", "name": "grok-4"}
                ]
            },
            "configOptions": [{
                "configId": "model",
                "category": "model",
                "currentValue": "default[]",
                "options": [
                    {"value": "default[]", "name": "Auto"}
                ]
            }]
        });
        let parsed = session_models(&cursor);
        assert!(matches!(
            parsed.switch,
            ModelSwitch::Config {
                string_value: false,
                ..
            }
        ));
        assert_eq!(parsed.models[0].id, "default[]");
        let legacy = json!({
            "_meta": {
                "x.ai/sessionConfig": {
                    "options": [
                        {"id": "grok-4", "category": "model", "label": "Grok 4", "selected": true},
                        {"id": "low", "category": "mode", "label": "Low", "selected": true}
                    ]
                }
            }
        });
        let parsed = session_models(&legacy);
        assert_eq!(parsed.switch, ModelSwitch::SetModel);
        assert_eq!(parsed.models.len(), 1);
        assert_eq!(parsed.current, "grok-4");
    }

    #[test]
    fn opencode_models_text_keeps_provider_ids() {
        let text = "\
opencode/deepseek-v4.1-flash-free
opencode/big-pickle
{ \"name\": \"skip\" }
not a model
";
        let models = parse_opencode_models(text);
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id, "opencode/deepseek-v4.1-flash-free");
    }

    #[tokio::test]
    async fn an_unloaded_opencode_list_is_probed_with_models() {
        let root = std::env::temp_dir().join(format!(
            "lumen-probe-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let binary = root.join("opencode");
        std::fs::write(
            &binary,
            "#!/bin/sh\nif [ \"$1\" = models ]; then echo opencode/deepseek-v4.1-flash-free; fi\n",
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        let listed = super::probe_native_models(&[binary.to_string_lossy().into_owned()])
            .await
            .unwrap();
        assert_eq!(
            listed,
            vec!["opencode/deepseek-v4.1-flash-free".to_string()]
        );
        let missed = super::probe_native_models(&["/tmp/not-opencode".into()])
            .await
            .unwrap_err();
        assert!(missed.contains("no model probe"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
