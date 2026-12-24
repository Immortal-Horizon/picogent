//! Health, scheduling-control, and credential RPC operations.

use super::super::config_operations::{
    migrate_provider_secrets, store_migration_secret, validate_credential_backend,
};
use super::super::sandbox_status::{verify_worker_backend, worker_sandbox_warning};
use super::super::user_host::UserHost;
use picogent_protocol::Request;
use std::sync::Arc;

pub(super) async fn dispatch(
    state: Arc<UserHost>,
    request: &mut Request,
) -> (&'static str, serde_json::Value) {
    match request.operation.as_str() {
        "health" => (
            "ok",
            serde_json::json!({
                "system_service": state.owner_uid.is_some(),
                "worker_sandbox_available": verify_worker_backend().await.is_ok(),
                "worker_sandbox_warning": worker_sandbox_warning(),
            }),
        ),
        "schedule.status" => match request.data.get("source").and_then(|value| value.as_str()) {
            Some(source) => ("ok", state.task_status(source).await),
            None => (
                "error",
                serde_json::json!({"error": "schedule.status requires a client config snapshot"}),
            ),
        },
        "schedule.reload" => match request.data.get("source").and_then(|value| value.as_str()) {
            Some(source) => match state.reload_tasks(source).await {
                Ok((generation, enabled, hardlink_override_tasks)) => (
                    "ok",
                    serde_json::json!({
                        "generation": generation,
                        "enabled_tasks": enabled,
                        "hardlink_override_tasks": hardlink_override_tasks,
                    }),
                ),
                Err(error) => ("error", serde_json::json!({ "error": error })),
            },
            None => (
                "error",
                serde_json::json!({"error": "schedule.reload requires a client config snapshot"}),
            ),
        },
        "credentials.backend.status" => {
            let backend = request.data.get("backend").cloned().and_then(|value| {
                serde_json::from_value::<picogent_config::credential_store::Backend>(value).ok()
            });
            match backend {
                Some(picogent_config::credential_store::Backend::Keyring)
                    if state.owner_uid.is_some() =>
                {
                    let broker = state.credential_broker.lock().await.clone();
                    match broker {
                        Some(broker) => match broker
                            .call(
                                crate::credential_broker::BrokerOperation::Probe,
                                "probe",
                                std::path::Path::new("probe"),
                                crate::credential_broker::BrokerField::ApiKey,
                                None,
                            )
                            .await
                        {
                            Ok(_) => (
                                "ok",
                                serde_json::json!({"backend": picogent_config::credential_store::Backend::Keyring, "available": true}),
                            ),
                            Err(error) => (
                                "error",
                                serde_json::json!({"error": error, "backend": picogent_config::credential_store::Backend::Keyring, "available": false}),
                            ),
                        },
                        None => (
                            "error",
                            serde_json::json!({ "error": "per-user credential broker is unavailable", "backend": picogent_config::credential_store::Backend::Keyring, "available": false }),
                        ),
                    }
                }
                Some(picogent_config::credential_store::Backend::Keyring) => {
                    match picogent_config::credential_store::Keyring::probe() {
                        Ok(()) => (
                            "ok",
                            serde_json::json!({"backend": picogent_config::credential_store::Backend::Keyring, "available": true}),
                        ),
                        Err(error) => (
                            "error",
                            serde_json::json!({"error": error, "backend": picogent_config::credential_store::Backend::Keyring, "available": false}),
                        ),
                    }
                }
                Some(backend) => ("ok", serde_json::json!({"backend": backend})),
                None => {
                    ("error", serde_json::json!({"error": "client credential backend is required"}))
                }
            }
        }
        "credentials.backend.set" => match request.data.get("backend") {
            Some(backend) => {
                match serde_json::from_value::<picogent_config::credential_store::Backend>(
                    backend.clone(),
                ) {
                    Ok(backend) => match validate_credential_backend(&state, backend).await {
                        Ok(()) => ("ok", serde_json::json!({"backend": backend})),
                        Err(error) => ("error", serde_json::json!({"error": error})),
                    },
                    Err(error) => ("error", serde_json::json!({"error": error.to_string()})),
                }
            }
            None => ("error", serde_json::json!({"error": "backend is required"})),
        },
        "credentials.migrate.store" => {
            let result = match request.workspace.as_deref() {
                Some(workspace) => {
                    store_migration_secret(&state, workspace, std::mem::take(&mut request.data))
                        .await
                }
                None => Err("credentials.migrate.store requires workspace".into()),
            };
            match result {
                Ok(()) => ("ok", serde_json::json!({"stored": true})),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "credentials.migrate" => {
            let result = match (request.workspace.as_deref(), request.mode.as_deref()) {
                (Some(workspace), Some(mode)) => {
                    migrate_provider_secrets(&state, workspace, mode).await
                }
                _ => Err("credentials.migrate requires workspace and mode".into()),
            };
            match result {
                Ok(count) => ("ok", serde_json::json!({"migrated": count})),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        _ => ("unknown_operation", serde_json::Value::Null),
    }
}
