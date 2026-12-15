//! Provider setup presets and the editable provider draft.

use serde_json::{Map, Value};

#[derive(Clone, Copy, Debug)]
pub struct Template {
    pub id: &'static str,
    pub name: &'static str,
    pub api: &'static str,
    pub base_url: &'static str,
    pub needs_key: bool,
}

pub const TEMPLATES: &[Template] = &[
    Template {
        id: "anthropic",
        name: "Anthropic",
        api: "anthropic",
        base_url: "https://api.anthropic.com/v1",
        needs_key: true,
    },
    Template {
        id: "openai",
        name: "OpenAI",
        api: "openai",
        base_url: "https://api.openai.com/v1",
        needs_key: true,
    },
    Template {
        id: "google",
        name: "Google Gemini",
        api: "google",
        base_url: "https://generativelanguage.googleapis.com/v1beta",
        needs_key: true,
    },
    Template {
        id: "openrouter",
        name: "OpenRouter",
        api: "openai-compatible",
        base_url: "https://openrouter.ai/api/v1",
        needs_key: true,
    },
    Template {
        id: "groq",
        name: "Groq",
        api: "openai-compatible",
        base_url: "https://api.groq.com/openai/v1",
        needs_key: true,
    },
    Template {
        id: "deepseek",
        name: "DeepSeek",
        api: "openai-compatible",
        base_url: "https://api.deepseek.com/v1",
        needs_key: true,
    },
    Template {
        id: "mistral",
        name: "Mistral",
        api: "openai-compatible",
        base_url: "https://api.mistral.ai/v1",
        needs_key: true,
    },
    Template {
        id: "togetherai",
        name: "Together AI",
        api: "openai-compatible",
        base_url: "https://api.together.xyz/v1",
        needs_key: true,
    },
    Template {
        id: "ollama",
        name: "Ollama (local)",
        api: "openai-compatible",
        base_url: "http://localhost:11434/v1",
        needs_key: false,
    },
    Template {
        id: "lmstudio",
        name: "LM Studio (local)",
        api: "openai-compatible",
        base_url: "http://localhost:1234/v1",
        needs_key: false,
    },
];

#[derive(Clone, Debug)]
pub enum Choice {
    Template(usize),
    Custom(&'static str),
    Existing(String),
    Delete(String),
}

pub fn choices(config: &Value, scoped_config: &Value) -> Vec<(Choice, String)> {
    let mut choices = TEMPLATES
        .iter()
        .enumerate()
        .map(|(index, template)| {
            let credential = if template.needs_key { "API key" } else { "no key needed" };
            (
                Choice::Template(index),
                format!("{}  ·  {}  ·  {credential}", template.name, template.base_url),
            )
        })
        .collect::<Vec<_>>();
    choices.push((Choice::Custom("openai-compatible"), "Custom OpenAI-compatible API…".into()));
    choices.push((Choice::Custom("anthropic"), "Custom Anthropic-compatible API…".into()));
    if let Some(providers) = config.get("provider").and_then(Value::as_object) {
        choices.extend(providers.keys().map(|id| {
            let name = providers
                .get(id)
                .and_then(|value| value.get("name"))
                .and_then(Value::as_str)
                .unwrap_or(id);
            (Choice::Existing(id.clone()), format!("Edit {name} ({id})"))
        }));
    }
    if let Some(providers) = scoped_config.get("provider").and_then(Value::as_object) {
        choices.extend(providers.iter().map(|(id, provider)| {
            let name = provider.get("name").and_then(Value::as_str).unwrap_or(id);
            (Choice::Delete(id.clone()), format!("Delete configured profile {name} ({id})"))
        }));
    }
    choices
}

#[derive(Clone, Debug, Default)]
pub struct ProviderDraft {
    pub id: String,
    pub name: String,
    pub api: String,
    pub base_url: String,
    pub api_key: String,
    pub authorization: String,
    pub api_key_configured: bool,
    pub authorization_configured: bool,
    pub other_secret_headers_configured: bool,
    pub timeout_ms: String,
    pub headers: String,
    pub enabled: bool,
    pub default_model: String,
}

impl ProviderDraft {
    pub fn from_template(template: Template) -> Self {
        Self {
            id: template.id.into(),
            name: template.name.into(),
            api: template.api.into(),
            base_url: template.base_url.into(),
            headers: "{}".into(),
            enabled: true,
            default_model: String::new(),
            ..Self::default()
        }
    }

