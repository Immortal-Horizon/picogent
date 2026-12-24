//! Picogent-owned prompt overlay configuration.
//!
//! Neurust owns the bounded, host-neutral [`neurust::prompt::PromptLayers`]
//! value. Picogent stores that value under its host namespace so user and
//! workspace TOML can customize prompt text without changing permissions,
//! tools, or the administrator security ceiling.

use neurust::prompt::PromptLayers;
use serde_json::Value;
use std::collections::BTreeMap;
use toml::Value as TomlValue;

const HOST_KEY: &str = "picogent";
const PROMPTS_KEY: &str = "prompts";
const SYSTEM_KEY: &str = "system_overlay";
const TOOLS_KEY: &str = "tool_overlays";

/// Reads Picogent's prompt overlays from the merged Neurust configuration.
///
/// The host namespace is intentionally a TOML value map: Neurust preserves it
/// without interpreting product-specific settings. Invalid values fail closed
/// during runtime construction or reload rather than silently changing the
/// model's instructions.
pub fn from_config(config: &neurust::config::Config) -> Result<PromptLayers, String> {
    let Some(host) = config.extensions.get(HOST_KEY) else {
        return Ok(PromptLayers::default());
    };
    let host = host.as_table().ok_or_else(|| "extensions.picogent must be a table".to_owned())?;
    let Some(prompts) = host.get(PROMPTS_KEY) else {
        return Ok(PromptLayers::default());
    };
    let table = prompts
        .as_table()
        .ok_or_else(|| "extensions.picogent.prompts must be a table".to_owned())?;
    let system_overlay = table.get(SYSTEM_KEY).map(toml_string).transpose()?.unwrap_or_default();
    let mut tool_overlays = BTreeMap::new();
    if let Some(value) = table.get(TOOLS_KEY) {
        let tools = value.as_table().ok_or_else(|| {
            "extensions.picogent.prompts.tool_overlays must be a table".to_owned()
        })?;
        for (tool, text) in tools {
            if tool.trim().is_empty()
                || tool.len() > 128
                || !tool.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
            {
                return Err("prompt tool IDs must contain only letters, digits, '_' or '-'".into());
            }
            tool_overlays.insert(tool.clone(), toml_string(text)?);
        }
    }
    let layers = PromptLayers { system_overlay, tool_overlays };
    layers.validate().map_err(|error| error.to_string())?;
    Ok(layers)
}

fn toml_string(value: &TomlValue) -> Result<String, String> {
    value.as_str().map(str::to_owned).ok_or_else(|| "prompt overlays must be strings".to_owned())
}

/// Serializes the effective overlays for a bounded, non-secret RPC/UI view.
pub fn view(layers: &PromptLayers) -> Value {
    serde_json::json!({
        "system_overlay": layers.system_overlay,
        "tool_overlays": layers.tool_overlays,
    })
}

/// Returns the effective overlays together with the values contributed by
/// each config layer. The administrator and host records are intentionally
/// marked immutable: the TUI can inspect them, but its edit path only accepts
/// the global and project areas.
pub fn layered_view(walk: &crate::config_model::ConfigWalk, effective: &PromptLayers) -> Value {
    let mut records = vec![layer_record(
        "administrator",
        "system",
        false,
        walk.layers
            .iter()
            .filter(|layer| layer.area == crate::config_model::ConfigArea::System)
            .map(|layer| &layer.values),
    )];
    records.push(serde_json::json!({
        "name": "host",
        "area": "host",
        "editable": false,
        "system_overlay": crate::prompt_policy::PICOGENT_PROMPT_INSTRUCTIONS,
        "tool_overlays": {},
    }));
    records.push(layer_record(
        "user",
        "global",
        true,
        walk.layers
            .iter()
            .filter(|layer| layer.area == crate::config_model::ConfigArea::Global)
            .map(|layer| &layer.values),
    ));
    records.push(layer_record(
        "workspace",
        "project",
        true,
        walk.layers
            .iter()
            .filter(|layer| layer.area == crate::config_model::ConfigArea::Project)
            .map(|layer| &layer.values),
    ));

    let mut keys = BTreeMap::<String, ()>::new();
    keys.insert("system_overlay".into(), ());
    for tool in effective.tool_overlays.keys() {
        keys.insert(format!("tool_overlays.{tool}"), ());
    }
    for record in &records {
        if let Some(tools) = record.get("tool_overlays").and_then(Value::as_object) {
            for tool in tools.keys() {
                keys.insert(format!("tool_overlays.{tool}"), ());
            }
        }
        if record.get("system_overlay").and_then(Value::as_str).is_some() {
            keys.insert("system_overlay".into(), ());
        }
    }

    let diff = keys
        .keys()
        .map(|key| {
            let mut row = serde_json::Map::new();
            row.insert("key".into(), Value::String(key.clone()));
            for record in &records {
                let name = record.get("name").and_then(Value::as_str).unwrap_or("layer");
                row.insert(name.into(), layer_value(record, key));
            }
            row.insert("effective".into(), effective_value(effective, key));
            Value::Object(row)
        })
        .collect::<Vec<_>>();

    serde_json::json!({
        "effective": view(effective),
        "layers": records,
        "diff": diff,
    })
}

