//! Wire contract for the per-user credential helper.
//!
//! The system daemon cannot access a connected user's OS keyring. A helper
//! running in that user's login session registers over authenticated daemon
//! IPC and handles these bounded commands while the keyring is available.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};

pub const BROKER_PROTOCOL_VERSION: u16 = 1;
pub const MAX_BROKER_SECRET_BYTES: usize = 64 * 1024;

/// First frame sent by the user-session helper when it registers with a
/// system daemon. The daemon binds the connection to the UID from socket peer
/// credentials; this structure deliberately contains no identity fields.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrokerHandshake {
    pub protocol: u16,
}

/// A daemon-to-helper credential operation. Paths and provider identifiers
/// travel only over the authenticated local socket; keyring account names
/// remain digest-based in the helper.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrokerRequest {
    pub id: u64,
    pub operation: BrokerOperation,
    pub provider: String,
    pub scope: PathBuf,
    pub field: BrokerField,
    #[serde(default)]
    pub secret: Option<String>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BrokerOperation {
    Probe,
    Get,
    Set,
    Delete,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case", tag = "kind", content = "name")]
pub enum BrokerField {
    ApiKey,
    Header(String),
}

/// Result frame returned by the helper. Secret values are transient payloads;
/// callers must not serialize this frame into task history, events, or logs.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrokerResponse {
    pub id: u64,
    pub result: Result<Option<String>, String>,
}

pub(crate) struct PendingCommand {
    request: BrokerRequest,
    response: oneshot::Sender<Result<Option<String>, String>>,
}

/// Handle to one authenticated per-user helper connection.
pub(crate) struct BrokerClient {
    commands: mpsc::Sender<PendingCommand>,
    next_id: AtomicU64,
    shutdown: tokio::sync::watch::Sender<bool>,
}

impl BrokerClient {
    pub(crate) fn channel()
    -> (Arc<Self>, mpsc::Receiver<PendingCommand>, tokio::sync::watch::Receiver<bool>) {
        let (commands, receiver) = mpsc::channel(32);
        let (shutdown, stopped) = tokio::sync::watch::channel(false);
        (Arc::new(Self { commands, next_id: AtomicU64::new(1), shutdown }), receiver, stopped)
    }

    pub(crate) fn close(&self) {
        let _ = self.shutdown.send(true);
    }

    pub(crate) async fn call(
        &self,
        operation: BrokerOperation,
        provider: &str,
        scope: &std::path::Path,
        field: BrokerField,
        secret: Option<String>,
    ) -> Result<Option<String>, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        if id == 0 || id == u64::MAX {
            return Err("credential broker request ID space exhausted".into());
        }
        let request = BrokerRequest {
            id,
            operation,
            provider: provider.to_owned(),
            scope: scope.to_path_buf(),
            field,
            secret,
        };
        request.validate()?;
        let (response, receiver) = oneshot::channel();
        self.commands
            .send(PendingCommand { request, response })
            .await
            .map_err(|_| "per-user credential broker is disconnected".to_string())?;
        tokio::time::timeout(std::time::Duration::from_secs(30), receiver)
            .await
            .map_err(|_| "per-user credential broker request timed out".to_string())?
            .map_err(|_| "per-user credential broker disconnected before replying".to_string())?
    }
}

