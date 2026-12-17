//! Bounded discovery for explicitly configured loopback OpenAI-compatible APIs.

use neurust::config::Config;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;
use url::Url;

const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const MAX_MODELS: usize = 256;
const MAX_MODEL_ID_BYTES: usize = 256;

/// Lists models from configured local OpenAI-compatible providers.
///
/// Only loopback HTTP endpoints are contacted. Credentials and custom headers
/// are never attached to this discovery request.
pub async fn discover(config: &Config, provider_filter: Option<&str>) -> Result<Value, String> {
    let candidates = config
        .provider
        .iter()
        .filter(|(id, provider)| {
            !provider.disabled
                && provider_filter.is_none_or(|filter| filter == id.as_str())
                && provider.api.as_deref().is_none_or(is_openai_compatible)
        })
        .filter_map(|(id, provider)| {
            let base_url = provider.base_url.as_deref()?;
            match models_endpoint(base_url) {
                Ok(endpoint) => Some(Ok((id.clone(), endpoint))),
                Err(error) if provider_filter == Some(id.as_str()) => Some(Err(error)),
                Err(_) => None,
            }
        })
        .collect::<Result<Vec<_>, _>>()?;

    if provider_filter.is_some() && candidates.is_empty() {
        return Err(format!(
            "provider `{}` is not configured as an enabled local OpenAI-compatible endpoint",
            provider_filter.unwrap_or_default()
        ));
    }

    let mut providers = Vec::with_capacity(candidates.len());
    for (id, endpoint) in candidates {
        match fetch_models(&endpoint).await {
            Ok(models) => providers.push(json!({"id": id, "models": models})),
            Err(error) => providers.push(json!({"id": id, "error": error})),
        }
    }
    Ok(json!({"providers": providers}))
}

fn is_openai_compatible(api: &str) -> bool {
    matches!(api, "openai" | "openai-compatible")
}

fn models_endpoint(base_url: &str) -> Result<Url, String> {
    let mut base = Url::parse(base_url).map_err(|_| "provider base_url is not a valid URL")?;
    if base.scheme() != "http"
        || base.username() != ""
        || base.password().is_some()
        || base.query().is_some()
        || base.fragment().is_some()
    {
        return Err("local model discovery requires a credential-free loopback HTTP URL".into());
    }

    let host = base.host_str().ok_or("provider base_url has no host")?;
    let loopback =
        host == "localhost" || host.parse::<IpAddr>().is_ok_and(|address| address.is_loopback());
    if !loopback {
        return Err("local model discovery only connects to loopback addresses".into());
    }

    let path = base.path().trim_end_matches('/');
    if !path.ends_with("/v1") {
        return Err("local model discovery expects an OpenAI-compatible /v1 base URL".into());
    }
    base.set_path(&format!("{path}/models"));
    Ok(base)
}

async fn fetch_models(endpoint: &Url) -> Result<Vec<String>, String> {
    let mut builder = reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(1))
        .timeout(Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none());
    if endpoint.host_str() == Some("localhost") {
        let port = endpoint.port_or_known_default().ok_or("model endpoint has no port")?;
        builder =
            builder.resolve("localhost", SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port));
    }
    let client = builder.build().map_err(|_| "could not create local model client")?;
    let mut response = client
        .get(endpoint.clone())
        .send()
        .await
        .map_err(|_| "could not connect to the configured local model endpoint")?;
    if !response.status().is_success() {
        return Err(format!("local model endpoint returned HTTP {}", response.status()));
    }
    if response.content_length().is_some_and(|length| length > MAX_RESPONSE_BYTES as u64) {
        return Err(format!("local model response exceeds {MAX_RESPONSE_BYTES} bytes"));
    }

    let mut body = Vec::new();
    while let Some(chunk) =
        response.chunk().await.map_err(|_| "could not read the local model response")?
    {
        if body.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
            return Err(format!("local model response exceeds {MAX_RESPONSE_BYTES} bytes"));
        }
        body.extend_from_slice(&chunk);
    }
    decode_model_ids(&body)
}

fn decode_model_ids(body: &[u8]) -> Result<Vec<String>, String> {
    let value: Value =
        serde_json::from_slice(body).map_err(|_| "local model endpoint returned invalid JSON")?;
    let entries = value
        .get("data")
        .and_then(Value::as_array)
        .ok_or("local model response must contain a data array")?;
    if entries.len() > MAX_MODELS {
        return Err(format!("local model response contains more than {MAX_MODELS} models"));
    }

    let mut seen = HashSet::with_capacity(entries.len());
    let mut models = Vec::with_capacity(entries.len());
    for entry in entries {
        let Some(id) = entry.get("id").and_then(Value::as_str) else { continue };
        if id.is_empty() || id.len() > MAX_MODEL_ID_BYTES || id.chars().any(char::is_control) {
            continue;
        }
        if seen.insert(id.to_owned()) {
            models.push(id.to_owned());
        }
    }
    Ok(models)
}

#[cfg(test)]
mod tests {
    use super::{decode_model_ids, fetch_models, models_endpoint};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn discovery_url_accepts_loopback_v1_only() {
        assert_eq!(
            models_endpoint("http://localhost:1234/v1/").unwrap().as_str(),
            "http://localhost:1234/v1/models"
        );
        assert!(models_endpoint("http://127.0.0.1:11434/v1").is_ok());
        assert!(models_endpoint("https://localhost/v1").is_err());
        assert!(models_endpoint("http://192.168.1.5:1234/v1").is_err());
        assert!(models_endpoint("http://user@localhost:1234/v1").is_err());
        assert!(models_endpoint("http://localhost:1234/v1?token=secret").is_err());
        assert!(models_endpoint("http://localhost:1234/api").is_err());
    }

    #[test]
    fn model_response_ids_are_deduplicated_and_bounded() {
        let models = decode_model_ids(
            br#"{"data":[{"id":"llama3"},{"id":"llama3"},{"id":"qwen"},{"name":"missing-id"},{"id":"bad\nname"}]}"#,
        )
        .unwrap();
        assert_eq!(models, ["llama3", "qwen"]);
        assert!(decode_model_ids(br#"{"models":[]}"#).is_err());
    }

    #[tokio::test]
    async fn discovery_sends_no_credentials_and_does_not_follow_redirects() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buffer = [0; 1024];
            loop {
                let count = stream.read(&mut buffer).await.unwrap();
                request.extend_from_slice(&buffer[..count]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let request = String::from_utf8_lossy(&request).to_ascii_lowercase();
            assert!(request.starts_with("get /v1/models http/1.1"));
            assert!(!request.contains("authorization:"));
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 31\r\nConnection: close\r\n\r\n{\"data\":[{\"id\":\"local-model\"}]}",
                )
                .await
                .unwrap();
        });

        let endpoint = models_endpoint(&format!("http://localhost:{}/v1", address.port())).unwrap();
        assert_eq!(fetch_models(&endpoint).await.unwrap(), ["local-model"]);
        server.await.unwrap();
    }
}
