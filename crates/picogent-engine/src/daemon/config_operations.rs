//! Workspace configuration snapshots, edits, and credential operations.

use super::user_host::UserHost;
use super::workspace::canonical_workspace_path;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
#[derive(Serialize, Deserialize)]
pub(super) struct StoredWorkspaceConfig {
    pub(super) version: u8,
    pub(super) workspace: PathBuf,
    pub(super) snapshot: picogent_config::config_model::ConfigSnapshot,
}

pub(super) fn decode_config_snapshot(
    value: serde_json::Value,
) -> Result<picogent_config::config_model::ConfigSnapshot, String> {
    serde_json::from_value(value)
        .map_err(|error| format!("invalid client config snapshot: {error}"))
}

pub(super) fn verify_broker_principal(
    owner_uid: Option<u32>,
    peer_uid: Option<u32>,
) -> Result<(), String> {
    match (owner_uid, peer_uid) {
        (Some(owner), Some(peer)) if owner == peer => Ok(()),
        (Some(_), Some(_)) => {
            Err("credential broker peer does not match the per-user daemon state".into())
        }
        _ => Err("credential broker requires authenticated per-user system IPC".into()),
    }
}

pub(super) async fn activate_workspace_config(
    state: &UserHost,
    workspace: &str,
    mode: &str,
    snapshot: picogent_config::config_model::ConfigSnapshot,
) -> Result<serde_json::Value, String> {
    let runtime = state.runtime(workspace, mode).await?;
    let reload = if state.owner_uid.is_some() {
        let broker = state.credential_broker.lock().await.clone();
        runtime.reload_with_client_snapshot(snapshot, broker).await?
    } else {
        runtime.reload().await?
    };
    let snapshot = runtime_config_snapshot(&runtime)?;
    Ok(serde_json::json!({
        "snapshot": snapshot,
        "reconnected": reload.reconnected,
        "removed": reload.removed,
        "failed": reload.failed,
        "tools": reload.tools,
    }))
}

pub(super) async fn apply_workspace_config_set(
    state: &UserHost,
    workspace: &str,
    mode: &str,
    data: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let area: picogent_config::config_model::ConfigArea =
        serde_json::from_value(data.get("area").cloned().ok_or("config update requires an area")?)
            .map_err(|error| format!("invalid config area: {error}"))?;
    let key = data
        .get("key")
        .and_then(serde_json::Value::as_str)
        .filter(|key| !key.is_empty())
        .ok_or("config update requires a key")?;
    let value = data.get("value").cloned().ok_or("config update requires a value")?;
    if key.split('.').any(|part| part.is_empty() || part == "..") {
        return Err("config key contains an invalid path component".into());
    }

    let runtime = state.runtime(workspace, mode).await?;
    {
        let mut walk = runtime
            .config_walk
            .lock()
            .map_err(|_| "workspace config is unavailable".to_string())?;
        if let Some(provider_id) = key.strip_prefix("provider.") {
            if provider_id.is_empty() || provider_id.contains('.') {
                return Err("provider config update requires a provider id".into());
            }
            walk.set_provider(area, provider_id, value).map_err(|error| error.to_string())?;
        } else {
            walk.set(area, key, value).map_err(|error| error.to_string())?;
        }
    }

    let reload = runtime.reload().await?;
    let snapshot = runtime_config_snapshot(&runtime)?;
    Ok(serde_json::json!({
        "snapshot": snapshot,
        "reconnected": reload.reconnected,
        "removed": reload.removed,
        "failed": reload.failed,
        "tools": reload.tools,
    }))
}

