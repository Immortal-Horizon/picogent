//! Engine-independent workspace and session RPC handles.
//!
//! These handles deliberately accept an [`IpcClient`] and any validated
//! client configuration snapshot from their host. They never discover config
//! files or launch a Picogent daemon, so embedding applications can use the
//! typed IPC surface without depending on the agent engine.

use crate::{IpcClient, IpcError, protocol};
use std::fmt;
use std::sync::Arc;

/// A daemon operation failed before or after the request reached the server.
#[derive(Debug)]
pub enum RpcError {
    /// The local transport could not send or receive the request.
    Transport(IpcError),
    /// The selected daemon rejected the operation.
    Rejected { status: String, message: String },
    /// A streamed operation ended with an application-level stream error.
    Stream(String),
    /// The daemon responded using a different protocol version.
    IncompatibleProtocol { server: u16, client: u16 },
}

impl fmt::Display for RpcError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transport(error) => error.fmt(formatter),
            Self::Rejected { status, message } => write!(formatter, "{message} ({status})"),
            Self::Stream(message) => formatter.write_str(message),
            Self::IncompatibleProtocol { server, client } => write!(
                formatter,
                "daemon protocol mismatch (server protocol {server}, client protocol {client})"
            ),
        }
    }
}

impl std::error::Error for RpcError {}

impl From<IpcError> for RpcError {
    fn from(error: IpcError) -> Self {
        Self::Transport(error)
    }
}

/// Engine-independent operations scoped to one canonical workspace identity.
#[derive(Clone, Debug)]
pub struct WorkspaceRpcClient {
    workspace: String,
    ipc: Arc<IpcClient>,
}

impl WorkspaceRpcClient {
    /// Creates a handle using a host-configured IPC client.
    #[must_use]
    pub fn new(workspace: impl Into<String>, ipc: Arc<IpcClient>) -> Self {
        Self { workspace: workspace.into(), ipc }
    }

    /// Returns the workspace identity sent with workspace-scoped operations.
    pub fn workspace(&self) -> &str {
        &self.workspace
    }

    /// Returns a health response from this handle's selected daemon.
    pub async fn health(&self) -> Result<protocol::Response, RpcError> {
        let response = self
            .ipc
            .request(&request("health", None, None, None, None, serde_json::Value::Null, None))
            .await?;
        self.validate_response(response)
    }

    /// Creates a session and returns stable, engine-independent metadata.
    pub async fn create_session(
        &self,
        mode: &str,
        options: protocol::CreateSessionRequest,
        client_config: Option<serde_json::Value>,
    ) -> Result<protocol::SessionSummary, RpcError> {
        let data = serde_json::to_value(options).map_err(|error| RpcError::Rejected {
            status: "invalid_request".to_owned(),
            message: error.to_string(),
        })?;
        let value =
            self.call("session.create", Some(mode), None, None, data, client_config).await?;
        serde_json::from_value(value).map_err(|error| RpcError::Rejected {
            status: "invalid_response".to_owned(),
            message: format!("daemon returned an invalid created session: {error}"),
        })
    }

    /// Submits a prompt to an existing session.
    pub async fn submit_prompt(
        &self,
        mode: &str,
        session: &str,
        prompt: protocol::SessionPromptRequest,
        client_config: Option<serde_json::Value>,
    ) -> Result<serde_json::Value, RpcError> {
        let data = serde_json::to_value(prompt).map_err(|error| RpcError::Rejected {
            status: "invalid_request".to_owned(),
            message: error.to_string(),
        })?;
        self.call("session.prompt", Some(mode), Some(session), None, data, client_config).await
    }

    /// Reads a page of sessions using the wire contract's `sessions.list` operation.
    pub async fn sessions_page(
        &self,
        mode: &str,
        limit: usize,
        offset: usize,
        client_config: Option<serde_json::Value>,
    ) -> Result<Vec<protocol::SessionSummary>, RpcError> {
        let value = self
            .call(
                "sessions.list",
                Some(mode),
                None,
                Some(limit),
                serde_json::json!({"offset": offset}),
                client_config,
            )
            .await?;
        serde_json::from_value(value).map_err(|error| RpcError::Rejected {
            status: "invalid_response".to_owned(),
            message: format!("daemon returned an invalid session list: {error}"),
        })
    }

    /// Calls a workspace-scoped operation for host-specific protocol extensions.
    ///
    /// The built-in methods above should be preferred for common operations.
    pub async fn call(
        &self,
        operation: &str,
        mode: Option<&str>,
        session: Option<&str>,
        limit: Option<usize>,
        data: serde_json::Value,
        client_config: Option<serde_json::Value>,
    ) -> Result<serde_json::Value, RpcError> {
        let response = self
            .ipc
            .request(&request(
                operation,
                Some(&self.workspace),
                mode,
                session,
                limit,
                data,
                client_config,
            ))
            .await?;
        Ok(self.validate_response(response)?.data)
    }

    /// Attaches a handle to an existing session without a daemon round trip.
    #[must_use]
    pub fn attach_session(
        &self,
        mode: impl Into<String>,
        session: impl Into<String>,
    ) -> SessionRpcClient {
        SessionRpcClient { workspace: self.clone(), mode: mode.into(), session: session.into() }
    }

