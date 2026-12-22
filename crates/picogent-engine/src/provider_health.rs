//! Redacted provider diagnostics for CLI and daemon consumers.

use neurust::config::Config;
use serde_json::{Value, json};
use std::net::IpAddr;
use url::Url;

/// Produces a bounded, secret-free health report for configured providers.
///
/// The report never includes API keys or header values. Loopback
/// OpenAI-compatible providers are probed through the existing model
/// discovery path; remote providers are diagnosed from configuration only.
pub async fn report(config: &Config) -> Value {
    let local = crate::local_models::discover(config, None).await.unwrap_or_else(|error| {
        json!({
            "providers": [],
            "error": error,
        })
    });
    let local_by_id = local
        .get("providers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| Some((entry.get("id")?.as_str()?, entry)))
        .collect::<std::collections::HashMap<_, _>>();

    let providers = config
        .provider
        .iter()
        .map(|(id, provider)| {
            let base_url = provider.base_url.as_deref();
            let endpoint = base_url.map(validate_endpoint);
            let credential_present =
                provider.api_key.as_ref().is_some_and(|value| !value.is_empty())
                    || provider.headers.keys().any(|name| {
                        matches!(
                            name.to_ascii_lowercase().as_str(),
                            "authorization" | "api-key" | "x-api-key"
                        )
                    });
            let mut entry = json!({
                "id": id,
                "api": provider.api,
                "enabled": !provider.disabled,
                "base_url": base_url.map(safe_endpoint_origin),
                "credential_present": credential_present,
                "endpoint": endpoint,
            });
            if let Some(local_entry) = local_by_id.get(id.as_str()) {
                if let Some(models) = local_entry.get("models") {
                    entry["models"] = models.clone();
                    entry["status"] = Value::String("ok".into());
                } else if let Some(error) = local_entry.get("error") {
                    entry["status"] = Value::String("error".into());
                    entry["error"] = error.clone();
                }
            } else {
                entry["status"] = Value::String(
                    if provider.disabled {
                        "disabled"
                    } else if endpoint.as_deref() == Some("invalid") {
                        "error"
                    } else if !credential_present {
                        "warning"
                    } else {
                        "configured"
                    }
                    .into(),
                );
            }
            entry
        })
        .collect::<Vec<_>>();
    json!({"providers": providers})
}

fn validate_endpoint(value: &str) -> &'static str {
    let Ok(url) = Url::parse(value) else { return "invalid" };
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return "invalid";
    }
    if url.host_str().is_some_and(|host| {
        host == "localhost" || host.parse::<IpAddr>().is_ok_and(|address| address.is_loopback())
    }) {
        "loopback"
    } else {
        "remote"
    }
}

fn safe_endpoint_origin(value: &str) -> String {
    let Ok(url) = Url::parse(value) else { return "[invalid endpoint]".into() };
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return "[invalid endpoint]".into();
    }
    url.origin().ascii_serialization()
}

#[cfg(test)]
mod tests {
    use super::*;
    use neurust::config::ProviderConfig;
    use std::collections::HashMap;

    #[tokio::test]
    async fn report_redacts_credentials_and_classifies_endpoints() {
        let mut config = Config::default();
        config.provider.insert(
            "local".into(),
            ProviderConfig {
                api: Some("openai-compatible".into()),
                base_url: Some("http://127.0.0.1:1234/v1".into()),
                api_key: Some("secret-value".into()),
                headers: HashMap::new(),
                ..Default::default()
            },
        );
        config.provider.insert(
            "remote".into(),
            ProviderConfig {
                api: Some("openai".into()),
                base_url: Some("https://api.example.test/v1".into()),
                ..Default::default()
            },
        );
        let value = report(&config).await;
        let providers = value["providers"].as_array().unwrap();
        let local = providers.iter().find(|entry| entry["id"] == "local").unwrap();
        let remote = providers.iter().find(|entry| entry["id"] == "remote").unwrap();
        assert_eq!(local["endpoint"], "loopback");
        assert_eq!(local["credential_present"], true);
        assert!(!value.to_string().contains("secret-value"));
        assert_eq!(remote["endpoint"], "remote");
        assert_eq!(remote["status"], "warning");
    }

    #[tokio::test]
    async fn report_redacts_credentials_embedded_in_provider_urls() {
        let mut config = Config::default();
        config.provider.insert(
            "unsafe-url".into(),
            ProviderConfig {
                base_url: Some("https://alice:password@example.test/v1?token=query-secret".into()),
                ..Default::default()
            },
        );
        let value = report(&config).await;
        assert_eq!(value["providers"][0]["base_url"], "https://example.test");
        let serialized = value.to_string();
        assert!(!serialized.contains("alice"));
        assert!(!serialized.contains("password"));
        assert!(!serialized.contains("query-secret"));
    }

    #[test]
    fn endpoint_validation_rejects_embedded_credentials_and_queries() {
        assert_eq!(validate_endpoint("http://user:pass@localhost/v1"), "invalid");
        assert_eq!(validate_endpoint("http://localhost/v1?token=secret"), "invalid");
        assert_eq!(validate_endpoint("http://localhost:1234/v1"), "loopback");
    }
}