/// Serves one registered helper connection until either side disconnects.
/// Every pending request is failed when the stream ends so callers never wait
/// forever on a vanished login service.
pub(crate) async fn serve<S>(
    stream: S,
    mut commands: mpsc::Receiver<PendingCommand>,
    mut stopped: tokio::sync::watch::Receiver<bool>,
) -> Result<(), String>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (reader, mut writer) = tokio::io::split(stream);
    let (incoming_tx, mut incoming_rx) = mpsc::channel(32);
    let reader_task = tokio::spawn(async move {
        let mut reader = reader;
        loop {
            let result = read_response(&mut reader).await;
            let disconnected = result.is_err();
            if incoming_tx.send(result).await.is_err() || disconnected {
                return;
            }
        }
    });
    let mut pending = std::collections::HashMap::new();
    let result = loop {
        tokio::select! {
            changed = stopped.changed() => {
                if changed.is_err() || *stopped.borrow() {
                    break Err("per-user credential broker registration was replaced".into());
                }
            }
            command = commands.recv() => {
                let Some(command) = command else {
                    break Err("per-user credential broker was unregistered".into());
                };
                let id = command.request.id;
                if pending.insert(id, command.response).is_some() {
                    break Err("duplicate credential broker request ID".into());
                }
                if let Err(error) = write_frame(&mut writer, &command.request).await {
                    break Err(error);
                }
            }
            response = incoming_rx.recv() => {
                match response {
                    Some(Ok(response)) => {
                        if let Err(error) = response.validate() {
                            break Err(error);
                        }
                        let Some(sender) = pending.remove(&response.id) else {
                            break Err("credential broker returned an unknown request ID".into());
                        };
                        let _ = sender.send(response.result);
                    }
                    Some(Err(error)) => break Err(error),
                    None => break Err("credential broker connection closed".into()),
                }
            }
        }
    };
    reader_task.abort();
    for (_, response) in pending {
        let _ = response.send(Err("per-user credential broker disconnected".into()));
    }
    result
}

async fn read_response<R>(reader: &mut R) -> Result<BrokerResponse, String>
where
    R: AsyncRead + Unpin,
{
    let mut length = [0_u8; 4];
    reader.read_exact(&mut length).await.map_err(|error| error.to_string())?;
    let length = u32::from_be_bytes(length) as usize;
    if length == 0 || length > MAX_BROKER_SECRET_BYTES + 8192 {
        return Err("invalid credential broker response frame size".into());
    }
    let mut bytes = vec![0; length];
    reader.read_exact(&mut bytes).await.map_err(|error| error.to_string())?;
    let response: BrokerResponse =
        serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
    response.validate()?;
    Ok(response)
}

async fn write_frame<W, T>(writer: &mut W, value: &T) -> Result<(), String>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let bytes = serde_json::to_vec(value).map_err(|error| error.to_string())?;
    if bytes.is_empty() || bytes.len() > MAX_BROKER_SECRET_BYTES + 8192 {
        return Err("credential broker request exceeds its frame size limit".into());
    }
    let length = u32::try_from(bytes.len()).map_err(|error| error.to_string())?;
    writer.write_all(&length.to_be_bytes()).await.map_err(|error| error.to_string())?;
    writer.write_all(&bytes).await.map_err(|error| error.to_string())?;
    Ok(())
}

impl BrokerRequest {
    pub fn validate(&self) -> Result<(), String> {
        if self.id == 0 {
            return Err("credential broker request ID must be nonzero".into());
        }
        if self.provider.is_empty() || self.provider.len() > 256 {
            return Err("credential broker provider ID is empty or too long".into());
        }
        if self.scope.as_os_str().is_empty() || self.scope.as_os_str().len() > 4096 {
            return Err("credential broker scope is empty or too long".into());
        }
        if let BrokerField::Header(name) = &self.field {
            picogent_config::config_model::validate_provider_secret_header(name)?;
        }
        match (self.operation, self.secret.as_ref()) {
            (BrokerOperation::Set, Some(secret)) if secret.len() <= MAX_BROKER_SECRET_BYTES => {}
            (BrokerOperation::Set, Some(_)) => {
                return Err("credential broker secret exceeds its size limit".into());
            }
            (BrokerOperation::Set, None) => {
                return Err("credential broker set requires a secret".into());
            }
            (_, Some(_)) => {
                return Err("credential broker secret is valid only for set".into());
            }
            _ => {}
        }
        Ok(())
    }
}

impl BrokerResponse {
    pub fn validate(&self) -> Result<(), String> {
        if let Ok(Some(secret)) = &self.result
            && secret.len() > MAX_BROKER_SECRET_BYTES
        {
            return Err("credential broker response exceeds its size limit".into());
        }
        if let Err(error) = &self.result
            && error.len() > 4096
        {
            return Err("credential broker error exceeds its size limit".into());
        }
        Ok(())
    }
}