    pub fn custom(api: &'static str) -> Self {
        Self { api: api.into(), headers: "{}".into(), enabled: true, ..Self::default() }
    }

    pub fn from_config(id: &str, config: &Value) -> Self {
        let entry = config.get("provider").and_then(|value| value.get(id));
        let template = TEMPLATES.iter().find(|template| template.id == id).copied();
        let string = |key: &str| {
            entry
                .and_then(|value| value.get(key))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        let mut headers = entry
            .and_then(|value| value.get("headers"))
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let authorization = headers
            .keys()
            .find(|key| key.eq_ignore_ascii_case("authorization"))
            .cloned()
            .and_then(|key| headers.remove(&key))
            .and_then(|value| value.as_str().map(str::to_owned));
        let other_secret_headers_configured = headers.keys().any(|name| is_secret_header(name));
        headers.retain(|name, _| !is_secret_header(name));
        let api_key = entry.and_then(|value| value.get("api_key")).and_then(Value::as_str);
        let secret_presence = entry.and_then(|value| value.get("_picogentSecretPresence"));
        Self {
            id: id.into(),
            name: string("name"),
            api: {
                let configured = string("api");
                if configured.is_empty() {
                    template.map_or(configured, |template| template.api.into())
                } else {
                    configured
                }
            },
            base_url: entry
                .and_then(|value| value.get("base_url"))
                .and_then(Value::as_str)
                .or_else(|| template.map(|template| template.base_url))
                .unwrap_or_default()
                .to_string(),
            api_key: String::new(),
            authorization: String::new(),
            api_key_configured: secret_presence
                .and_then(|presence| presence.get("api_key"))
                .and_then(Value::as_bool)
                .unwrap_or_else(|| api_key.is_some_and(|value| !value.is_empty())),
            authorization_configured: secret_presence
                .and_then(|presence| presence.get("authorization"))
                .and_then(Value::as_bool)
                .unwrap_or_else(|| authorization.is_some_and(|value| !value.is_empty())),
            other_secret_headers_configured: secret_presence
                .and_then(|presence| presence.get("other_headers"))
                .and_then(Value::as_bool)
                .unwrap_or(other_secret_headers_configured),
            timeout_ms: entry
                .and_then(|value| value.get("timeout_ms"))
                .and_then(Value::as_u64)
                .map(|value| value.to_string())
                .unwrap_or_default(),
            headers: format_headers(&headers),
            enabled: !entry
                .and_then(|value| value.get("disabled"))
                .and_then(Value::as_bool)
                .unwrap_or(false),
            default_model: config
                .get("model")
                .and_then(Value::as_str)
                .and_then(|model| model.strip_prefix(&format!("{id}/")))
                .unwrap_or_default()
                .to_string(),
        }
    }

    pub fn field(&self, index: usize) -> &str {
        match index {
            0 => &self.id,
            1 => &self.name,
            2 => &self.api,
            3 => &self.base_url,
            4 => &self.api_key,
            5 => &self.authorization,
            6 => &self.timeout_ms,
            7 => &self.headers,
            8 => {
                if self.enabled {
                    "on"
                } else {
                    "off"
                }
            }
            _ => &self.default_model,
        }
    }

    pub fn field_mut(&mut self, index: usize) -> &mut String {
        match index {
            0 => &mut self.id,
            1 => &mut self.name,
            2 => &mut self.api,
            3 => &mut self.base_url,
            4 => &mut self.api_key,
            5 => &mut self.authorization,
            6 => &mut self.timeout_ms,
            7 => &mut self.headers,
            8 => &mut self.headers,
            _ => &mut self.default_model,
        }
    }

    pub fn to_value(&self) -> Result<Value, String> {
        let id = self.id.trim();
        if id.is_empty()
            || !id.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Err("provider id must use only letters, numbers, `-`, or `_`".into());
        }
        if self.base_url.trim().is_empty()
            || !(self.base_url.starts_with("http://") || self.base_url.starts_with("https://"))
        {
            return Err("enter a base URL beginning with http:// or https://".into());
        }
        let api = self.api.trim();
        if !["openai", "openai-compatible", "anthropic", "google", "responses"].contains(&api) {
            return Err(
                "API must be openai, openai-compatible, anthropic, google, or responses".into()
            );
        }
        let mut provider = Map::new();
        provider.insert("api".into(), Value::String(api.into()));
        provider.insert("base_url".into(), Value::String(self.base_url.trim().into()));
        provider.insert(
            "name".into(),
            if self.name.trim().is_empty() {
                Value::Null
            } else {
                Value::String(self.name.trim().into())
            },
        );
        let timeout = if !self.timeout_ms.trim().is_empty() {
            let timeout = self
                .timeout_ms
                .trim()
                .parse::<u64>()
                .map_err(|_| "timeout must be a number of milliseconds".to_string())?;
            Value::Number(timeout.into())
        } else {
            Value::Null
        };
        provider.insert("timeout_ms".into(), timeout);
        provider.insert("disabled".into(), Value::Bool(!self.enabled));
        let mut headers = Map::new();
        for (name, value) in parse_headers(&self.headers)? {
            let value = if is_secret_header(&name) { String::new() } else { value };
            headers.insert(name, Value::String(value));
        }
        if !self.authorization.trim().is_empty() {
            headers.insert("Authorization".into(), Value::String(String::new()));
        }
        provider.insert("headers".into(), Value::Object(headers));
        Ok(Value::Object(provider))
    }

