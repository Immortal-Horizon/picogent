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
}

impl fmt::Display for RpcError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transport(error) => error.fmt(formatter),
            Self::Rejected { status, message } => write!(formatter, "{message} ({status})"),
            Self::Stream(message) => formatter.write_str(message),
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

    /// Reloads the selected workspace using a host-provided config snapshot.
    pub async fn reload(
        &self,
        mode: &str,
        client_config: Option<serde_json::Value>,
    ) -> Result<serde_json::Value, RpcError> {
        self.call(
            "workspace.reload",
            Some(mode),
            None,
            None,
            serde_json::Value::Null,
            client_config,
        )
        .await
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

    /// Starts a headless run and forwards its streamed daemon responses.
    ///
    /// The caller supplies stable session and submission IDs before invoking
    /// this method. Retries reuse the exact request and configuration snapshot,
    /// allowing the daemon to deduplicate a response lost in transit.
    pub async fn run_stream<F>(
        &self,
        mode: &str,
        run: &protocol::RunRequest,
        client_config: Option<serde_json::Value>,
        mut on_response: F,
    ) -> Result<(), RpcError>
    where
        F: FnMut(&protocol::Response) -> bool,
    {
        let data = serde_json::to_value(run).map_err(|error| RpcError::Rejected {
            status: "invalid_request".to_owned(),
            message: error.to_string(),
        })?;
        let request = request(
            "session.run",
            Some(&self.workspace),
            Some(mode),
            None,
            None,
            data,
            client_config,
        );
        let mut last_error = None;
        let mut started_seen = false;
        let mut last_event_sequence = None;
        for attempt in 0..3 {
            let mut filtered_response = |response: &protocol::Response| {
                match response.status.as_str() {
                    "started" if started_seen => return true,
                    "started" => started_seen = true,
                    "event" => {
                        if let Some(sequence) =
                            response.data.get("seq").and_then(serde_json::Value::as_i64)
                        {
                            if last_event_sequence.is_some_and(|last| sequence <= last) {
                                return true;
                            }
                            last_event_sequence = Some(sequence);
                        }
                    }
                    _ => {}
                }
                on_response(response)
            };
            match self.ipc.stream_request(&request, &mut filtered_response).await {
                Ok(()) => return Ok(()),
                Err(error @ (IpcError::Unavailable(_) | IpcError::Transport(_))) => {
                    last_error = Some(error);
                }
                Err(error) => return Err(RpcError::Transport(error)),
            }
            if attempt < 2 {
                tokio::time::sleep(std::time::Duration::from_millis(100 * (attempt + 1))).await;
            }
        }
        Err(RpcError::Transport(last_error.expect("failed run attempt records its error")))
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
        let response = self.call_raw(operation, mode, session, limit, data, client_config).await?;
        Ok(self.validate_response(response)?.data)
    }

    async fn call_raw(
        &self,
        operation: &str,
        mode: Option<&str>,
        session: Option<&str>,
        limit: Option<usize>,
        data: serde_json::Value,
        client_config: Option<serde_json::Value>,
    ) -> Result<protocol::Response, RpcError> {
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
        Ok(response)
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
        if response.status != "ok" {
            return Err(response_error(response, "daemon rejected the request"));
        }
        Ok(response)
    }
}