fn layer_record<'a>(
    name: &str,
    area: &str,
    editable: bool,
    values: impl Iterator<Item = &'a TomlValue>,
) -> Value {
    let mut prompt = serde_json::Map::new();
    for value in values {
        let Some(table) = value
            .get("extensions")
            .and_then(|v| v.get(HOST_KEY))
            .and_then(|v| v.get(PROMPTS_KEY))
            .and_then(TomlValue::as_table)
        else {
            continue;
        };
        if let Some(system) = table.get(SYSTEM_KEY).and_then(TomlValue::as_str) {
            prompt.insert(SYSTEM_KEY.into(), Value::String(system.into()));
        }
        if let Some(tools) = table.get(TOOLS_KEY).and_then(TomlValue::as_table) {
            let destination =
                prompt.entry(TOOLS_KEY).or_insert_with(|| Value::Object(serde_json::Map::new()));
            if let Some(destination) = destination.as_object_mut() {
                for (tool, text) in tools {
                    if let Some(text) = text.as_str() {
                        destination.insert(tool.clone(), Value::String(text.into()));
                    }
                }
            }
        }
    }
    serde_json::json!({
        "name": name,
        "area": area,
        "editable": editable,
        "system_overlay": prompt.remove(SYSTEM_KEY).unwrap_or(Value::Null),
        "tool_overlays": prompt.remove(TOOLS_KEY).unwrap_or_else(|| Value::Object(serde_json::Map::new())),
    })
}

fn layer_value(record: &Value, key: &str) -> Value {
    if key == SYSTEM_KEY {
        return record.get(SYSTEM_KEY).cloned().unwrap_or(Value::Null);
    }
    let Some(tool) = key.strip_prefix("tool_overlays.") else {
        return Value::Null;
    };
    record.get(TOOLS_KEY).and_then(|tools| tools.get(tool)).cloned().unwrap_or(Value::Null)
}

fn effective_value(layers: &PromptLayers, key: &str) -> Value {
    if key == SYSTEM_KEY {
        return if layers.system_overlay.is_empty() {
            Value::Null
        } else {
            Value::String(layers.system_overlay.clone())
        };
    }
    key.strip_prefix("tool_overlays.")
        .and_then(|tool| layers.tool_overlays.get(tool))
        .map_or(Value::Null, |text| Value::String(text.clone()))
}

/// Returns the config key for a prompt overlay edit.
pub fn key(tool: Option<&str>) -> Result<String, String> {
    match tool {
        None => Ok(format!("extensions.{HOST_KEY}.{PROMPTS_KEY}.{SYSTEM_KEY}")),
        Some(tool)
            if !tool.is_empty()
                && tool.len() <= 128
                && tool
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte)) =>
        {
            Ok(format!("extensions.{HOST_KEY}.{PROMPTS_KEY}.{TOOLS_KEY}.{tool}"))
        }
        Some(_) => Err("tool prompt IDs must contain only letters, digits, '_' or '-'".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_and_views_host_prompt_overlays() {
        let mut config = neurust::config::Config::default();
        config.extensions.insert(
            HOST_KEY.into(),
            toml::toml! {
                prompts = {
                    system_overlay = "Keep answers concise",
                    tool_overlays = { read = "Prefer focused reads" }
                }
            }
            .into(),
        );
        let layers = from_config(&config).unwrap();
        assert_eq!(layers.system_overlay, "Keep answers concise");
        assert_eq!(layers.tool_overlays["read"], "Prefer focused reads");
        assert_eq!(view(&layers)["tool_overlays"]["read"], "Prefer focused reads");
    }

    #[test]
    fn rejects_invalid_prompt_values_and_tool_ids() {
        let mut config = neurust::config::Config::default();
        config.extensions.insert(
            HOST_KEY.into(),
            toml::toml! { prompts = { tool_overlays = { "bad id" = "x" } } }.into(),
        );
        assert!(from_config(&config).is_err());
        assert!(key(Some("bad id")).is_err());
    }
}
