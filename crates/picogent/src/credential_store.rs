//! Per-user credential backend selection and OS-keyring account names.
//!
//! Provider secrets stay in the existing config files by default. Selecting
//! the OS keyring is explicit, and every entry is scoped to a provider, config
//! source, and secret field so one workspace cannot borrow another's value.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{Read, Write};
use std::path::Path;
#[cfg(test)]
use std::path::PathBuf;

const SERVICE: &str = "picogent.provider-credentials.v1";
const SETTINGS_FILE: &str = "credential-store.toml";
const MAX_SETTINGS_BYTES: u64 = 16 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Backend {
    /// Keep provider secrets in the configured provider files.
    #[default]
    Config,
    /// Resolve provider secrets through the current OS user's keyring.
    Keyring,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    version: u8,
    backend: Backend,
}

impl Default for Settings {
    fn default() -> Self {
        Self { version: 1, backend: Backend::Config }
    }
}

/// Reads the backend selection from the user's config root. A missing file
/// means the daemon remains freestanding and uses its existing config-file
/// provider storage.
pub fn backend(config_dir: &Path) -> Result<Backend, String> {
    let path = config_dir.join(SETTINGS_FILE);
    let file = match fs::File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return match fs::symlink_metadata(&path) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Backend::Config),
                _ => Err(format!("cannot resolve credential store settings {}", path.display())),
            };
        }
        Err(error) => return Err(format!("cannot read {}: {error}", path.display())),
    };
    let mut bytes = Vec::new();
    file.take(MAX_SETTINGS_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    if bytes.len() as u64 > MAX_SETTINGS_BYTES {
        return Err("credential store settings exceed the 16 KiB limit".into());
    }
    let contents =
        std::str::from_utf8(&bytes).map_err(|_| "credential store settings must be UTF-8")?;
    let settings: Settings = neurust::config::parse_document(contents)?
        .try_into()
        .map_err(|_| "credential store settings require version and backend (config or keyring)")?;
    if settings.version != 1 {
        return Err(format!("unsupported credential store settings version {}", settings.version));
    }
    Ok(settings.backend)
}

/// Persists the user's explicit backend choice. This file contains no secret
/// values; credentials themselves stay in provider config or the OS keyring.
pub fn set_backend(config_dir: &Path, backend: Backend) -> Result<(), String> {
    fs::create_dir_all(config_dir)
        .map_err(|error| format!("cannot create {}: {error}", config_dir.display()))?;
    let path = config_dir.join(SETTINGS_FILE);
    let contents = toml::to_string_pretty(&Settings { version: 1, backend })
        .map_err(|error| error.to_string())?;
    let mut temporary = tempfile::NamedTempFile::new_in(config_dir)
        .map_err(|error| format!("cannot stage credential store settings: {error}"))?;
    temporary
        .write_all(contents.as_bytes())
        .and_then(|()| temporary.as_file().sync_all())
        .map_err(|error| format!("cannot write credential store settings: {error}"))?;
    temporary.persist(&path).map_err(|error| {
        format!("cannot activate credential store settings {}: {error}", path.display())
    })?;
    Ok(())
}

/// Provider secret fields supported by the keyring backend.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SecretField {
    ApiKey,
    Header(String),
}

/// Resolves provider secrets according to the selected backend. In keyring
/// mode migrated entries win and remaining config secrets keep working while
/// the keyring is healthy. An unavailable keyring is an error, never a reason
/// to fall back to config.
pub fn resolve_provider_secrets(
    mut config: neurust::config::Config,
    backend: Backend,
    config_walk: &crate::config_model::ConfigWalk,
    workspace: &Path,
) -> Result<neurust::config::Config, String> {
    if backend == Backend::Config {
        return Ok(config);
    }
    Keyring::probe()?;
    for (provider_id, provider) in &mut config.provider {
        let api_scope = config_walk
            .provider_secret_source(provider_id, "api_key")
            .or_else(|| config_walk.source_for(&format!("provider.{provider_id}")))
            .unwrap_or(workspace);
        let configured_api_key = provider.api_key.clone();
        provider.api_key = choose_keyring_secret(
            configured_api_key,
            Keyring::get(provider_id, api_scope, &SecretField::ApiKey)?,
        );

        let secret_headers = provider
            .headers
            .keys()
            .filter(|name| is_secret_header(name))
            .cloned()
            .collect::<Vec<_>>();
        for name in secret_headers {
            let scope = config_walk
                .provider_secret_source(provider_id, &format!("header:{name}"))
                .unwrap_or(api_scope);
            let configured = provider.headers.get(&name).cloned();
            if let Some(value) = choose_keyring_secret(
                configured,
                Keyring::get(provider_id, scope, &SecretField::Header(name.clone()))?,
            ) {
                provider.headers.insert(name, value);
            }
        }
    }
    Ok(config)
}

