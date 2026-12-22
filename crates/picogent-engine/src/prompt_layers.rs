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
                || !tool.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"_-.:".contains(&byte))
            {
                return Err(
                    "prompt tool IDs must contain only letters, digits, '_', '-', '.', or ':'"
                        .into(),
                );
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

/// Returns the config key for a prompt overlay edit.
pub fn key(tool: Option<&str>) -> Result<String, String> {
    match tool {
        None => Ok(format!("extensions.{HOST_KEY}.{PROMPTS_KEY}.{SYSTEM_KEY}")),
        Some(tool)
            if !tool.is_empty()
                && tool.len() <= 128
                && tool
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_-.:".contains(&byte)) =>
        {
            Ok(format!("extensions.{HOST_KEY}.{PROMPTS_KEY}.{TOOLS_KEY}.{tool}"))
        }
        Some(_) => {
            Err("tool prompt IDs must contain only letters, digits, '_', '-', '.', or ':'".into())
        }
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
