use crate::credential_broker::{BrokerClient, BrokerField, BrokerOperation};
use std::path::Path;
use zij_config::{config_model::ConfigWalk, credential_store::Backend};

pub(crate) async fn resolve_provider_secrets_with_broker(
    mut config: neurust::config::Config,
    backend: Backend,
    config_walk: &ConfigWalk,
    workspace: &Path,
    broker: &BrokerClient,
) -> Result<neurust::config::Config, String> {
    if backend == Backend::Config {
        return Ok(config);
    }

    broker
        .call(BrokerOperation::Probe, "probe", Path::new("probe"), BrokerField::ApiKey, None)
        .await?;

    for (provider_id, provider) in &mut config.provider {
        let api_scope = config_walk
            .provider_secret_source(provider_id, "api_key")
            .or_else(|| config_walk.source_for(&format!("provider.{provider_id}")))
            .unwrap_or(workspace);
        let configured_api_key = provider.api_key.clone().filter(|secret| !secret.is_empty());
        let keyring_api_key = broker
            .call(BrokerOperation::Get, provider_id, api_scope, BrokerField::ApiKey, None)
            .await?;
        provider.api_key = keyring_api_key.or(configured_api_key);

        let mut secret_headers = provider
            .headers
            .keys()
            .filter(|name| is_secret_header(name))
            .cloned()
            .collect::<std::collections::BTreeSet<_>>();
        if let Some(names) =
            config_walk.tree["provider"][provider_id]["_zijSecretPresence"]["headers"].as_array()
        {
            secret_headers.extend(names.iter().filter_map(|name| name.as_str().map(str::to_owned)));
        }
        for name in secret_headers {
            let scope = config_walk
                .provider_secret_source(provider_id, &format!("header:{name}"))
                .unwrap_or(api_scope);
            let configured =
                provider.headers.get(&name).filter(|secret| !secret.is_empty()).cloned();
            let keyring_value = broker
                .call(
                    BrokerOperation::Get,
                    provider_id,
                    scope,
                    BrokerField::Header(name.clone()),
                    None,
                )
                .await?;
            if let Some(secret) = keyring_value.or(configured) {
                provider.headers.insert(name, secret);
            } else {
                provider.headers.remove(&name);
            }
        }
    }
    Ok(config)
}

fn is_secret_header(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    ["auth", "key", "token", "secret", "cookie", "credential"]
        .iter()
        .any(|marker| name.contains(marker))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credential_broker::{
        BrokerRequest, BrokerRequestKind, BrokerResponse, BrokerResult, CredentialRequest,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use zij_config::config_model::{ConfigArea, ConfigSnapshot, ConfigSnapshotLayer};

    #[tokio::test]
    async fn provider_secrets_resolve_through_the_authenticated_user_broker() {
        let root = tempfile::tempdir().unwrap();
        let config_dir = root.path().join("config");
        let workspace = root.path().join("workspace");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();
        let identity = neurust::identity::Identity::new(
            "zij",
            env!("CARGO_PKG_VERSION"),
            neurust::identity::Paths {
                home: root.path().to_path_buf(),
                config_dir: config_dir.clone(),
                data_dir: root.path().join("data"),
                state_dir: root.path().join("state"),
                cache_dir: root.path().join("cache"),
                database: root.path().join("data/zij.db"),
            },
        );
        let path = config_dir.join("zij.toml");
        let layer = serde_json::json!({
            "provider": {
                "sample": {
                    "api_key": "",
                    "headers": {},
                    "_zijSecretPresence": {
                        "api_key": true,
                        "headers": ["X-API-Key"]
                    }
                }
            }
        });
        let walk = ConfigWalk::from_snapshot(
            ConfigSnapshot {
                tree: layer.clone(),
                layers: vec![ConfigSnapshotLayer { area: ConfigArea::Global, path, values: layer }],
                assets: Vec::new(),
                credential_backend: Backend::Keyring,
            },
            &identity,
            &workspace,
        )
        .unwrap();
        let config: neurust::config::Config =
            toml::from_str("[provider.sample]\napi_key = ''\n[provider.sample.headers]").unwrap();

        let (broker, commands, stopped) = BrokerClient::channel();
        let (daemon_stream, mut helper_stream) = tokio::io::duplex(32 * 1024);
        let serving =
            tokio::spawn(crate::credential_broker::serve(daemon_stream, commands, stopped));
        let helper = tokio::spawn(async move {
            loop {
                let mut length = [0_u8; 4];
                if helper_stream.read_exact(&mut length).await.is_err() {
                    break;
                }
                let mut bytes = vec![0; u32::from_be_bytes(length) as usize];
                if helper_stream.read_exact(&mut bytes).await.is_err() {
                    break;
                }
                let request: BrokerRequest = serde_json::from_slice(&bytes).unwrap();
                let BrokerRequestKind::Credential(CredentialRequest { operation, field, .. }) =
                    request.kind
                else {
                    panic!("expected credential request");
                };
                let value = match operation {
                    BrokerOperation::Probe => None,
                    BrokerOperation::Get => match field {
                        BrokerField::ApiKey => Some("broker-api-key".to_owned()),
                        BrokerField::Header(_) => Some("broker-header".to_owned()),
                    },
                    BrokerOperation::Set | BrokerOperation::Delete => None,
                };
                let response =
                    BrokerResponse { id: request.id, result: Ok(BrokerResult::Credential(value)) };
                let bytes = serde_json::to_vec(&response).unwrap();
                helper_stream.write_all(&(bytes.len() as u32).to_be_bytes()).await.unwrap();
                helper_stream.write_all(&bytes).await.unwrap();
            }
        });

        let resolved = resolve_provider_secrets_with_broker(
            config,
            Backend::Keyring,
            &walk,
            &workspace,
            &broker,
        )
        .await
        .unwrap();
        assert_eq!(resolved.provider["sample"].api_key.as_deref(), Some("broker-api-key"));
        assert_eq!(
            resolved.provider["sample"].headers.get("X-API-Key").map(String::as_str),
            Some("broker-header")
        );

        broker.close();
        helper.abort();
        let _ = serving.await;
    }
}
