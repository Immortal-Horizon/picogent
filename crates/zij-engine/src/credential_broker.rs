//! Wire contract for the authenticated per-user service helper.
//!
//! The system daemon cannot access a connected user's OS keyring or execute
//! workspace workers under that user's OS identity. A helper running in that
//! user's login session registers over authenticated daemon IPC and handles
//! bounded credential and worker requests.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};

pub const BROKER_PROTOCOL_VERSION: u16 = 2;
pub const MAX_BROKER_SECRET_BYTES: usize = 64 * 1024;
pub const MAX_BROKER_FRAME_BYTES: usize = 8 * 1024 * 1024;

/// First frame sent by the user-session helper when it registers with a
/// system daemon. The daemon binds the connection to the UID from socket peer
/// credentials; this structure deliberately contains no identity fields.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrokerHandshake {
    pub protocol: u16,
}

/// One daemon-to-helper operation.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrokerRequest {
    pub id: u64,
    pub kind: BrokerRequestKind,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "request", deny_unknown_fields)]
pub enum BrokerRequestKind {
    Credential(CredentialRequest),
    ExecuteWorker { tool: String, request: Box<neurust::tool::worker::WorkerRequest> },
    Checkpoint { workspace_root: PathBuf, operation: zij_protocol::checkpoints::Operation },
}

/// Credential request fields are scoped to provider and workspace/config.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CredentialRequest {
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
    pub result: Result<BrokerResult, String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "value", deny_unknown_fields)]
pub enum BrokerResult {
    Credential(Option<String>),
    Worker(neurust::tool::worker::WorkerResponse),
    Checkpoint(serde_json::Value),
}