pub(super) async fn apply_workspace_config_restore(
    state: &UserHost,
    workspace: &str,
    mode: &str,
    data: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let area: picogent_config::config_model::ConfigArea =
        serde_json::from_value(data.get("area").cloned().ok_or("config restore requires an area")?)
            .map_err(|error| format!("invalid config area: {error}"))?;
    let key = data
        .get("key")
        .and_then(serde_json::Value::as_str)
        .filter(|key| !key.is_empty())
        .ok_or("config restore requires a key")?;
    if key.split('.').any(|part| part.is_empty() || part == "..") {
        return Err("config key contains an invalid path component".into());
    }
    let remove = data.get("remove").and_then(serde_json::Value::as_bool).unwrap_or(false);
    let value = data.get("value").cloned();
    let runtime = state.runtime(workspace, mode).await?;
    {
        let mut walk = runtime
            .config_walk
            .lock()
            .map_err(|_| "workspace config is unavailable".to_string())?;
        let edit = if remove {
            walk.remove(area, key)
        } else {
            walk.set(area, key, value.ok_or("config restore requires a value")?)
        };
        match edit {
            Ok(()) => {}
            Err(picogent_config::config_model::ConfigEditError::MissingFile(edit)) => {
                walk.restore_and_set(&edit)?;
            }
            Err(picogent_config::config_model::ConfigEditError::Other(error)) => return Err(error),
        }
    }
    let reload = runtime.reload().await?;
    let snapshot = runtime_config_snapshot(&runtime)?;
    Ok(serde_json::json!({
        "snapshot": snapshot,
        "reconnected": reload.reconnected,
        "removed": reload.removed,
        "failed": reload.failed,
        "tools": reload.tools,
    }))
}

pub(super) async fn apply_workspace_config_set_many(
    state: &UserHost,
    workspace: &str,
    mode: &str,
    data: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let area: picogent_config::config_model::ConfigArea =
        serde_json::from_value(data.get("area").cloned().ok_or("config update requires an area")?)
            .map_err(|error| format!("invalid config area: {error}"))?;
    let raw_updates = data
        .get("updates")
        .and_then(serde_json::Value::as_array)
        .filter(|updates| !updates.is_empty())
        .ok_or("config update requires at least one update")?;
    let updates = raw_updates
        .iter()
        .map(|update| {
            let key = update
                .get("key")
                .and_then(serde_json::Value::as_str)
                .filter(|key| !key.is_empty())
                .ok_or("config update requires a key")?;
            if key.split('.').any(|part| part.is_empty() || part == "..") {
                return Err("config key contains an invalid path component".to_string());
            }
            let value = update.get("value").cloned().ok_or("config update requires a value")?;
            Ok((key.to_string(), value))
        })
        .collect::<Result<Vec<_>, String>>()?;
    let runtime = state.runtime(workspace, mode).await?;
    {
        let mut walk = runtime
            .config_walk
            .lock()
            .map_err(|_| "workspace config is unavailable".to_string())?;
        walk.set_many(area, &updates).map_err(|error| error.to_string())?;
    }
    let reload = runtime.reload().await?;
    let snapshot = runtime_config_snapshot(&runtime)?;
    Ok(serde_json::json!({
        "snapshot": snapshot,
        "reconnected": reload.reconnected,
        "removed": reload.removed,
        "failed": reload.failed,
        "tools": reload.tools,
    }))
}

