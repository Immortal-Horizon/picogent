//! Local RPC validation and operation dispatch.

use super::{
    PROTOCOL_VERSION, Request, Response, RunRequest, UserHost, activate_workspace_config,
    apply_provider_secrets, apply_workspace_config_remove, apply_workspace_config_restore,
    apply_workspace_config_set, apply_workspace_config_set_many, children_in_daemon,
    close_session_in_daemon, create_session_in_daemon, decode_config_snapshot,
    delegations_in_daemon, expand_command_in_daemon, incompatible_protocol_data,
    interaction_answer, interrupt_session_in_daemon, mutate_session_in_daemon,
    parse_checkpoint_approvals, permission_mode, permission_reply, prompt_session_in_daemon,
    runtime_config_snapshot, session_check_in_daemon, session_cursor_in_daemon,
    session_export_in_daemon, session_inbox_in_daemon, session_permission_mode_set_in_daemon,
    session_plan_in_daemon, session_prompt_layers_in_daemon, session_replay_in_daemon,
    session_revert_state_in_daemon, session_sandbox_modes_in_daemon, session_share_in_daemon,
    session_shell_egress_in_daemon, session_shell_jobs_in_daemon, session_shell_kill_in_daemon,
    session_shell_output_in_daemon, session_tasks_in_daemon, session_tool_preflight_in_daemon,
    session_transcript_in_daemon, usage_report_in_daemon, validate_session_search,
    verify_broker_principal, workspace_agents_in_daemon, workspace_catalog_refresh_in_daemon,
    workspace_chatgpt_models_in_daemon, workspace_command_tool_permission_in_daemon,
    workspace_local_models_in_daemon, workspace_lsp_status_in_daemon,
    workspace_mcp_permission_revoke_in_daemon, workspace_mcp_reconnect_in_daemon,
    workspace_mcp_status_in_daemon, workspace_prompt_layers_in_daemon,
    workspace_provider_health_in_daemon,
};
use std::sync::Arc;

pub(super) mod control;
pub(super) mod session;
pub(super) mod workspace;
#[cfg(test)]
pub(super) use session::{handle_follow_connection, write_frame};

pub(super) async fn handle_connection<S>(
    mut stream: S,
    shutdown: tokio::sync::watch::Sender<bool>,
    state: Arc<UserHost>,
    can_shutdown: bool,
    peer_uid: Option<u32>,
) -> Result<(), String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    use tokio::io::AsyncWriteExt;

    if let Some(owner_uid) = state.owner_uid
        && peer_uid != Some(owner_uid)
    {
        return Err("daemon connection peer does not match per-user state".to_owned());
    }

    let mut request = picogent_protocol::read_request(&mut stream).await?;
    let compatible = request.protocol == PROTOCOL_VERSION;
    if compatible && request.operation == "credentials.broker.connect" {
        let uid = peer_uid
            .ok_or_else(|| "credential broker requires authenticated Unix IPC".to_string())?;
        verify_broker_principal(state.owner_uid, Some(uid))?;
        let handshake: crate::credential_broker::BrokerHandshake =
            serde_json::from_value(request.data)
                .map_err(|error| format!("invalid credential broker handshake: {error}"))?;
        if handshake.protocol != crate::credential_broker::BROKER_PROTOCOL_VERSION {
            return Err("incompatible credential broker protocol".into());
        }
        let (client, commands, stopped) = crate::credential_broker::BrokerClient::channel();
        let previous = state.credential_broker.lock().await.replace(Arc::clone(&client));
        if let Some(previous) = previous {
            previous.close();
        }
        let response = Response {
            protocol: PROTOCOL_VERSION,
            status: "ok".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            pid: std::process::id(),
            data: serde_json::json!({"registered": true}),
        };
        picogent_protocol::write_response(&mut stream, &response).await?;
        let result = crate::credential_broker::serve(stream, commands, stopped).await;
        let mut registered = state.credential_broker.lock().await;
        if registered.as_ref().is_some_and(|current| Arc::ptr_eq(current, &client)) {
            *registered = None;
        }
        return result;
    }
    if compatible
        && let (Some(workspace), Some(snapshot)) =
            (request.workspace.as_deref(), request.client_config.clone())
        && let Err(error) = async {
            let snapshot = decode_config_snapshot(snapshot)?;
            state.cache_workspace_config_snapshot(workspace, snapshot).await
        }
        .await
    {
        let response = Response {
            protocol: PROTOCOL_VERSION,
            status: "error".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            pid: std::process::id(),
            data: serde_json::json!({"error": error}),
        };
        picogent_protocol::write_response(&mut stream, &response).await?;
        return Ok(());
    }
    for client_config in request.client_configs.iter().filter(|_| compatible).cloned() {
        let snapshot = decode_config_snapshot(client_config.snapshot)?;
        if let Err(error) =
            state.cache_workspace_config_snapshot(&client_config.workspace, snapshot).await
        {
            let response = Response {
                protocol: PROTOCOL_VERSION,
                status: "error".to_string(),
                version: env!("CARGO_PKG_VERSION").to_string(),
                pid: std::process::id(),
                data: serde_json::json!({"error": error}),
            };
            picogent_protocol::write_response(&mut stream, &response).await?;
            return Ok(());
        }
    }
    if compatible && request.operation == "session.run" {
        return session::handle_run_connection(stream, request, state).await;
    }
    if compatible && request.operation == "session.follow" {
        return session::handle_follow_connection(stream, request, state).await;
    }
    let stopping = compatible && can_shutdown && request.operation == "shutdown";
    let (status, data) = if !compatible {
        ("incompatible", incompatible_protocol_data(request.protocol))
    } else if let Some(result) = session::dispatch(Arc::clone(&state), &mut request).await {
        result
    } else if request.operation.starts_with("workspace.")
        || request.operation.starts_with("project.")
    {
        workspace::dispatch(Arc::clone(&state), &mut request).await
    } else if request.operation == "health"
        || request.operation.starts_with("schedule.")
        || request.operation.starts_with("credentials.")
    {
        control::dispatch(Arc::clone(&state), &mut request).await
    } else {
        match request.operation.as_str() {
            "shutdown" if can_shutdown => ("stopping", serde_json::Value::Null),
            "shutdown" => (
                "error",
                serde_json::json!({ "error": "system daemon shutdown requires the service account" }),
            ),
            _ => ("unknown_operation", serde_json::Value::Null),
        }
    };
    let response = Response {
        protocol: PROTOCOL_VERSION,
        status: status.to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        pid: std::process::id(),
        data,
    };
    let response = if picogent_protocol::encode_response(&response).is_err() {
        Response {
            protocol: PROTOCOL_VERSION,
            status: "error".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            pid: std::process::id(),
            data: serde_json::json!({"error": "daemon response exceeds maximum frame size"}),
        }
    } else {
        response
    };
    picogent_protocol::write_response(&mut stream, &response).await?;
    stream.shutdown().await.map_err(|err| err.to_string())?;
    if stopping {
        let _ = shutdown.send(true);
    }
    Ok(())
}