    /// Returns entered credentials separately from the provider profile so
    /// they can be sent only to the daemon's credential RPC.
    pub fn secret_updates(&self) -> Result<Vec<(String, String)>, String> {
        let mut updates = Vec::new();
        if !self.api_key.is_empty() {
            updates.push(("api_key".into(), self.api_key.clone()));
        }
        if !self.authorization.trim().is_empty() {
            updates.push(("header:Authorization".into(), self.authorization.trim().into()));
        }
        for (name, value) in parse_headers(&self.headers)? {
            if is_secret_header(&name)
                && !value.is_empty()
                && !name.eq_ignore_ascii_case("authorization")
            {
                updates.push((format!("header:{name}"), value));
            }
        }
        Ok(updates)
    }
}

fn parse_headers(source: &str) -> Result<std::collections::BTreeMap<String, String>, String> {
    const MAX_HEADER_TABLE_BYTES: usize = 64 * 1024;
    if source.len() > MAX_HEADER_TABLE_BYTES {
        return Err("headers TOML inline table exceeds the 64 KiB limit".to_string());
    }
    let document = format!("headers = {source}");
    let document: toml::Value = toml::from_str(&document).map_err(|_| {
        "headers must be a TOML inline table of strings, for example { X-Team = \"alpha\" }"
            .to_string()
    })?;
    let table = document.get("headers").and_then(toml::Value::as_table).ok_or_else(|| {
        "headers must be a TOML inline table of strings, for example { X-Team = \"alpha\" }"
            .to_string()
    })?;
    let mut headers = std::collections::BTreeMap::new();
    for (name, value) in table {
        let value =
            value.as_str().ok_or_else(|| format!("header {name:?} must have a string value"))?;
        headers.insert(name.clone(), value.to_owned());
    }
    Ok(headers)
}

fn format_headers(headers: &Map<String, Value>) -> String {
    let mut table = toml::map::Map::new();
    for (name, value) in headers {
        if let Some(value) = value.as_str() {
            table.insert(name.clone(), toml::Value::String(value.to_owned()));
        }
    }
    toml::Value::Table(table).to_string()
}

fn is_secret_header(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    ["auth", "key", "token", "secret", "cookie", "credential"]
        .iter()
        .any(|marker| name.contains(marker))
}

#[derive(Clone, Debug, Default)]
pub struct SetupState {
    pub index: usize,
    pub form: bool,
    pub field: usize,
    pub input: Option<String>,
    pub draft: ProviderDraft,
    pub notice: String,
}

pub const FIELDS: &[&str] = &[
    "Provider id",
    "Display name",
    "API dialect",
    "Base URL",
    "API key",
    "Authorization header",
    "Timeout (ms)",
    "Headers (TOML inline table)",
    "Enabled",
    "Default model id (optional)",
    "Save provider",
];

pub const DIALECTS: &[&str] = &["openai-compatible", "openai", "anthropic", "google", "responses"];

#[cfg(test)]
mod tests {
    use super::{ProviderDraft, parse_headers};
    use serde_json::json;