/// Resolves keyring entries through the authenticated user's login-session
/// broker. This is used by the multi-user system daemon, which must never
/// access the service account's keyring as a substitute for the caller's.
pub(crate) async fn resolve_provider_secrets_with_broker(
    mut config: neurust::config::Config,
    backend: Backend,
    config_walk: &crate::config_model::ConfigWalk,
    workspace: &Path,
    broker: &crate::credential_broker::BrokerClient,
) -> Result<neurust::config::Config, String> {
    if backend == Backend::Config {
        return Ok(config);
    }

    use crate::credential_broker::{BrokerField, BrokerOperation};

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
            config_walk.tree["provider"][provider_id]["_picogentSecretPresence"]["headers"]
                .as_array()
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

fn choose_keyring_secret(configured: Option<String>, keyring: Option<String>) -> Option<String> {
    keyring.or(configured)
}

fn is_secret_header(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    ["auth", "key", "token", "secret", "cookie", "credential"]
        .iter()
        .any(|marker| name.contains(marker))
}

/// Uses the selected OS keyring backend. The account name contains only
/// digests, so workspace paths, provider names, and header names are not
/// exposed in keychain browsers or diagnostic output.
pub struct Keyring;

impl Keyring {
    /// Confirms the platform keyring can be reached without creating a
    /// credential. No-entry is a healthy result; locked or unavailable stores
    /// are errors and must not fall back to config files.
    pub fn probe() -> Result<(), String> {
        let entry = keyring::Entry::new(
            SERVICE,
            &account("probe", Path::new("probe"), &SecretField::ApiKey),
        )
        .map_err(|_| "cannot initialize the OS keyring".to_string())?;
        match entry.get_password() {
            Ok(_) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(_) => Err("OS keyring is unavailable or locked".into()),
        }
    }

    pub fn get(
        provider: &str,
        scope: &Path,
        field: &SecretField,
    ) -> Result<Option<String>, String> {
        let entry = entry(provider, scope, field)?;
        match entry.get_password() {
            Ok(secret) => Ok(Some(secret)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(_) => Err("OS keyring read failed or the keyring is locked".into()),
        }
    }

    pub fn set(
        provider: &str,
        scope: &Path,
        field: &SecretField,
        secret: &str,
    ) -> Result<(), String> {
        let entry = entry(provider, scope, field)?;
        entry
            .set_password(secret)
            .map_err(|_| "OS keyring write failed or the keyring is locked".to_string())?;
        match entry.get_password() {
            Ok(stored) if stored == secret => Ok(()),
            Ok(_) => Err("OS keyring verification did not match the written credential".into()),
            Err(_) => Err("OS keyring write could not be verified".into()),
        }
    }

    pub fn delete(provider: &str, scope: &Path, field: &SecretField) -> Result<(), String> {
        let entry = entry(provider, scope, field)?;
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(_) => Err("OS keyring delete failed or the keyring is locked".into()),
        }
    }
}

fn entry(provider: &str, scope: &Path, field: &SecretField) -> Result<keyring::Entry, String> {
    keyring::Entry::new(SERVICE, &account(provider, scope, field))
        .map_err(|_| "cannot initialize the OS keyring".into())
}

fn account(provider: &str, scope: &Path, field: &SecretField) -> String {
    let provider = digest(provider.as_bytes());
    let scope = digest(scope.to_string_lossy().as_bytes());
    let field = match field {
        SecretField::ApiKey => "api_key".to_string(),
        SecretField::Header(name) => {
            format!("header:{}", digest(name.to_ascii_lowercase().as_bytes()))
        }
    };
    format!("v1:{provider}:{scope}:{field}")
}

fn digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn invalid_settings_fail_without_echoing_the_input() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(SETTINGS_FILE);
        for input in ["backend = 'private-value' !", "version = 1\nbackend = 'private-value'"] {
            fs::write(&path, input).unwrap();
            assert!(!backend(dir.path()).unwrap_err().contains("private-value"));
        }
        fs::write(&path, vec![b' '; MAX_SETTINGS_BYTES as usize + 1]).unwrap();
        assert!(backend(dir.path()).unwrap_err().contains("16 KiB"));
    }

    #[test]
    fn credential_settings_reject_camel_case_keys_and_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(SETTINGS_FILE);
        for input in ["version = 1\nkeyStore = 'keyring'", "version = 1\nbackend = 'keyRing'"] {
            fs::write(&path, input).unwrap();
            assert!(backend(dir.path()).is_err(), "accepted non-snake-case setting: {input}");
        }
    }

    #[test]
    fn missing_settings_keep_config_file_storage() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(backend(dir.path()).unwrap(), Backend::Config);
    }

    #[test]
    fn backend_setting_round_trips_without_secret_values() {
        let dir = tempfile::tempdir().unwrap();
        set_backend(dir.path(), Backend::Keyring).unwrap();
        assert_eq!(backend(dir.path()).unwrap(), Backend::Keyring);
        set_backend(dir.path(), Backend::Config).unwrap();
        assert_eq!(backend(dir.path()).unwrap(), Backend::Config);
        let contents = fs::read_to_string(dir.path().join(SETTINGS_FILE)).unwrap();
        assert!(!contents.contains("secret"));
    }

    #[test]
    fn account_names_are_scoped_by_provider_config_and_field() {
        let first = PathBuf::from("/work/one/config.toml");
        let second = PathBuf::from("/work/two/config.toml");
        let api = account("provider-a", &first, &SecretField::ApiKey);
        assert_ne!(api, account("provider-b", &first, &SecretField::ApiKey));
        assert_ne!(api, account("provider-a", &second, &SecretField::ApiKey));
        assert_ne!(
            api,
            account("provider-a", &first, &SecretField::Header("Authorization".into()))
        );
        assert!(!api.contains("provider-a"));
        assert!(!api.contains("work"));
    }

    #[test]
    fn header_names_are_case_insensitive_for_keyring_identity() {
        let scope = PathBuf::from("/work/config.toml");
        assert_eq!(
            account("provider-a", &scope, &SecretField::Header("X-Api-Key".into())),
            account("provider-a", &scope, &SecretField::Header("x-api-key".into())),
        );
    }

    #[test]
    fn migrated_secret_wins_and_unmigrated_secret_remains_available() {
        assert_eq!(
            choose_keyring_secret(Some("config-value".into()), Some("keyring-value".into())),
            Some("keyring-value".into())
        );
        assert_eq!(
            choose_keyring_secret(Some("config-value".into()), None),
            Some("config-value".into())
        );
    }

    #[tokio::test]
    async fn system_runtime_resolves_provider_secrets_only_through_user_broker() {
        let root = tempfile::tempdir().unwrap();
        let config_dir = root.path().join("config");
        let workspace = root.path().join("workspace");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();
        let identity = neurust::identity::Identity::new(
            "picogent",
            env!("CARGO_PKG_VERSION"),
            neurust::identity::Paths {
                home: root.path().to_path_buf(),
                config_dir: config_dir.clone(),
                data_dir: root.path().join("data"),
                state_dir: root.path().join("state"),
                cache_dir: root.path().join("cache"),
                database: root.path().join("data/picogent.db"),
            },
        );
        let path = config_dir.join("picogent.toml");
        let layer = serde_json::json!({
            "provider": {
                "sample": {
                    "api_key": "",
                    "headers": {},
                    "_picogentSecretPresence": {
                        "api_key": true,
                        "headers": ["X-API-Key"]
                    }
                }
            }
        });
        let walk = crate::config_model::ConfigWalk::from_snapshot(
            crate::config_model::ConfigSnapshot {
                tree: layer.clone(),
                layers: vec![crate::config_model::ConfigSnapshotLayer {
                    area: crate::config_model::ConfigArea::Global,
                    path,
                    values: layer,
                }],
                assets: Vec::new(),
                credential_backend: Backend::Keyring,
            },
            &identity,
            &workspace,
        )
        .unwrap();
        let mut config: neurust::config::Config =
            toml::from_str("[provider.sample]\napi_key = ''\n[provider.sample.headers]").unwrap();

        let (broker, commands, stopped) = crate::credential_broker::BrokerClient::channel();
        let (daemon_stream, mut helper_stream) = tokio::io::duplex(32 * 1024);
        let serving =
            tokio::spawn(crate::credential_broker::serve(daemon_stream, commands, stopped));
        let helper = tokio::spawn(async move {
            loop {
                let mut length = [0_u8; 4];
                if helper_stream.read_exact(&mut length).await.is_err() {
                    break;
                }
                let length = u32::from_be_bytes(length) as usize;
                let mut bytes = vec![0; length];
                if helper_stream.read_exact(&mut bytes).await.is_err() {
                    break;
                }
                let request: crate::credential_broker::BrokerRequest =
                    serde_json::from_slice(&bytes).unwrap();
                let value = match request.operation {
                    crate::credential_broker::BrokerOperation::Probe => None,
                    crate::credential_broker::BrokerOperation::Get => match request.field {
                        crate::credential_broker::BrokerField::ApiKey => {
                            Some("keyring-api-key".to_string())
                        }
                        crate::credential_broker::BrokerField::Header(_) => {
                            Some("keyring-header".to_string())
                        }
                    },
                    _ => None,
                };
                let response =
                    crate::credential_broker::BrokerResponse { id: request.id, result: Ok(value) };
                let bytes = serde_json::to_vec(&response).unwrap();
                helper_stream.write_all(&(bytes.len() as u32).to_be_bytes()).await.unwrap();
                helper_stream.write_all(&bytes).await.unwrap();
            }
        });

        config = resolve_provider_secrets_with_broker(
            config,
            Backend::Keyring,
            &walk,
            &workspace,
            &broker,
        )
        .await
        .unwrap();

        assert_eq!(config.provider["sample"].api_key.as_deref(), Some("keyring-api-key"));
        assert_eq!(
            config.provider["sample"].headers.get("X-API-Key").map(String::as_str),
            Some("keyring-header")
        );
        broker.close();
        helper.abort();
        let _ = serving.await;
    }
}