pub(super) async fn apply_provider_secrets(
    state: &UserHost,
    workspace: &str,
    mode: &str,
    data: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let area: picogent_config::config_model::ConfigArea =
        serde_json::from_value(data.get("area").cloned().ok_or("secret update requires an area")?)
            .map_err(|error| format!("invalid config area: {error}"))?;
    let provider = data
        .get("provider")
        .and_then(serde_json::Value::as_str)
        .filter(|provider| {
            !provider.is_empty()
                && provider
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        })
        .ok_or("secret update requires a valid provider id")?;
    let updates = data
        .get("secrets")
        .and_then(serde_json::Value::as_array)
        .filter(|updates| !updates.is_empty())
        .ok_or("secret update requires at least one secret")?;
    let runtime = state.runtime(workspace, mode).await?;
    let (backend, scope) = {
        let walk = runtime
            .config_walk
            .lock()
            .map_err(|_| "workspace config is unavailable".to_string())?;
        (walk.credential_backend, walk.target_for(area))
    };
    let broker = if state.owner_uid.is_some()
        && backend == picogent_config::credential_store::Backend::Keyring
    {
        Some(
            state
                .credential_broker
                .lock()
                .await
                .clone()
                .ok_or_else(|| "per-user credential broker is unavailable".to_string())?,
        )
    } else {
        None
    };

    for update in updates {
        let field = update
            .get("field")
            .and_then(serde_json::Value::as_str)
            .ok_or("provider secret is missing its field")?;
        let value = update
            .get("value")
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or("provider secret value cannot be empty")?;
        let field = match field {
            "api_key" => picogent_config::credential_store::SecretField::ApiKey,
            header if header.strip_prefix("header:").is_some() => {
                let name = header[7..].to_string();
                picogent_config::config_model::validate_provider_secret_header(&name)?;
                picogent_config::credential_store::SecretField::Header(name)
            }
            _ => return Err("unsupported provider secret field".into()),
        };
        match backend {
            picogent_config::credential_store::Backend::Config => {
                if state.owner_uid.is_some() {
                    return Err(
                        "config-file credential writes must be performed by the client".into()
                    );
                }
                let field_name = match &field {
                    picogent_config::credential_store::SecretField::ApiKey => "api_key".to_string(),
                    picogent_config::credential_store::SecretField::Header(name) => {
                        format!("header:{name}")
                    }
                };
                runtime
                    .config_walk
                    .lock()
                    .map_err(|_| "workspace config is unavailable".to_string())?
                    .set_provider_secret(area, provider, &field_name, value)
                    .map_err(|error| error.to_string())?;
            }
            picogent_config::credential_store::Backend::Keyring => {
                if let Some(broker) = &broker {
                    let broker_field = match &field {
                        picogent_config::credential_store::SecretField::ApiKey => {
                            crate::credential_broker::BrokerField::ApiKey
                        }
                        picogent_config::credential_store::SecretField::Header(name) => {
                            crate::credential_broker::BrokerField::Header(name.clone())
                        }
                    };
                    broker
                        .call(
                            crate::credential_broker::BrokerOperation::Set,
                            provider,
                            &scope,
                            broker_field,
                            Some(value.to_string()),
                        )
                        .await?;
                } else {
                    picogent_config::credential_store::Keyring::set(
                        provider, &scope, &field, value,
                    )?;
                }
            }
        }
    }

    let reload = if state.owner_uid.is_some() {
        let snapshot =
            state.client_config_snapshot(std::path::Path::new(workspace)).await?.ok_or_else(
                || "client config snapshot is required for credential reload".to_string(),
            )?;
        runtime.reload_with_client_snapshot(snapshot, broker).await?
    } else {
        runtime.reload().await?
    };
    let snapshot = runtime_config_snapshot(&runtime)?;
    Ok(serde_json::json!({
        "snapshot": snapshot,
        "reconnected": reload.reconnected,
        "removed": reload.removed,
        "failed": reload.failed,
        "tools": reload.tools,
    }))
}

async fn set_credential_backend(
    state: &UserHost,
    backend: picogent_config::credential_store::Backend,
) -> Result<(), String> {
    if state.owner_uid.is_some() && backend == picogent_config::credential_store::Backend::Keyring {
        return Err(
            "system daemon keyring access requires the per-user credential broker, which is unavailable"
                .to_owned(),
        );
    }
    if backend == picogent_config::credential_store::Backend::Keyring {
        picogent_config::credential_store::Keyring::probe()?;
    }
    let identity = &state.identity;
    let previous = picogent_config::credential_store::backend(&identity.paths().config_dir)?;
    if previous == backend {
        return Ok(());
    }
    let runtimes = {
        state
            .workspace_hosts
            .all()
            .await
            .iter()
            .filter_map(|host| host.runtime.get().cloned())
            .collect::<Vec<_>>()
    };
    picogent_config::credential_store::set_backend(&identity.paths().config_dir, backend)?;
    for runtime in &runtimes {
        if let Err(error) = runtime.reload().await {
            let rollback = picogent_config::credential_store::set_backend(
                &identity.paths().config_dir,
                previous,
            );
            for runtime in &runtimes {
                let _ = runtime.reload().await;
            }
            return match rollback {
                Ok(()) => Err(format!("credential backend change was rolled back: {error}")),
                Err(rollback_error) => Err(format!(
                    "credential backend reload failed: {error}; rollback failed: {rollback_error}"
                )),
            };
        }
    }
    Ok(())
}

pub(super) async fn validate_credential_backend(
    state: &UserHost,
    backend: picogent_config::credential_store::Backend,
) -> Result<(), String> {
    if backend == picogent_config::credential_store::Backend::Config {
        return Ok(());
    }
    if state.owner_uid.is_some() {
        let broker = state
            .credential_broker
            .lock()
            .await
            .clone()
            .ok_or_else(|| "per-user credential broker is unavailable".to_string())?;
        broker
            .call(
                crate::credential_broker::BrokerOperation::Probe,
                "probe",
                std::path::Path::new("probe"),
                crate::credential_broker::BrokerField::ApiKey,
                None,
            )
            .await?;
        Ok(())
    } else {
        picogent_config::credential_store::Keyring::probe()
    }
}

