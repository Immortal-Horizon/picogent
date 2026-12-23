//! ACP's adapter over the engine-independent daemon client API.

use picogent_client::{IpcClient, WorkspaceRpcClient};
use serde_json::Value;
use std::path::Path;
use std::sync::Arc;

pub type ConfigSnapshotProvider =
    Arc<dyn Fn(&Path) -> Result<Option<Value>, String> + Send + Sync + 'static>;

#[derive(Clone)]
pub(super) struct WorkspaceClient {
    rpc: WorkspaceRpcClient,
    snapshots: ConfigSnapshotProvider,
}

impl WorkspaceClient {
    pub(super) fn new(
        workspace: impl Into<String>,
        ipc: Arc<IpcClient>,
        snapshots: ConfigSnapshotProvider,
    ) -> Self {
        Self { rpc: WorkspaceRpcClient::new(workspace, ipc), snapshots }
    }

    fn snapshot(&self) -> Result<Option<Value>, String> {
        (self.snapshots)(Path::new(self.rpc.workspace()))
    }

    pub(super) async fn reload(&self) -> Result<(), String> {
        self.rpc
            .call("workspace.reload", Some("terminal"), None, None, Value::Null, self.snapshot()?)
            .await
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    pub(super) async fn sessions_page(
        &self,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<picogent_client::protocol::SessionSummary>, String> {
        self.rpc
            .sessions_page("terminal", limit, offset, self.snapshot()?)
            .await
            .map_err(|error| error.to_string())
    }

    pub(super) async fn create_session(
        &self,
    ) -> Result<picogent_client::protocol::SessionSummary, String> {
        self.rpc
            .create_session(
                "terminal",
                picogent_client::protocol::CreateSessionRequest {
                    permission_mode: Some("terminal".to_owned()),
                    ..Default::default()
                },
                self.snapshot()?,
            )
            .await
            .map_err(|error| error.to_string())
    }

    pub(super) fn attach_session(
        &self,
        session: impl Into<String>,
        mode: impl Into<String>,
    ) -> SessionClient {
        SessionClient { workspace: self.clone(), session: session.into(), mode: mode.into() }
    }
}

#[derive(Clone)]
pub(super) struct SessionClient {
    workspace: WorkspaceClient,
    session: String,
    mode: String,
}

impl SessionClient {
    pub(super) async fn delete(&self) -> Result<(), String> {
        self.call("session.mutate", serde_json::json!({"action": "delete"})).await.map(|_| ())
    }

    pub(super) async fn close(&self) -> Result<(), String> {
        self.call("session.close", Value::Null).await.map(|_| ())
    }

    pub(super) async fn transcript(&self, limit: usize) -> Result<Value, String> {
        let snapshot = self.workspace.snapshot()?;
        let page = self
            .workspace
            .rpc
            .attach_session(self.mode.clone(), self.session.clone())
            .transcript_page(0, limit, snapshot)
            .await
            .map_err(|error| error.to_string())?;
        Ok(page)
    }

    pub(super) async fn rename(&self, title: &str) -> Result<String, String> {
        let value = self
            .call(
                "session.mutate",
                serde_json::json!({"action": "rename", "value": {"title": title}}),
            )
            .await?;
        Ok(value.get("title").and_then(Value::as_str).unwrap_or(title).to_owned())
    }

    pub(super) async fn set_mode(&mut self, mode: &str) -> Result<(), String> {
        let mut client = self.workspace.rpc.attach_session(self.mode.clone(), self.session.clone());
        client
            .set_permission_mode(mode, self.workspace.snapshot()?)
            .await
            .map_err(|error| error.to_string())?;
        self.mode = mode.to_owned();
        Ok(())
    }

    pub(super) async fn interrupt(&self) -> Result<(), String> {
        self.workspace
            .rpc
            .attach_session(self.mode.clone(), self.session.clone())
            .interrupt(self.workspace.snapshot()?)
            .await
            .map_err(|error| error.to_string())
    }

    pub(super) async fn prompt(&self, input: Value) -> Result<(), String> {
        self.workspace
            .rpc
            .attach_session(self.mode.clone(), self.session.clone())
            .submit(
                picogent_client::protocol::SessionPromptRequest { input, queue: false },
                self.workspace.snapshot()?,
            )
            .await
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    pub(super) async fn cursor(&self) -> Result<i64, String> {
        let value = self
            .workspace
            .rpc
            .call(
                "session.cursor",
                Some(&self.mode),
                Some(&self.session),
                None,
                Value::Null,
                self.workspace.snapshot()?,
            )
            .await
            .map_err(|error| error.to_string())?;
        value
            .get("cursor")
            .and_then(Value::as_i64)
            .ok_or_else(|| "daemon returned an invalid session cursor".to_owned())
    }

    pub(super) async fn follow<F>(&self, after: i64, on_update: F) -> Result<i64, String>
    where
        F: FnMut(&str, &Value) -> bool,
    {
        self.workspace
            .rpc
            .attach_session(self.mode.clone(), self.session.clone())
            .follow(after, on_update)
            .await
            .map_err(|error| error.to_string())
    }

    pub(super) async fn reply_permission(&self, id: &str, reply: &str) -> Result<bool, String> {
        self.workspace
            .rpc
            .attach_session(self.mode.clone(), self.session.clone())
            .reply_permission(id, reply, self.workspace.snapshot()?)
            .await
            .map_err(|error| error.to_string())
    }

    pub(super) async fn answer_interaction(
        &self,
        id: &str,
        outcome: Value,
    ) -> Result<bool, String> {
        let outcome =
            serde_json::from_value::<picogent_client::protocol::InteractionAnswer>(outcome)
                .map_err(|error| format!("invalid interaction answer: {error}"))?;
        self.workspace
            .rpc
            .attach_session(self.mode.clone(), self.session.clone())
            .answer_interaction(id, outcome, self.workspace.snapshot()?)
            .await
            .map_err(|error| error.to_string())
    }

    async fn call(&self, operation: &str, data: Value) -> Result<Value, String> {
        self.workspace
            .rpc
            .call(
                operation,
                Some(&self.mode),
                Some(&self.session),
                None,
                data,
                self.workspace.snapshot()?,
            )
            .await
            .map_err(|error| error.to_string())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use picogent_client::protocol::{self, Response};
    use tokio::net::UnixListener;

    #[tokio::test]
    async fn workspace_reload_forwards_the_host_snapshot_over_typed_rpc() {
        let directory = tempfile::tempdir().expect("temporary socket directory");
        let endpoint = directory.path().join("daemon.sock");
        let listener = UnixListener::bind(&endpoint).expect("bind test daemon");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept client");
            let request = protocol::read_request(&mut stream).await.expect("read request");
            assert_eq!(request.operation, "workspace.reload");
            assert_eq!(request.workspace.as_deref(), Some("/workspace/project"));
            assert_eq!(request.client_config.unwrap()["marker"], "host-snapshot");
            protocol::write_response(
                &mut stream,
                &Response {
                    protocol: protocol::PROTOCOL_VERSION,
                    status: "ok".to_owned(),
                    version: "test".to_owned(),
                    pid: 1,
                    data: serde_json::Value::Null,
                },
            )
            .await
            .expect("write response");
        });

        let client = WorkspaceClient::new(
            "/workspace/project",
            Arc::new(IpcClient::new(endpoint, None, protocol::DaemonEndpointPolicy::PerUser)),
            Arc::new(|_| Ok(Some(serde_json::json!({"marker": "host-snapshot"})))),
        );
        client.reload().await.expect("reload workspace");
        server.await.expect("daemon task");
    }
}
