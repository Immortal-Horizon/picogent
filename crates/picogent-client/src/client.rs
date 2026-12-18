//! Typed convenience API for daemon-backed workspace and session operations.

use std::path::{Path, PathBuf};

/// Permission behavior used when a workspace client creates or prompts sessions.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ClientMode {
    /// Ask an attached UI to resolve permission requests.
    #[default]
    Interactive,
    /// Reject every permission request.
    Deny,
    /// Automatically accept permission requests allowed by policy.
    Auto,
    /// Bypass permission prompts.
    Bypass,
}

impl ClientMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Interactive => "terminal",
            Self::Deny => "deny",
            Self::Auto => "auto",
            Self::Bypass => "bypass",
        }
    }
}

/// A workspace-bound handle to the Picogent daemon API.
///
/// The handle stores only client-side routing information. Sessions, execution,
/// and durable state remain owned by the daemon.
#[derive(Clone, Debug)]
pub struct WorkspaceClient {
    workspace: PathBuf,
    mode: ClientMode,
}

impl WorkspaceClient {
    /// Creates a client for `workspace` using interactive permission handling.
    pub fn new(workspace: impl Into<PathBuf>) -> Self {
        Self { workspace: workspace.into(), mode: ClientMode::default() }
    }

    /// Sets the permission behavior used for session creation and prompts.
    pub fn with_mode(mut self, mode: ClientMode) -> Self {
        self.mode = mode;
        self
    }

    /// Returns the workspace path associated with this client.
    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    /// Returns the configured permission mode.
    pub fn mode(&self) -> ClientMode {
        self.mode
    }

    /// Lists sessions belonging to this workspace.
    pub async fn sessions(&self, limit: usize) -> Result<Vec<neurust_store::Session>, String> {
        crate::daemon::sessions(&self.workspace, limit).await
    }

    /// Creates a daemon-owned session in this workspace.
    pub async fn create_session(
        &self,
        options: crate::daemon::CreateSessionRequest,
    ) -> Result<SessionClient, String> {
        let session =
            crate::daemon::create_session(&self.workspace, self.mode.as_str(), options).await?;
        Ok(self.attach_session(session.id))
    }

    /// Attaches a handle to an existing session in this workspace.
    pub fn attach_session(&self, session_id: impl Into<String>) -> SessionClient {
        SessionClient {
            workspace: self.workspace.clone(),
            mode: self.mode,
            session_id: session_id.into(),
        }
    }
}

/// A handle to a daemon-owned session.
#[derive(Clone, Debug)]
pub struct SessionClient {
    workspace: PathBuf,
    mode: ClientMode,
    session_id: String,
}

impl SessionClient {
    /// Returns the daemon session identifier.
    pub fn id(&self) -> &str {
        &self.session_id
    }

    /// Submits a prompt to this session.
    pub async fn prompt(
        &self,
        input: neurust::session::PromptInput,
        queue: bool,
    ) -> Result<(), String> {
        crate::daemon::prompt_session(
            &self.workspace,
            self.mode.as_str(),
            &self.session_id,
            input,
            queue,
        )
        .await
    }

    /// Follows durable session events after `cursor` until `on_update` returns false.
    pub async fn follow<F>(&self, cursor: i64, on_update: F) -> Result<i64, String>
    where
        F: FnMut(&str, &serde_json::Value) -> bool,
    {
        crate::daemon::follow(
            &self.workspace,
            self.mode.as_str(),
            &self.session_id,
            cursor,
            on_update,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::{ClientMode, WorkspaceClient};
    use std::path::Path;

    #[test]
    fn workspace_client_keeps_workspace_and_mode() {
        let client = WorkspaceClient::new("project").with_mode(ClientMode::Deny);

        assert_eq!(client.workspace(), Path::new("project"));
        assert_eq!(client.mode(), ClientMode::Deny);
        assert_eq!(client.attach_session("session-1").id(), "session-1");
    }

    #[test]
    fn interactive_is_the_default_mode() {
        assert_eq!(WorkspaceClient::new("project").mode(), ClientMode::Interactive);
    }
}