pub(super) async fn store_migration_secret(
    state: &UserHost,
    workspace: &str,
    data: serde_json::Value,
) -> Result<(), String> {
    let workspace = canonical_workspace_path(workspace)?;
    let snapshot = state
        .client_config_snapshot(&workspace)
        .await?
        .ok_or_else(|| "client config snapshot is required for credential migration".to_string())?;
    let source = data
        .get("source")
        .and_then(serde_json::Value::as_str)
        .map(std::path::PathBuf::from)
        .ok_or_else(|| "credential migration requires a source config path".to_string())?;
    let provider = data
        .get("provider")
        .and_then(serde_json::Value::as_str)
        .filter(|provider| {
            !provider.is_empty()
                && provider
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        })
        .ok_or("credential migration requires a valid provider id")?;
    let field = data
        .get("field")
        .and_then(serde_json::Value::as_str)
        .ok_or("credential migration is missing its field")?;
    let value = data
        .get("value")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or("credential migration secret cannot be empty")?;
    if value.len() > crate::credential_broker::MAX_BROKER_SECRET_BYTES {
        return Err("credential migration secret exceeds its size limit".into());
    }

    let layer = snapshot
        .layers
        .iter()
        .find(|layer| {
            layer.path == source && layer.area != picogent_config::config_model::ConfigArea::System
        })
        .ok_or_else(|| {
            "credential migration source is outside the client config snapshot".to_string()
        })?;
    let marker =
        layer.values["provider"][provider]["_picogentSecretPresence"].as_object().ok_or_else(
            || "credential migration provider is not in the client config snapshot".to_string(),
        )?;
    let broker_field = match field {
        "api_key" if marker.get("api_key").and_then(serde_json::Value::as_bool) == Some(true) => {
            crate::credential_broker::BrokerField::ApiKey
        }
        header if header.starts_with("header:") => {
            let name = &header[7..];
            picogent_config::config_model::validate_provider_secret_header(name)?;
            let listed = marker
                .get("headers")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|headers| headers.iter().any(|value| value.as_str() == Some(name)));
            if !listed {
                return Err(
                    "credential migration header is not marked secret in the source layer".into()
                );
            }
            crate::credential_broker::BrokerField::Header(name.to_string())
        }
        "api_key" => {
            return Err(
                "credential migration API key is not marked secret in the source layer".into()
            );
        }
        _ => return Err("unsupported provider credential migration field".into()),
    };

    if state.owner_uid.is_some() {
        let broker = state
            .credential_broker
            .lock()
            .await
            .clone()
            .ok_or_else(|| "per-user credential broker is unavailable".to_string())?;
        broker
            .call(
                crate::credential_broker::BrokerOperation::Set,
                provider,
                &source,
                broker_field,
                Some(value.to_string()),
            )
            .await?;
    } else {
        let field = match broker_field {
            crate::credential_broker::BrokerField::ApiKey => {
                picogent_config::credential_store::SecretField::ApiKey
            }
            crate::credential_broker::BrokerField::Header(name) => {
                picogent_config::credential_store::SecretField::Header(name)
            }
        };
        picogent_config::credential_store::Keyring::set(provider, &source, &field, value)?;
    }
    Ok(())
}

pub(super) async fn migrate_provider_secrets(
    state: &UserHost,
    workspace: &str,
    mode: &str,
) -> Result<usize, String> {
    if state.owner_uid.is_some() {
        return Err(
            "provider-secret migration requires the per-user credential broker in system mode"
                .to_owned(),
        );
    }
    picogent_config::credential_store::Keyring::probe()?;
    let runtime = state.runtime(workspace, mode).await?;
    let secrets = runtime
        .config_walk
        .lock()
        .map_err(|_| "workspace config is unavailable".to_string())?
        .provider_secrets();

    for (scope, provider, field, value) in &secrets {
        let field = if field == "api_key" {
            picogent_config::credential_store::SecretField::ApiKey
        } else if let Some(name) = field.strip_prefix("header:") {
            picogent_config::credential_store::SecretField::Header(name.to_string())
        } else {
            return Err("unsupported provider secret field during migration".into());
        };
        picogent_config::credential_store::Keyring::set(provider, scope, &field, value)?;
    }

    set_credential_backend(state, picogent_config::credential_store::Backend::Keyring).await?;
    {
        let mut walk = runtime
            .config_walk
            .lock()
            .map_err(|_| "workspace config is unavailable".to_string())?;
        for (scope, provider, field, _) in &secrets {
            walk.remove_provider_secret_at(scope, provider, field)
                .map_err(|error| error.to_string())?;
        }
    }
    runtime.reload().await?;
    Ok(secrets.len())
}