pub(crate) struct PendingCommand {
    request: BrokerRequest,
    response: oneshot::Sender<Result<BrokerResult, String>>,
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
            kind: BrokerRequestKind::Credential(CredentialRequest {
                operation,
                provider: provider.to_owned(),
                scope: scope.to_path_buf(),
                field,
                secret,
            }),
        };
        request.validate()?;
        match self.send(request, std::time::Duration::from_secs(30)).await? {
            BrokerResult::Credential(secret) => Ok(secret),
            _ => {
                Err("user service returned a non-credential result for a credential request".into())
            }
        }
    }

    pub(crate) async fn execute_worker(
        &self,
        tool: &str,
        request: neurust::tool::worker::WorkerRequest,
    ) -> Result<neurust::tool::worker::WorkerResponse, String> {
        let timeout_ms = request.capabilities.timeout_ms;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        if id == 0 || id == u64::MAX {
            return Err("user service request ID space exhausted".into());
        }
        let request = BrokerRequest {
            id,
            kind: BrokerRequestKind::ExecuteWorker {
                tool: tool.to_owned(),
                request: Box::new(request),
            },
        };
        request.validate()?;
        let timeout = std::time::Duration::from_millis(timeout_ms.saturating_add(60_000));
        match self.send(request, timeout).await? {
            BrokerResult::Worker(response) => Ok(response),
            _ => Err("user service returned a non-worker result for a worker request".into()),
        }
    }

    pub(crate) async fn checkpoint(
        &self,
        workspace_root: &std::path::Path,
        operation: zij_protocol::checkpoints::Operation,
    ) -> Result<serde_json::Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        if id == 0 || id == u64::MAX {
            return Err("user service request ID space exhausted".into());
        }
        let request = BrokerRequest {
            id,
            kind: BrokerRequestKind::Checkpoint {
                workspace_root: workspace_root.to_path_buf(),
                operation,
            },
        };
        request.validate()?;
        match self.send(request, std::time::Duration::from_secs(120)).await? {
            BrokerResult::Checkpoint(result) => Ok(result),
            _ => Err("user service returned the wrong result for a checkpoint request".into()),
        }
    }

    async fn send(
        &self,
        request: BrokerRequest,
        timeout: std::time::Duration,
    ) -> Result<BrokerResult, String> {
        let (response, receiver) = oneshot::channel();
        self.commands
            .send(PendingCommand { request, response })
            .await
            .map_err(|_| "per-user service helper is disconnected".to_string())?;
        tokio::time::timeout(timeout, receiver)
            .await
            .map_err(|_| "per-user service request timed out".to_string())?
            .map_err(|_| "per-user service disconnected before replying".to_string())?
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
    if length == 0 || length > MAX_BROKER_FRAME_BYTES {
        return Err("invalid user service response frame size".into());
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
    if bytes.is_empty() || bytes.len() > MAX_BROKER_FRAME_BYTES {
        return Err("user service request exceeds its frame size limit".into());
    }
    let length = u32::try_from(bytes.len()).map_err(|error| error.to_string())?;
    writer.write_all(&length.to_be_bytes()).await.map_err(|error| error.to_string())?;
    writer.write_all(&bytes).await.map_err(|error| error.to_string())?;
    Ok(())
}

impl BrokerRequest {
    pub fn validate(&self) -> Result<(), String> {
        if self.id == 0 {
            return Err("user service request ID must be nonzero".into());
        }
        match &self.kind {
            BrokerRequestKind::Credential(request) => request.validate(),
            BrokerRequestKind::ExecuteWorker { tool, request } => {
                if tool.is_empty() || tool.len() > 256 {
                    return Err("user worker tool name is empty or too long".into());
                }
                if request.protocol != neurust::tool::worker::PROTOCOL_VERSION
                    || request.execution_id.is_empty()
                    || request.execution_id.len() > 256
                    || request.fence_generation == 0
                    || request.session_id.is_empty()
                    || request.session_id.len() > 256
                    || request.call_id.is_empty()
                    || request.call_id.len() > 256
                    || request.tool.id.is_empty()
                    || request.tool.id.len() > 256
                    || request
                        .capabilities
                        .workspace_origin
                        .as_ref()
                        .is_none_or(|path| !path.is_absolute() || path.as_os_str().len() > 4096)
                {
                    return Err("user worker request identity or workspace is invalid".into());
                }
                if request.capabilities.timeout_ms == 0
                    || request.capabilities.output_bytes == 0
                    || request.capabilities.memory_bytes == 0
                    || request.capabilities.process_count == 0
                {
                    return Err("user worker request resource limits must be nonzero".into());
                }
                Ok(())
            }
            BrokerRequestKind::Checkpoint { workspace_root, .. } => {
                if !workspace_root.is_absolute() || workspace_root.as_os_str().len() > 4096 {
                    return Err("user checkpoint workspace path is invalid".into());
                }
                Ok(())
            }
        }
    }
}

impl CredentialRequest {
    fn validate(&self) -> Result<(), String> {
        if self.provider.is_empty() || self.provider.len() > 256 {
            return Err("credential broker provider ID is empty or too long".into());
        }
        if self.scope.as_os_str().is_empty() || self.scope.as_os_str().len() > 4096 {
            return Err("credential broker scope is empty or too long".into());
        }
        if let BrokerField::Header(name) = &self.field {
            zij_config::config_model::validate_provider_secret_header(name)?;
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
        if let Ok(BrokerResult::Credential(Some(secret))) = &self.result
            && secret.len() > MAX_BROKER_SECRET_BYTES
        {
            return Err("credential broker response exceeds its size limit".into());
        }
        if let Ok(BrokerResult::Worker(response)) = &self.result {
            if response.protocol != neurust::tool::worker::PROTOCOL_VERSION
                || response.execution_id.is_empty()
                || response.execution_id.len() > 256
                || response.fence_generation == 0
                || response.call_id.is_empty()
                || response.call_id.len() > 256
            {
                return Err("user worker response identity is invalid".into());
            }
            if let neurust::tool::worker::WorkerOutcome::Failed { message, .. } = &response.outcome
                && message.len() > 4096
            {
                return Err("user worker error exceeds its size limit".into());
            }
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
            result = UnixStream::connect(zij_config::paths::system_socket_path()) => result,
        };
        match connected {
            Ok(stream) => {
                if let Err(error) = credential_broker_session(stream).await {
                    tracing::warn!(target: "zij::credentials", %error, "credential broker disconnected");
                }
            }
            Err(error) => {
                tracing::debug!(target: "zij::credentials", %error, "system daemon unavailable to credential broker");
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
    use tokio::io::AsyncReadExt;
    #[cfg(target_os = "linux")]
    let executor = Arc::new(crate::worker_executor::LinuxSandboxExecutor::new());

    let request = zij_protocol::Request {
        protocol: zij_protocol::PROTOCOL_VERSION,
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
    zij_protocol::write_request(&mut stream, &request).await?;
    let response = zij_protocol::read_response(&mut stream).await?;
    if response.protocol != zij_protocol::PROTOCOL_VERSION || response.status != "ok" {
        return Err(response.data["error"]
            .as_str()
            .unwrap_or("system daemon refused credential broker registration")
            .to_owned());
    }

    loop {
        let mut length = [0_u8; 4];
        stream.read_exact(&mut length).await.map_err(|error| error.to_string())?;
        let length = u32::from_be_bytes(length) as usize;
        if length == 0 || length > crate::credential_broker::MAX_BROKER_FRAME_BYTES {
            return Err("invalid user service request frame size".into());
        }
        let mut bytes = vec![0; length];
        stream.read_exact(&mut bytes).await.map_err(|error| error.to_string())?;
        let request: crate::credential_broker::BrokerRequest =
            serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
        let id = request.id;
        let result = match request.validate() {
            Ok(()) => match request.kind {
                crate::credential_broker::BrokerRequestKind::Credential(request) => {
                    tokio::task::spawn_blocking(move || execute_credential_broker_request(request))
                        .await
                        .map_err(|error| format!("credential keyring operation failed: {error}"))?
                        .map(crate::credential_broker::BrokerResult::Credential)
                }
                crate::credential_broker::BrokerRequestKind::ExecuteWorker { tool, request } => {
                    #[cfg(target_os = "linux")]
                    {
                        executor
                            .execute_user_worker_request(&tool, *request)
                            .await
                            .map(crate::credential_broker::BrokerResult::Worker)
                    }
                    #[cfg(not(target_os = "linux"))]
                    {
                        let _ = (tool, request);
                        Err("user-owned system-daemon workers are unavailable on this platform"
                            .into())
                    }
                }
                crate::credential_broker::BrokerRequestKind::Checkpoint {
                    workspace_root,
                    operation,
                } => {
                    #[cfg(target_os = "linux")]
                    {
                        match crate::worker_executor::LinuxSandboxExecutor::validate_user_workspace(
                            &workspace_root,
                        ) {
                            Ok(canonical) if canonical == workspace_root => executor
                                .run_checkpoint(&workspace_root, operation)
                                .await
                                .map(crate::credential_broker::BrokerResult::Checkpoint),
                            Ok(_) => {
                                Err("user checkpoint workspace changed after daemon admission"
                                    .into())
                            }
                            Err(error) => Err(error),
                        }
                    }
                    #[cfg(not(target_os = "linux"))]
                    {
                        let _ = (workspace_root, operation);
                        Err("user-owned system-daemon checkpoints are unavailable on this platform"
                            .into())
                    }
                }
            },
            Err(error) => Err(error),
        };
        let response = crate::credential_broker::BrokerResponse { id, result };
        crate::credential_broker::write_frame(&mut stream, &response).await?;
    }
}

#[cfg(unix)]
fn execute_credential_broker_request(
    request: crate::credential_broker::CredentialRequest,
) -> Result<Option<String>, String> {
    use crate::credential_broker::{BrokerField, BrokerOperation};
    use zij_config::credential_store::{Keyring, SecretField};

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
            kind: BrokerRequestKind::Credential(CredentialRequest {
                operation,
                provider: "provider-a".into(),
                scope: PathBuf::from("/workspace/config.toml"),
                field: BrokerField::Header("X-Api-Key".into()),
                secret,
            }),
        }
    }

    fn worker_request() -> neurust::tool::worker::WorkerRequest {
        use neurust::tool::worker::{
            CapabilityManifest, DefaultResourceLimits, PROTOCOL_VERSION, WorkerRequest, WorkerSpec,
            WorkspaceAccess,
        };

        WorkerRequest {
            protocol: PROTOCOL_VERSION,
            execution_id: "exec-user-helper".into(),
            fence_generation: 7,
            session_id: "ses-user-helper".into(),
            call_id: "call-user-helper".into(),
            tool: WorkerSpec::new(
                zij_tools::worker::WRITE,
                serde_json::Value::Null,
                WorkspaceAccess::ReadWrite,
                DefaultResourceLimits {
                    memory_bytes: 16 * 1024 * 1024,
                    process_count: 1,
                    output_bytes: 4096,
                },
                1000,
                1000,
            ),
            input: serde_json::json!({"path":"note.txt","content":"owned by user"}),
            policy_generation: 3,
            capabilities: CapabilityManifest {
                workspace: WorkspaceAccess::ReadWrite,
                sandbox_mode: neurust::permission::SandboxMode::Secure,
                network_scope: None,
                workspace_origin: Some(PathBuf::from("/workspace")),
                external_workspace_roots: Vec::new(),
                sensitive_read_paths: Vec::new(),
                allow_hardlink_writes: false,
                egress: Vec::new(),
                timeout_ms: 1000,
                memory_bytes: 16 * 1024 * 1024,
                process_count: 1,
                output_bytes: 4096,
            },
        }
    }

    #[test]
    fn handshake_does_not_accept_identity_claims() {
        let error = serde_json::from_str::<BrokerHandshake>(
            r#"{"protocol":2,"uid":1000,"home":"/home/user"}"#,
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
        if let BrokerRequestKind::Credential(credentials) = &mut invalid_header.kind {
            credentials.field = BrokerField::Header("Bad Header".into());
        }
        assert!(invalid_header.validate().is_err());

        let oversized =
            request(BrokerOperation::Set, Some("x".repeat(MAX_BROKER_SECRET_BYTES + 1)));
        assert!(oversized.validate().is_err());
    }

    #[test]
    fn checkpoint_requests_require_an_absolute_workspace_path() {
        let request = BrokerRequest {
            id: 1,
            kind: BrokerRequestKind::Checkpoint {
                workspace_root: PathBuf::from("relative/project"),
                operation: zij_protocol::checkpoints::Operation::List {
                    approvals: Default::default(),
                },
            },
        };
        assert!(request.validate().is_err());
    }

    #[test]
    fn broker_response_bounds_secret_and_error_payloads() {
        let oversized_secret = BrokerResponse {
            id: 1,
            result: Ok(BrokerResult::Credential(Some("x".repeat(MAX_BROKER_SECRET_BYTES + 1)))),
        };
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
        assert!(matches!(
            request.kind,
            BrokerRequestKind::Credential(CredentialRequest {
                operation: BrokerOperation::Get,
                ..
            })
        ));

        let response = serde_json::to_vec(&BrokerResponse {
            id: request.id,
            result: Ok(BrokerResult::Credential(Some("transient-secret".into()))),
        })
        .unwrap();
        helper_stream.write_all(&(response.len() as u32).to_be_bytes()).await.unwrap();
        helper_stream.write_all(&response).await.unwrap();
        assert_eq!(call.await.unwrap().unwrap(), Some("transient-secret".into()));
    }

    #[tokio::test]
    async fn broker_client_correlates_user_worker_request_and_response() {
        let (client, commands, stopped) = BrokerClient::channel();
        let (daemon_stream, mut helper_stream) = tokio::io::duplex(128 * 1024);
        tokio::spawn(serve(daemon_stream, commands, stopped));

        let call_client = Arc::clone(&client);
        let request = worker_request();
        BrokerRequest {
            id: 1,
            kind: BrokerRequestKind::ExecuteWorker {
                tool: "write".into(),
                request: Box::new(request.clone()),
            },
        }
        .validate()
        .expect("worker fixture passes broker validation");
        let call = tokio::spawn(async move { call_client.execute_worker("write", request).await });

        let mut length = [0_u8; 4];
        helper_stream.read_exact(&mut length).await.unwrap();
        let length = u32::from_be_bytes(length) as usize;
        let mut bytes = vec![0; length];
        helper_stream.read_exact(&mut bytes).await.unwrap();
        let request: BrokerRequest = serde_json::from_slice(&bytes).unwrap();
        let id = request.id;
        let BrokerRequestKind::ExecuteWorker { tool, request } = request.kind else {
            panic!("expected worker execution request");
        };
        assert_eq!(tool, "write");
        assert_eq!(request.execution_id, "exec-user-helper");

        let response = neurust::tool::worker::WorkerResponse {
            protocol: neurust::tool::worker::PROTOCOL_VERSION,
            execution_id: request.execution_id.clone(),
            fence_generation: request.fence_generation,
            call_id: request.call_id.clone(),
            outcome: neurust::tool::worker::WorkerOutcome::Completed {
                output: neurust::tool::ToolOutput::default(),
            },
        };
        let response =
            serde_json::to_vec(&BrokerResponse { id, result: Ok(BrokerResult::Worker(response)) })
                .unwrap();
        helper_stream.write_all(&(response.len() as u32).to_be_bytes()).await.unwrap();
        helper_stream.write_all(&response).await.unwrap();

        let response = call.await.unwrap().unwrap();
        assert_eq!(response.execution_id, "exec-user-helper");
    }

    #[tokio::test]
    async fn broker_client_correlates_checkpoint_request_and_response() {
        let (client, commands, stopped) = BrokerClient::channel();
        let (daemon_stream, mut helper_stream) = tokio::io::duplex(128 * 1024);
        tokio::spawn(serve(daemon_stream, commands, stopped));

        let workspace = tempfile::tempdir().unwrap();
        let workspace_path = workspace.path().to_path_buf();
        let call_client = Arc::clone(&client);
        let call = tokio::spawn(async move {
            call_client
                .checkpoint(
                    &workspace_path,
                    zij_protocol::checkpoints::Operation::List { approvals: Default::default() },
                )
                .await
        });

        let mut length = [0_u8; 4];
        helper_stream.read_exact(&mut length).await.unwrap();
        let length = u32::from_be_bytes(length) as usize;
        let mut bytes = vec![0; length];
        helper_stream.read_exact(&mut bytes).await.unwrap();
        let request: BrokerRequest = serde_json::from_slice(&bytes).unwrap();
        let id = request.id;
        assert!(matches!(request.kind, BrokerRequestKind::Checkpoint { .. }));

        let response = serde_json::to_vec(&BrokerResponse {
            id,
            result: Ok(BrokerResult::Checkpoint(serde_json::json!({"checkpoints":[]}))),
        })
        .unwrap();
        helper_stream.write_all(&(response.len() as u32).to_be_bytes()).await.unwrap();
        helper_stream.write_all(&response).await.unwrap();

        assert_eq!(call.await.unwrap().unwrap(), serde_json::json!({"checkpoints":[]}));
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
