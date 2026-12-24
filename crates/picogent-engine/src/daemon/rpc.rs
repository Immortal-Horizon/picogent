//! Local RPC validation and operation dispatch.

use super::config_operations::{decode_config_snapshot, verify_broker_principal};
use super::user_host::UserHost;
use picogent_protocol::{PROTOCOL_VERSION, Response};
use std::sync::Arc;

pub(super) mod control;
pub(super) mod session;
pub(super) mod stream;
pub(super) mod workspace;

pub(super) fn incompatible_protocol_data(requested: u16) -> serde_json::Value {
    picogent_protocol::incompatible_response(
        env!("CARGO_PKG_VERSION"),
        std::process::id(),
        requested,
    )
    .data
}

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
    if request.protocol != PROTOCOL_VERSION {
        let response = Response {
            protocol: PROTOCOL_VERSION,
            status: "incompatible".to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            pid: std::process::id(),
            data: incompatible_protocol_data(request.protocol),
        };
        picogent_protocol::write_response(&mut stream, &response).await?;
        stream.shutdown().await.map_err(|error| error.to_string())?;
        return Ok(());
    }
    if request.operation == "credentials.broker.connect" {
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
    if let (Some(workspace), Some(snapshot)) =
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
    for client_config in request.client_configs.iter().cloned() {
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
    if request.operation == "session.run" {
        return stream::handle_run_connection(stream, request, state).await;
    }
    if request.operation == "session.follow" {
        return stream::handle_follow_connection(stream, request, state).await;
    }
    let stopping = can_shutdown && request.operation == "shutdown";
    let (status, data) = if let Some(result) =
        session::dispatch(Arc::clone(&state), &mut request).await
    {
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