    fn validate_response(
        &self,
        response: protocol::Response,
    ) -> Result<protocol::Response, RpcError> {
        if response.protocol != protocol::PROTOCOL_VERSION {
            return Err(RpcError::IncompatibleProtocol {
                server: response.protocol,
                client: protocol::PROTOCOL_VERSION,
            });
        }
        if response.status != "ok" {
            let message = response
                .data
                .get("error")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("daemon rejected the request")
                .to_owned();
            return Err(RpcError::Rejected { status: response.status, message });
        }
        Ok(response)
    }
}

/// Engine-independent handle to one session within a workspace.
#[derive(Clone, Debug)]
pub struct SessionRpcClient {
    workspace: WorkspaceRpcClient,
    mode: String,
    session: String,
}

impl SessionRpcClient {
    pub fn id(&self) -> &str {
        &self.session
    }

    pub fn workspace(&self) -> &str {
        self.workspace.workspace()
    }

    /// Reads session metadata and a bounded recent message history.
    pub async fn read(
        &self,
        client_config: Option<serde_json::Value>,
    ) -> Result<serde_json::Value, RpcError> {
        self.call("session.read", None, serde_json::Value::Null, client_config).await
    }

    /// Reads one oldest-first page of the durable transcript.
    pub async fn transcript_page(
        &self,
        offset: usize,
        limit: usize,
        client_config: Option<serde_json::Value>,
    ) -> Result<serde_json::Value, RpcError> {
        self.call(
            "session.transcript",
            Some(limit),
            serde_json::json!({"offset": offset}),
            client_config,
        )
        .await
    }

    /// Submits a prompt using this session's fixed workspace and permission mode.
    pub async fn submit(
        &self,
        prompt: protocol::SessionPromptRequest,
        client_config: Option<serde_json::Value>,
    ) -> Result<serde_json::Value, RpcError> {
        self.workspace.submit_prompt(&self.mode, &self.session, prompt, client_config).await
    }

    /// Changes the durable permission mode for future turns in this session.
    pub async fn set_permission_mode(
        &mut self,
        mode: impl Into<String>,
        client_config: Option<serde_json::Value>,
    ) -> Result<(), RpcError> {
        let mode = mode.into();
        self.call(
            "session.permission_mode.set",
            None,
            serde_json::json!({"permission_mode": mode}),
            client_config,
        )
        .await?;
        self.mode = mode;
        Ok(())
    }

    /// Interrupts active work in this session.
    pub async fn interrupt(
        &self,
        client_config: Option<serde_json::Value>,
    ) -> Result<(), RpcError> {
        self.call("session.interrupt", None, serde_json::Value::Null, client_config)
            .await
            .map(|_| ())
    }

    /// Stops current session resources while preserving the transcript.
    pub async fn close(&self, client_config: Option<serde_json::Value>) -> Result<(), RpcError> {
        self.call("session.close", None, serde_json::Value::Null, client_config).await.map(|_| ())
    }

    /// Renames this session.
    pub async fn rename(
        &self,
        title: &str,
        client_config: Option<serde_json::Value>,
    ) -> Result<(), RpcError> {
        self.call(
            "session.mutate",
            None,
            serde_json::json!({"action": "rename", "value": {"title": title}}),
            client_config,
        )
        .await
        .map(|_| ())
    }

    /// Deletes this session and its durable transcript.
    pub async fn delete(&self, client_config: Option<serde_json::Value>) -> Result<(), RpcError> {
        self.call("session.mutate", None, serde_json::json!({"action": "delete"}), client_config)
            .await
            .map(|_| ())
    }

    async fn call(
        &self,
        operation: &str,
        limit: Option<usize>,
        data: serde_json::Value,
        client_config: Option<serde_json::Value>,
    ) -> Result<serde_json::Value, RpcError> {
        self.workspace
            .call(operation, Some(&self.mode), Some(&self.session), limit, data, client_config)
            .await
    }

    /// Follows replay and live events from a durable event cursor.
    pub async fn follow<F>(&self, after: i64, on_update: F) -> Result<i64, RpcError>
    where
        F: FnMut(&str, &serde_json::Value) -> bool,
    {
        self.workspace
            .ipc
            .follow(&self.workspace.workspace, &self.mode, &self.session, after, on_update)
            .await
            .map_err(RpcError::Stream)
    }
}

fn request(
    operation: &str,
    workspace: Option<&str>,
    mode: Option<&str>,
    session: Option<&str>,
    limit: Option<usize>,
    data: serde_json::Value,
    client_config: Option<serde_json::Value>,
) -> protocol::Request {
    protocol::Request {
        protocol: protocol::PROTOCOL_VERSION,
        operation: operation.to_owned(),
        workspace: workspace.map(str::to_owned),
        mode: mode.map(str::to_owned),
        limit,
        session: session.map(str::to_owned),
        after: None,
        data,
        client_config,
        client_configs: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::request;

    #[test]
    fn request_keeps_workspace_session_and_host_config_separate() {
        let value = request(
            "session.prompt",
            Some("/work/project"),
            Some("deny"),
            Some("ses_123"),
            None,
            serde_json::json!({"input": {"id": "sub_123"}, "queue": true}),
            Some(serde_json::json!({"providers": []})),
        );
        assert_eq!(value.workspace.as_deref(), Some("/work/project"));
        assert_eq!(value.session.as_deref(), Some("ses_123"));
        assert_eq!(value.mode.as_deref(), Some("deny"));
        assert_eq!(value.data["input"]["id"], "sub_123");
        assert_eq!(value.client_config.unwrap()["providers"], serde_json::json!([]));
    }
}
