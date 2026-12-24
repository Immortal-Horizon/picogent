//! Workspace and project RPC operations.

use super::super::config_operations::{
    activate_workspace_config, apply_provider_secrets, apply_workspace_config_remove,
    apply_workspace_config_restore, apply_workspace_config_set, apply_workspace_config_set_many,
    decode_config_snapshot, runtime_config_snapshot,
};
use super::super::user_host::UserHost;
use super::super::workspace_operations::{
    workspace_agents_in_daemon, workspace_catalog_refresh_in_daemon,
    workspace_chatgpt_models_in_daemon, workspace_command_tool_permission_in_daemon,
    workspace_local_models_in_daemon, workspace_lsp_status_in_daemon,
    workspace_mcp_permission_revoke_in_daemon, workspace_mcp_reconnect_in_daemon,
    workspace_mcp_status_in_daemon, workspace_prompt_layers_in_daemon,
    workspace_provider_health_in_daemon,
};
use picogent_protocol::Request;
use std::sync::Arc;

pub(super) async fn dispatch(
    state: Arc<UserHost>,
    request: &mut Request,
) -> (&'static str, serde_json::Value) {
    match request.operation.as_str() {
        "workspace.open" => {
            let result = match (request.workspace.as_deref(), request.mode.as_deref()) {
                (Some(workspace), Some(mode)) => {
                    state.runtime(workspace, mode).await.map(|runtime| {
                        serde_json::json!({
                            "workspace": runtime.cwd.to_string_lossy(),
                            "project": runtime.project,
                        })
                    })
                }
                _ => Err("workspace.open requires workspace and mode".to_string()),
            };
            match result {
                Ok(data) => ("ok", data),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "project.init.draft" => {
            let result = match (request.workspace.as_deref(), request.mode.as_deref()) {
                (Some(workspace), Some(mode)) => match state.runtime(workspace, mode).await {
                    Ok(runtime) => crate::project_init::generate(&runtime).await,
                    Err(error) => Err(error),
                },
                _ => Err("project.init.draft requires workspace and mode".to_owned()),
            };
            match result {
                Ok(draft) => ("ok", serde_json::json!({"draft": draft})),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "project.manifest" => {
            let result = request
                .workspace
                .as_deref()
                .ok_or_else(|| "project.manifest requires workspace".to_owned())
                .and_then(|workspace| {
                    crate::project_init::scan_manifest(std::path::Path::new(workspace))
                })
                .and_then(|manifest| {
                    serde_json::to_value(manifest)
                        .map_err(|error| format!("cannot encode project manifest: {error}"))
                });
            match result {
                Ok(data) => ("ok", data),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "workspace.revoke" => match request.workspace.as_deref() {
            Some(workspace) => match state.revoke_workspace(workspace).await {
                Ok(()) => (
                    "ok",
                    serde_json::json!({
                        "workspace": workspace,
                        "revoked": true,
                        "next_step": "remove the daemon service account's workspace ACL; use workspace restore after access is granted again",
                    }),
                ),
                Err(error) => ("error", serde_json::json!({"error": error})),
            },
            None => ("error", serde_json::json!({"error": "workspace.revoke requires workspace"})),
        },
        "workspace.restore" => match request.workspace.as_deref() {
            Some(workspace) => match state.restore_workspace(workspace).await {
                Ok(workspace) => {
                    ("ok", serde_json::json!({"workspace": workspace, "revoked": false}))
                }
                Err(error) => ("error", serde_json::json!({"error": error})),
            },
            None => ("error", serde_json::json!({"error": "workspace.restore requires workspace"})),
        },
        "workspace.config.snapshot" => {
            let result = match (request.workspace.as_deref(), request.mode.as_deref()) {
                (Some(workspace), Some(mode)) => {
                    state.runtime(workspace, mode).await.and_then(|runtime| {
                        let snapshot = runtime_config_snapshot(&runtime)?;
                        serde_json::to_value(snapshot).map_err(|error| error.to_string())
                    })
                }
                _ => Err("workspace.config.snapshot requires workspace and mode".to_string()),
            };
            match result {
                Ok(data) => ("ok", data),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "workspace.prompt_layers" => {
            let result = match (request.workspace.as_deref(), request.mode.as_deref()) {
                (Some(workspace), Some(mode)) => {
                    workspace_prompt_layers_in_daemon(&state, workspace, mode).await
                }
                _ => Err("workspace.prompt_layers requires workspace and mode".to_string()),
            };
            match result {
                Ok(data) => ("ok", data),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "workspace.config.activate" => {
            let result = match (
                request.workspace.as_deref(),
                request.mode.as_deref(),
                request.client_config.clone(),
            ) {
                (Some(workspace), Some(mode), Some(snapshot)) => {
                    match decode_config_snapshot(snapshot) {
                        Ok(snapshot) => {
                            activate_workspace_config(&state, workspace, mode, snapshot).await
                        }
                        Err(error) => Err(error),
                    }
                }
                _ => Err("workspace.config.activate requires a client snapshot".to_string()),
            };
            match result {
                Ok(data) => ("ok", data),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "workspace.config.set" => {
            let result = match (request.workspace.as_deref(), request.mode.as_deref()) {
                (Some(workspace), Some(mode)) => {
                    if state.owner_uid.is_some() {
                        Err("configuration writes must be performed by the authenticated client"
                            .into())
                    } else {
                        apply_workspace_config_set(
                            &state,
                            workspace,
                            mode,
                            std::mem::take(&mut request.data),
                        )
                        .await
                    }
                }
                _ => Err("workspace.config.set requires workspace and mode".to_string()),
            };
            match result {
                Ok(data) => ("ok", data),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "workspace.config.restore" => {
            let result = match (request.workspace.as_deref(), request.mode.as_deref()) {
                (Some(workspace), Some(mode)) => {
                    if state.owner_uid.is_some() {
                        Err("configuration writes must be performed by the authenticated client"
                            .into())
                    } else {
                        apply_workspace_config_restore(
                            &state,
                            workspace,
                            mode,
                            std::mem::take(&mut request.data),
                        )
                        .await
                    }
                }
                _ => Err("workspace.config.restore requires workspace and mode".to_string()),
            };
            match result {
                Ok(data) => ("ok", data),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "workspace.config.set_many" => {
            let result = match (request.workspace.as_deref(), request.mode.as_deref()) {
                (Some(workspace), Some(mode)) => {
                    if state.owner_uid.is_some() {
                        Err("configuration writes must be performed by the authenticated client"
                            .into())
                    } else {
                        apply_workspace_config_set_many(
                            &state,
                            workspace,
                            mode,
                            std::mem::take(&mut request.data),
                        )
                        .await
                    }
                }
                _ => Err("workspace.config.set_many requires workspace and mode".to_string()),
            };
            match result {
                Ok(data) => ("ok", data),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "provider.secrets.set" => {
            let result = match (request.workspace.as_deref(), request.mode.as_deref()) {
                (Some(workspace), Some(mode)) => {
                    apply_provider_secrets(
                        &state,
                        workspace,
                        mode,
                        std::mem::take(&mut request.data),
                    )
                    .await
                }
                _ => Err("provider.secrets.set requires workspace and mode".to_string()),
            };
            match result {
                Ok(data) => ("ok", data),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "workspace.config.remove" => {
            let result = match (request.workspace.as_deref(), request.mode.as_deref()) {
                (Some(workspace), Some(mode)) => {
                    if state.owner_uid.is_some() {
                        Err("configuration writes must be performed by the authenticated client"
                            .into())
                    } else {
                        apply_workspace_config_remove(
                            &state,
                            workspace,
                            mode,
                            std::mem::take(&mut request.data),
                        )
                        .await
                    }
                }
                _ => Err("workspace.config.remove requires workspace and mode".to_string()),
            };
            match result {
                Ok(data) => ("ok", data),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "workspace.mcp_status" => {
            let result = match (request.workspace.as_deref(), request.mode.as_deref()) {
                (Some(workspace), Some(mode)) => {
                    let session_id =
                        request.data.get("session_id").and_then(serde_json::Value::as_str);
                    workspace_mcp_status_in_daemon(&state, workspace, mode, session_id).await
                }
                _ => Err("workspace.mcp_status requires workspace and mode".to_string()),
            };
            match result {
                Ok(data) => ("ok", data),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "workspace.lsp_status" => {
            let result = match (request.workspace.as_deref(), request.mode.as_deref()) {
                (Some(workspace), Some(mode)) => {
                    let session_id =
                        request.data.get("session_id").and_then(serde_json::Value::as_str);
                    workspace_lsp_status_in_daemon(&state, workspace, mode, session_id).await
                }
                _ => Err("workspace.lsp_status requires workspace and mode".to_string()),
            };
            match result {
                Ok(data) => ("ok", data),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "workspace.mcp_reconnect" => {
            let result = match (
                request.workspace.as_deref(),
                request.mode.as_deref(),
                request.data.get("server").and_then(serde_json::Value::as_str),
            ) {
                (Some(workspace), Some(mode), Some(server)) if !server.is_empty() => {
                    workspace_mcp_reconnect_in_daemon(&state, workspace, mode, server).await
                }
                _ => {
                    Err("workspace.mcp_reconnect requires workspace, mode, and server".to_string())
                }
            };
            match result {
                Ok(data) => ("ok", data),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "workspace.mcp_permission_revoke" => {
            let result = match (
                    request.workspace.as_deref(),
                    request.mode.as_deref(),
                    request.data.get("action").and_then(serde_json::Value::as_str),
                    request.data.get("resource").and_then(serde_json::Value::as_str),
                ) {
                    (Some(workspace), Some(mode), Some(action), Some(resource)) => {
                        workspace_mcp_permission_revoke_in_daemon(
                            &state, workspace, mode, action, resource,
                        )
                        .await
                    }
                    _ => Err(
                        "workspace.mcp_permission_revoke requires workspace, mode, action, and resource"
                            .to_string(),
                    ),
                };
            match result {
                Ok(data) => ("ok", data),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "workspace.command_tool_permission" => {
            let result = match (
                request.workspace.as_deref(),
                request.mode.as_deref(),
                request.data.get("tool").and_then(serde_json::Value::as_str),
                request.data.get("grant").and_then(serde_json::Value::as_bool),
            ) {
                (Some(workspace), Some(mode), Some(tool), Some(grant)) => {
                    workspace_command_tool_permission_in_daemon(
                        &state, workspace, mode, tool, grant,
                    )
                    .await
                }
                _ => Err(
                    "workspace.command_tool_permission requires workspace, mode, tool, and grant"
                        .to_string(),
                ),
            };
            match result {
                Ok(data) => ("ok", data),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "workspace.catalog_refresh" => {
            let result = match (request.workspace.as_deref(), request.mode.as_deref()) {
                (Some(workspace), Some(mode)) => {
                    workspace_catalog_refresh_in_daemon(&state, workspace, mode).await
                }
                _ => Err("workspace.catalog_refresh requires workspace and mode".to_string()),
            };
            match result {
                Ok(data) => ("ok", data),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "workspace.local_models" => {
            let result = match (request.workspace.as_deref(), request.mode.as_deref()) {
                (Some(workspace), Some(mode)) => {
                    let provider = request.data.get("provider").and_then(serde_json::Value::as_str);
                    workspace_local_models_in_daemon(&state, workspace, mode, provider).await
                }
                _ => Err("workspace.local_models requires workspace and mode".to_string()),
            };
            match result {
                Ok(data) => ("ok", data),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "workspace.provider_health" => {
            let result = match (request.workspace.as_deref(), request.mode.as_deref()) {
                (Some(workspace), Some(mode)) => {
                    workspace_provider_health_in_daemon(&state, workspace, mode).await
                }
                _ => Err("workspace.provider_health requires workspace and mode".to_string()),
            };
            match result {
                Ok(data) => ("ok", data),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "workspace.chatgpt_models" => {
            let result = match (request.workspace.as_deref(), request.mode.as_deref()) {
                (Some(workspace), Some(mode)) => {
                    workspace_chatgpt_models_in_daemon(&state, workspace, mode).await
                }
                _ => Err("workspace.chatgpt_models requires workspace and mode".to_string()),
            };
            match result {
                Ok(data) => ("ok", data),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "workspace.reload" => {
            let result = match (request.workspace.as_deref(), request.mode.as_deref()) {
                (Some(workspace), Some(mode)) => {
                    let snapshot = if state.owner_uid.is_some() {
                        request.client_config.clone().map(decode_config_snapshot).transpose()
                    } else {
                        Ok(None)
                    };
                    match snapshot {
                        Ok(snapshot) => state.reload_workspace(workspace, mode, snapshot).await,
                        Err(error) => Err(error),
                    }
                }
                _ => Err("workspace.reload requires workspace and mode".to_string()),
            };
            match result {
                Ok(report) => (
                    "ok",
                    serde_json::json!({
                        "reconnected": report.reconnected,
                        "removed": report.removed,
                        "failed": report.failed,
                        "tools": report.tools,
                    }),
                ),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "workspace.agents" => match request.workspace.as_deref() {
            Some(workspace) => {
                match workspace_agents_in_daemon(&state, workspace, "terminal").await {
                    Ok(agents) => ("ok", serde_json::json!({"agents": agents})),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            None => ("error", serde_json::json!({"error": "workspace.agents requires workspace"})),
        },
        "workspace.agent.configured" => match request.workspace.as_deref() {
            Some(workspace) => {
                let result = state
                    .runtime(workspace, "terminal")
                    .await
                    .map(|runtime| neurust::agent::load(&runtime.config));
                match result {
                    Ok(agents) => match serde_json::to_value(agents) {
                        Ok(data) => ("ok", data),
                        Err(error) => ("error", serde_json::json!({"error": error.to_string()})),
                    },
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            None => (
                "error",
                serde_json::json!({"error": "workspace.agent.configured requires workspace"}),
            ),
        },
        _ => ("unknown_operation", serde_json::Value::Null),
    }
}