fn response_error(response: protocol::Response, fallback: &str) -> RpcError {
    let message = response
        .data
        .get("error")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(fallback)
        .to_owned();
    RpcError::Rejected { status: response.status, message }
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

    /// Reads the latest durable event cursor for this session.
    pub async fn cursor(&self) -> Result<i64, RpcError> {
        let value = self.call("session.cursor", None, serde_json::Value::Null, None).await?;
        value.get("cursor").and_then(serde_json::Value::as_i64).ok_or_else(|| RpcError::Rejected {
            status: "invalid_response".to_owned(),
            message: "daemon returned an invalid session cursor".to_owned(),
        })
    }

    /// Reads durable session events after `after` for replay or recovery.
    pub async fn replay(&self, after: i64) -> Result<serde_json::Value, RpcError> {
        let request = replay_request(self.workspace.workspace(), &self.mode, &self.session, after);
        let response = self.workspace.ipc.request(&request).await?;
        Ok(self.workspace.validate_response(response)?.data)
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

    /// Replies to a permission prompt. Returns false when another attached
    /// client already answered it.
    pub async fn reply_permission(
        &self,
        id: &str,
        reply: &str,
        client_config: Option<serde_json::Value>,
    ) -> Result<bool, RpcError> {
        self.call_raceable(
            "permission.reply",
            serde_json::json!({"id": id, "reply": reply}),
            client_config,
        )
        .await
    }

    /// Answers a question. Returns false when another attached client already
    /// answered it.
    pub async fn answer_interaction(
        &self,
        id: &str,
        outcome: protocol::InteractionAnswer,
        client_config: Option<serde_json::Value>,
    ) -> Result<bool, RpcError> {
        self.call_raceable(
            "interaction.answer",
            serde_json::json!({"id": id, "outcome": outcome}),
            client_config,
        )
        .await
    }

    async fn call_raceable(
        &self,
        operation: &str,
        data: serde_json::Value,
        client_config: Option<serde_json::Value>,
    ) -> Result<bool, RpcError> {
        let response = self
            .workspace
            .call_raw(operation, Some(&self.mode), Some(&self.session), None, data, client_config)
            .await?;
        match response.status.as_str() {
            "ok" => Ok(true),
            "stale" => Ok(false),
            _ => Err(response_error(response, "daemon rejected the interaction reply")),
        }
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

fn replay_request(workspace: &str, mode: &str, session: &str, after: i64) -> protocol::Request {
    let mut request = request(
        "session.replay",
        Some(workspace),
        Some(mode),
        Some(session),
        None,
        serde_json::Value::Null,
        None,
    );
    request.after = Some(after);
    request
}

#[cfg(test)]
mod tests {
    use super::{replay_request, request};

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

    #[test]
    fn replay_request_binds_workspace_session_and_cursor() {
        let value = replay_request("/work/project", "deny", "ses_123", 42);

        assert_eq!(value.operation, "session.replay");
        assert_eq!(value.workspace.as_deref(), Some("/work/project"));
        assert_eq!(value.mode.as_deref(), Some("deny"));
        assert_eq!(value.session.as_deref(), Some("ses_123"));
        assert_eq!(value.after, Some(42));
    }
}

#[cfg(all(test, unix))]
mod interaction_tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};
    use tokio::net::UnixListener;

    #[tokio::test]
    async fn stale_interaction_replies_are_reported_as_lost_races() {
        let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let directory = std::env::temp_dir().join(format!("picogent-rpc-race-{unique}"));
        std::fs::create_dir(&directory).unwrap();
        let endpoint = directory.join("daemon.sock");
        let listener = UnixListener::bind(&endpoint).unwrap();
        let server = tokio::spawn(async move {
            for expected in ["permission.reply", "interaction.answer"] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let request = protocol::read_request(&mut stream).await.unwrap();
                assert_eq!(request.operation, expected);
                protocol::write_response(
                    &mut stream,
                    &protocol::Response {
                        protocol: protocol::PROTOCOL_VERSION,
                        status: "stale".to_owned(),
                        version: "test".to_owned(),
                        pid: 1,
                        data: serde_json::json!({"accepted": false}),
                    },
                )
                .await
                .unwrap();
            }
        });

        let client = WorkspaceRpcClient::new(
            "/workspace/project",
            Arc::new(IpcClient::new(endpoint, None, protocol::DaemonEndpointPolicy::PerUser)),
        )
        .attach_session("terminal", "ses_test");
        assert!(!client.reply_permission("perm-1", "reject", None).await.unwrap());
        assert!(
            !client
                .answer_interaction("question-1", protocol::InteractionAnswer::Cancelled, None)
                .await
                .unwrap()
        );

        server.await.unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn headless_run_retry_reuses_submission_identity_and_config_snapshot() {
        let directory = tempfile::tempdir().unwrap();
        let endpoint = directory.path().join("daemon.sock");
        let listener = UnixListener::bind(&endpoint).unwrap();
        let server = tokio::spawn(async move {
            let (mut first_stream, _) = listener.accept().await.unwrap();
            let first = protocol::read_request(&mut first_stream).await.unwrap();
            assert_eq!(first.operation, "session.run");
            protocol::write_response(
                &mut first_stream,
                &protocol::Response {
                    protocol: protocol::PROTOCOL_VERSION,
                    status: "started".to_owned(),
                    version: "test".to_owned(),
                    pid: 1,
                    data: serde_json::json!({"session_id": "ses_stable"}),
                },
            )
            .await
            .unwrap();
            protocol::write_response(
                &mut first_stream,
                &protocol::Response {
                    protocol: protocol::PROTOCOL_VERSION,
                    status: "event".to_owned(),
                    version: "test".to_owned(),
                    pid: 1,
                    data: serde_json::json!({"seq": 1, "type": "text.delta"}),
                },
            )
            .await
            .unwrap();
            drop(first_stream);

            let (mut second, _) = listener.accept().await.unwrap();
            let retry = protocol::read_request(&mut second).await.unwrap();
            assert_eq!(retry.operation, "session.run");
            assert_eq!(retry.data["submission_id"], "sub_stable");
            assert_eq!(retry.data["new_session_id"], "ses_stable");
            assert_eq!(retry.client_config.unwrap()["marker"], "same-snapshot");
            for (status, data) in [
                ("started", serde_json::json!({"session_id": "ses_stable"})),
                ("event", serde_json::json!({"seq": 1, "type": "text.delta"})),
                ("event", serde_json::json!({"seq": 2, "type": "text.delta"})),
                ("finished", serde_json::json!({"session_id": "ses_stable"})),
            ] {
                protocol::write_response(
                    &mut second,
                    &protocol::Response {
                        protocol: protocol::PROTOCOL_VERSION,
                        status: status.to_owned(),
                        version: "test".to_owned(),
                        pid: 1,
                        data,
                    },
                )
                .await
                .unwrap();
            }
        });

        let client = WorkspaceRpcClient::new(
            "/workspace/project",
            Arc::new(IpcClient::new(endpoint, None, protocol::DaemonEndpointPolicy::PerUser)),
        );
        let run = protocol::RunRequest {
            text: "run once".to_owned(),
            session: None,
            continue_last: false,
            model: None,
            agent: None,
            new_session_id: Some("ses_stable".to_owned()),
            submission_id: Some("sub_stable".to_owned()),
        };
        let mut responses = Vec::new();
        client
            .run_stream(
                "auto",
                &run,
                Some(serde_json::json!({"marker": "same-snapshot"})),
                |response| {
                    responses.push((response.status.clone(), response.data["seq"].as_i64()));
                    response.status != "finished"
                },
            )
            .await
            .unwrap();
        assert_eq!(
            responses,
            vec![
                ("started".to_owned(), None),
                ("event".to_owned(), Some(1)),
                ("event".to_owned(), Some(2)),
                ("finished".to_owned(), None)
            ]
        );
        server.await.unwrap();
    }
}