pub(super) async fn apply_workspace_config_remove(
    state: &UserHost,
    workspace: &str,
    mode: &str,
    data: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let area: picogent_config::config_model::ConfigArea =
        serde_json::from_value(data.get("area").cloned().ok_or("config removal requires an area")?)
            .map_err(|error| format!("invalid config area: {error}"))?;
    let key = data
        .get("key")
        .and_then(serde_json::Value::as_str)
        .filter(|key| !key.is_empty())
        .ok_or("config removal requires a key")?;
    let runtime = state.runtime(workspace, mode).await?;
    {
        let mut walk = runtime
            .config_walk
            .lock()
            .map_err(|_| "workspace config is unavailable".to_string())?;
        walk.remove(area, key).map_err(|error| error.to_string())?;
    }
    let reload = runtime.reload().await?;
    let snapshot = runtime_config_snapshot(&runtime)?;
    Ok(serde_json::json!({
        "snapshot": snapshot,
        "reconnected": reload.reconnected,
        "removed": reload.removed,
        "failed": reload.failed,
        "tools": reload.tools,
    }))
}

pub(super) fn runtime_config_snapshot(
    runtime: &crate::runtime::Runtime,
) -> Result<picogent_config::config_model::ConfigSnapshot, String> {
    let backend = picogent_config::credential_store::backend(&runtime.identity.paths().config_dir)?;
    let walk =
        runtime.config_walk.lock().map_err(|_| "workspace config is unavailable".to_string())?;
    let mut snapshot = walk.redacted_snapshot();
    if backend == picogent_config::credential_store::Backend::Keyring
        && let Some(providers) = walk.tree.get("provider").and_then(toml::Value::as_table)
    {
        for (provider_id, provider) in providers {
            let fallback =
                walk.source_for(&format!("provider.{provider_id}")).unwrap_or(&runtime.cwd);
            let api_scope = walk.provider_secret_source(provider_id, "api_key").unwrap_or(fallback);
            let api_key = picogent_config::credential_store::Keyring::get(
                provider_id,
                api_scope,
                &picogent_config::credential_store::SecretField::ApiKey,
            )?
            .is_some();
            let mut authorization = false;
            let mut other_headers = false;
            if let Some(headers) = provider.get("headers").and_then(toml::Value::as_table) {
                for name in headers.keys().filter(|name| {
                    picogent_config::config_model::validate_provider_secret_header(name).is_ok()
                }) {
                    let scope = walk
                        .provider_secret_source(provider_id, &format!("header:{name}"))
                        .unwrap_or(api_scope);
                    if picogent_config::credential_store::Keyring::get(
                        provider_id,
                        scope,
                        &picogent_config::credential_store::SecretField::Header(name.clone()),
                    )?
                    .is_some()
                    {
                        if name.eq_ignore_ascii_case("authorization") {
                            authorization = true;
                        } else {
                            other_headers = true;
                        }
                    }
                }
            }
            if let Some(entry) = snapshot
                .tree
                .get_mut("provider")
                .and_then(serde_json::Value::as_object_mut)
                .and_then(|providers| providers.get_mut(provider_id))
                .and_then(serde_json::Value::as_object_mut)
            {
                let previous = entry
                    .get("_picogentSecretPresence")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                entry.insert(
                        "_picogentSecretPresence".into(),
                        serde_json::json!({
                            "api_key": api_key || previous["api_key"].as_bool().unwrap_or(false),
                            "authorization": authorization || previous["authorization"].as_bool().unwrap_or(false),
                            "other_headers": other_headers || previous["other_headers"].as_bool().unwrap_or(false),
                        }),
                    );
            }
        }
    }
    picogent_config::config_model::checked_config_snapshot(snapshot)
}