    #[test]
    fn existing_credentials_are_not_copied_into_the_draft() {
        let config = json!({
            "model": "example/model",
            "provider": { "example": {
                "api": "openai-compatible",
                "base_url": "https://example.invalid/v1",
                "api_key": "provider-secret",
                "headers": {
                    "Authorization": "Bearer header-secret",
                    "X-API-Key": "custom-secret",
                    "X-Tenant": "tenant-a"
                }
            }}
        });

        let draft = ProviderDraft::from_config("example", &config);

        assert!(draft.api_key.is_empty());
        assert!(draft.authorization.is_empty());
        assert!(draft.api_key_configured);
        assert!(draft.authorization_configured);
        assert!(draft.other_secret_headers_configured);
        assert_eq!(parse_headers(&draft.headers).unwrap()["X-Tenant"], "tenant-a");

        let saved = draft.to_value().expect("provider draft should validate");
        assert!(saved.get("api_key").is_none());
        assert!(saved["headers"].get("Authorization").is_none());
        assert!(saved["headers"].get("X-API-Key").is_none());
    }

    #[test]
    fn entered_secrets_are_separated_from_provider_profile_values() {
        let mut draft = ProviderDraft::custom("openai-compatible");
        draft.id = "example".into();
        draft.base_url = "https://example.invalid/v1".into();
        draft.api_key = "api-secret".into();
        draft.authorization = "Bearer header-secret".into();
        draft.headers = r#"{ X-API-Key = "custom-secret", X-Tenant = "tenant-a" }"#.into();

        let profile = draft.to_value().unwrap();
        assert!(profile.get("api_key").is_none());
        assert_eq!(profile["headers"]["Authorization"], "");
        assert_eq!(profile["headers"]["X-API-Key"], "");
        assert_eq!(profile["headers"]["X-Tenant"], "tenant-a");
        assert_eq!(
            draft.secret_updates().unwrap(),
            vec![
                ("api_key".into(), "api-secret".into()),
                ("header:Authorization".into(), "Bearer header-secret".into()),
                ("header:X-API-Key".into(), "custom-secret".into()),
            ]
        );
    }

    #[test]
    fn configured_secret_headers_are_hidden() {
        for name in ["Authorization", "X-API-Key", "X-Auth-Token", "Cookie", "X-Credential"] {
            let config = json!({
                "provider": { "example": {
                    "api": "openai-compatible",
                    "base_url": "https://example.invalid/v1",
                    "headers": { name: "secret-value" }
                }}
            });
            let draft = ProviderDraft::from_config("example", &config);
            assert!(!draft.headers.contains("secret-value"), "{name}");
        }
    }

    #[test]
    fn headers_require_toml_and_string_values() {
        let mut draft = ProviderDraft::custom("openai-compatible");
        draft.id = "example".into();
        draft.base_url = "https://example.invalid/v1".into();
        draft.headers = r#"{"X-Tenant":"tenant-a"}"#.into();
        assert!(draft.to_value().unwrap_err().contains("TOML inline table"));

        draft.headers = "{ X-Tenant = 7 }".into();
        assert!(draft.to_value().unwrap_err().contains("string value"));
    }

    #[test]
    fn headers_inline_toml_is_bounded_before_parsing() {
        let oversized = " ".repeat(64 * 1024 + 1);
        assert!(parse_headers(&oversized).unwrap_err().contains("64 KiB limit"));
    }
}