/// Runs the per-user login-session helper that gives the system daemon access
/// to this user's keyring without exposing that keyring to the service account.
#[cfg(unix)]
pub async fn serve_user_helper() -> Result<(), String> {
    use std::time::Duration;
    use tokio::net::UnixStream;

    let mut terminate =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .map_err(|error| format!("cannot listen for credential broker shutdown: {error}"))?;
    loop {
        let connected = tokio::select! {
            _ = tokio::signal::ctrl_c() => return Ok(()),
            _ = terminate.recv() => return Ok(()),
            result = UnixStream::connect(picogent_config::paths::system_socket_path()) => result,
        };
        match connected {
            Ok(stream) => {
                if let Err(error) = credential_broker_session(stream).await {
                    tracing::warn!(target: "picogent::credentials", %error, "credential broker disconnected");
                }
            }
            Err(error) => {
                tracing::debug!(target: "picogent::credentials", %error, "system daemon unavailable to credential broker");
            }
        }
        tokio::select! {
            _ = tokio::signal::ctrl_c() => return Ok(()),
            _ = terminate.recv() => return Ok(()),
            _ = tokio::time::sleep(Duration::from_secs(2)) => {}
        }
    }
}

#[cfg(not(unix))]
pub async fn serve_user_helper() -> Result<(), String> {
    Err("per-user OS-keyring broker is not available on this platform".into())
}

#[cfg(unix)]
async fn credential_broker_session(mut stream: tokio::net::UnixStream) -> Result<(), String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let request = picogent_protocol::Request {
        protocol: picogent_protocol::PROTOCOL_VERSION,
        operation: "credentials.broker.connect".into(),
        workspace: None,
        mode: None,
        limit: None,
        session: None,
        after: None,
        data: serde_json::to_value(crate::credential_broker::BrokerHandshake {
            protocol: crate::credential_broker::BROKER_PROTOCOL_VERSION,
        })
        .map_err(|error| error.to_string())?,
        client_config: None,
        client_configs: Vec::new(),
    };
    picogent_protocol::write_request(&mut stream, &request).await?;
    let response = picogent_protocol::read_response(&mut stream).await?;
    if response.protocol != picogent_protocol::PROTOCOL_VERSION || response.status != "ok" {
        return Err(response.data["error"]
            .as_str()
            .unwrap_or("system daemon refused credential broker registration")
            .to_owned());
    }

    loop {
        let mut length = [0_u8; 4];
        stream.read_exact(&mut length).await.map_err(|error| error.to_string())?;
        let length = u32::from_be_bytes(length) as usize;
        if length == 0 || length > crate::credential_broker::MAX_BROKER_SECRET_BYTES + 8192 {
            return Err("invalid credential broker request frame size".into());
        }
        let mut bytes = vec![0; length];
        stream.read_exact(&mut bytes).await.map_err(|error| error.to_string())?;
        let request: crate::credential_broker::BrokerRequest =
            serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
        let id = request.id;
        let result = match request.validate() {
            Ok(()) => {
                tokio::task::spawn_blocking(move || execute_credential_broker_request(request))
                    .await
                    .map_err(|error| format!("credential keyring operation failed: {error}"))?
            }
            Err(error) => Err(error),
        };
        let response = crate::credential_broker::BrokerResponse { id, result };
        let bytes = serde_json::to_vec(&response).map_err(|error| error.to_string())?;
        stream
            .write_all(&(bytes.len() as u32).to_be_bytes())
            .await
            .map_err(|error| error.to_string())?;
        stream.write_all(&bytes).await.map_err(|error| error.to_string())?;
    }
}

#[cfg(unix)]
fn execute_credential_broker_request(
    request: crate::credential_broker::BrokerRequest,
) -> Result<Option<String>, String> {
    use crate::credential_broker::{BrokerField, BrokerOperation};
    use picogent_config::credential_store::{Keyring, SecretField};

    let field = match request.field {
        BrokerField::ApiKey => SecretField::ApiKey,
        BrokerField::Header(name) => SecretField::Header(name),
    };
    match request.operation {
        BrokerOperation::Probe => Keyring::probe().map(|()| None),
        BrokerOperation::Get => Keyring::get(&request.provider, &request.scope, &field),
        BrokerOperation::Set => {
            let secret =
                request.secret.as_deref().ok_or("credential broker set requires a secret")?;
            Keyring::set(&request.provider, &request.scope, &field, secret)?;
            Ok(None)
        }
        BrokerOperation::Delete => {
            Keyring::delete(&request.provider, &request.scope, &field)?;
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn request(operation: BrokerOperation, secret: Option<String>) -> BrokerRequest {
        BrokerRequest {
            id: 1,
            operation,
            provider: "provider-a".into(),
            scope: PathBuf::from("/workspace/config.toml"),
            field: BrokerField::Header("X-Api-Key".into()),
            secret,
        }
    }

    #[test]
    fn handshake_does_not_accept_identity_claims() {
        let error = serde_json::from_str::<BrokerHandshake>(
            r#"{"protocol":1,"uid":1000,"home":"/home/user"}"#,
        )
        .unwrap_err();
        assert!(error.to_string().contains("unknown field"));
    }

    #[test]
    fn broker_request_validation_is_operation_specific() {
        assert!(request(BrokerOperation::Get, None).validate().is_ok());
        assert!(request(BrokerOperation::Set, Some("value".into())).validate().is_ok());
        assert!(request(BrokerOperation::Set, None).validate().is_err());
        assert!(request(BrokerOperation::Get, Some("value".into())).validate().is_err());
    }

    #[test]
    fn broker_request_rejects_invalid_headers_and_oversized_secrets() {
        let mut invalid_header = request(BrokerOperation::Get, None);
        invalid_header.field = BrokerField::Header("Bad Header".into());
        assert!(invalid_header.validate().is_err());

        let oversized =
            request(BrokerOperation::Set, Some("x".repeat(MAX_BROKER_SECRET_BYTES + 1)));
        assert!(oversized.validate().is_err());
    }

    #[test]
    fn broker_response_bounds_secret_and_error_payloads() {
        let oversized_secret =
            BrokerResponse { id: 1, result: Ok(Some("x".repeat(MAX_BROKER_SECRET_BYTES + 1))) };
        assert!(oversized_secret.validate().is_err());

        let oversized_error = BrokerResponse { id: 1, result: Err("x".repeat(4097)) };
        assert!(oversized_error.validate().is_err());
    }

    #[tokio::test]
    async fn broker_client_correlates_responses_and_returns_secret() {
        let (client, commands, stopped) = BrokerClient::channel();
        let (daemon_stream, mut helper_stream) = tokio::io::duplex(128 * 1024);
        tokio::spawn(serve(daemon_stream, commands, stopped));

        let call_client = Arc::clone(&client);
        let call = tokio::spawn(async move {
            call_client
                .call(
                    BrokerOperation::Get,
                    "provider-a",
                    std::path::Path::new("/workspace/config.toml"),
                    BrokerField::ApiKey,
                    None,
                )
                .await
        });

        let mut length = [0_u8; 4];
        helper_stream.read_exact(&mut length).await.unwrap();
        let length = u32::from_be_bytes(length) as usize;
        let mut bytes = vec![0; length];
        helper_stream.read_exact(&mut bytes).await.unwrap();
        let request: BrokerRequest = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(request.operation, BrokerOperation::Get);

        let response = serde_json::to_vec(&BrokerResponse {
            id: request.id,
            result: Ok(Some("transient-secret".into())),
        })
        .unwrap();
        helper_stream.write_all(&(response.len() as u32).to_be_bytes()).await.unwrap();
        helper_stream.write_all(&response).await.unwrap();
        assert_eq!(call.await.unwrap().unwrap(), Some("transient-secret".into()));
    }

    #[tokio::test]
    async fn broker_disconnect_fails_pending_calls() {
        let (client, commands, stopped) = BrokerClient::channel();
        let (daemon_stream, mut helper_stream) = tokio::io::duplex(128 * 1024);
        tokio::spawn(serve(daemon_stream, commands, stopped));

        let call_client = Arc::clone(&client);
        let call = tokio::spawn(async move {
            call_client
                .call(
                    BrokerOperation::Get,
                    "provider-a",
                    std::path::Path::new("/workspace/config.toml"),
                    BrokerField::ApiKey,
                    None,
                )
                .await
        });

        let mut length = [0_u8; 4];
        helper_stream.read_exact(&mut length).await.unwrap();
        drop(helper_stream);
        let error = call.await.unwrap().unwrap_err();
        assert!(error.contains("disconnected"));
    }
}
