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

/// Serialization format for a local session sharing artifact.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ShareFormat {
    /// A self-contained static page with no scripts or external resources.
    #[default]
    Html,
    /// A deterministic JSON payload.
    Json,
}

impl ShareFormat {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Html => "html",
            Self::Json => "json",
        }
    }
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
    #[must_use]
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

    /// Reads one bounded page of sessions, ordered by the daemon's session list.
    pub async fn sessions_page(
        &self,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<neurust_store::Session>, String> {
        crate::daemon::sessions_page(&self.workspace, limit, offset).await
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

    /// Verifies and resumes a daemon-owned session in this workspace.
    ///
    /// The transcript read is bounded to one message; it verifies workspace
    /// ownership without loading the session's full history into the client.
    pub async fn resume_session(
        &self,
        session_id: impl Into<String>,
    ) -> Result<SessionClient, String> {
        let session_id = session_id.into();
        let transcript = crate::daemon::session_transcript(&self.workspace, &session_id, 1).await?;
        validate_resume_transcript(&transcript, &session_id)?;
        Ok(self.attach_session(session_id))
    }
}

fn validate_resume_transcript(
    transcript: &serde_json::Value,
    expected_session_id: &str,
) -> Result<(), String> {
    let stored_id = transcript
        .pointer("/session/id")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "daemon transcript omitted its session identifier".to_owned())?;
    if stored_id != expected_session_id {
        return Err("daemon returned a transcript for a different session".to_owned());
    }
    Ok(())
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

    /// Changes the durable permission mode used for future turns in this session.
    ///
    /// Prompts already admitted by the daemon retain the mode captured when
    /// they were submitted.
    pub async fn set_mode(&mut self, mode: ClientMode) -> Result<(), String> {
        crate::daemon::set_session_permission_mode(
            &self.workspace,
            self.mode.as_str(),
            &self.session_id,
            mode.as_str(),
        )
        .await?;
        self.mode = mode;
        Ok(())
    }

    /// Interrupts active work in this session.
    pub async fn interrupt(&self) -> Result<(), String> {
        crate::daemon::interrupt_session(&self.workspace, self.mode.as_str(), &self.session_id)
            .await
    }

    /// Cancels active work and releases session resources while preserving history.
    pub async fn close(&self) -> Result<(), String> {
        crate::daemon::close_session(&self.workspace, self.mode.as_str(), &self.session_id).await
    }

    /// Submits a prompt to this session.
    ///
    /// Set [`crate::PromptInput::id`] to a stable caller-generated
    /// value when a lost connection may lead to retrying the same submission.
    pub async fn prompt(&self, input: crate::PromptInput, queue: bool) -> Result<(), String> {
        crate::daemon::prompt_session(
            &self.workspace,
            self.mode.as_str(),
            &self.session_id,
            input,
            queue,
        )
        .await
    }

    /// Reads a bounded transcript page and its session metadata from the daemon.
    pub async fn transcript(&self, limit: usize) -> Result<serde_json::Value, String> {
        crate::daemon::session_transcript(&self.workspace, &self.session_id, limit).await
    }

    /// Exports the complete transcript in `markdown` or `json` format.
    pub async fn export(&self, format: &str) -> Result<String, String> {
        crate::daemon::session_export(&self.workspace, &self.session_id, format).await
    }

    /// Builds a local HTML or JSON sharing artifact from this session.
    ///
    /// Redaction is best effort; callers should show the returned warning and
    /// ask people to inspect an artifact before sending it to others.
    pub async fn share(&self, format: ShareFormat, redact: bool) -> Result<String, String> {
        crate::daemon::session_share(&self.workspace, &self.session_id, format.as_str(), redact)
            .await
    }

    /// Renames this session and returns the daemon's updated session record.
    pub async fn rename(&self, title: &str) -> Result<neurust_store::Session, String> {
        let value = crate::daemon::mutate_session(
            &self.workspace,
            &self.session_id,
            "rename",
            serde_json::json!({"title": title}),
        )
        .await?;
        serde_json::from_value(value).map_err(|error| format!("invalid renamed session: {error}"))
    }

    /// Forks this session, optionally through a specific transcript message.
    pub async fn fork(&self, at: Option<&str>) -> Result<SessionClient, String> {
        let value = crate::daemon::mutate_session(
            &self.workspace,
            &self.session_id,
            "fork",
            serde_json::json!({"at": at}),
        )
        .await?;
        let fork: neurust_store::Session = serde_json::from_value(value)
            .map_err(|error| format!("invalid forked session: {error}"))?;
        Ok(SessionClient {
            workspace: self.workspace.clone(),
            mode: self.mode,
            session_id: fork.id,
        })
    }

    /// Selects a model for future turns in this session.
    pub async fn set_model(&self, model: &str) -> Result<(), String> {
        crate::daemon::mutate_session(
            &self.workspace,
            &self.session_id,
            "switch_model",
            serde_json::json!({"model": model}),
        )
        .await
        .map(|_| ())
    }

    /// Selects an agent for future turns in this session.
    pub async fn set_agent(&self, agent: &str) -> Result<(), String> {
        crate::daemon::mutate_session(
            &self.workspace,
            &self.session_id,
            "switch_agent",
            serde_json::json!({"agent": agent}),
        )
        .await
        .map(|_| ())
    }

    /// Reads this session's durable per-capability sandbox selections.
    pub async fn sandbox_modes(
        &self,
    ) -> Result<
        std::collections::BTreeMap<
            crate::security_policy::SandboxCapability,
            crate::security_policy::SandboxSelection,
        >,
        String,
    > {
        crate::daemon::session_sandbox_modes(&self.workspace, self.mode.as_str(), &self.session_id)
            .await
    }

    /// Saves per-capability sandbox selections for future turns.
    pub async fn set_sandbox_modes(
        &self,
        modes: std::collections::BTreeMap<
            crate::security_policy::SandboxCapability,
            crate::security_policy::SandboxSelection,
        >,
    ) -> Result<(), String> {
        crate::daemon::set_session_sandbox_modes(
            &self.workspace,
            self.mode.as_str(),
            &self.session_id,
            modes,
        )
        .await
    }

    /// Reads the session's interactive shell host/port allowlist.
    pub async fn shell_egress(&self) -> Result<Vec<neurust::tool::NetworkDestination>, String> {
        crate::daemon::session_shell_egress(&self.workspace, self.mode.as_str(), &self.session_id)
            .await
    }

    /// Replaces the session's interactive shell host/port allowlist.
    pub async fn set_shell_egress(
        &self,
        destinations: Vec<neurust::tool::NetworkDestination>,
    ) -> Result<(), String> {
        crate::daemon::set_session_shell_egress(
            &self.workspace,
            self.mode.as_str(),
            &self.session_id,
            destinations,
        )
        .await
    }

    /// Reads this session's durable coding task list.
    pub async fn tasks(&self) -> Result<crate::coding_tasks::TaskList, String> {
        crate::daemon::session_tasks(&self.workspace, self.mode.as_str(), &self.session_id).await
    }

    /// Replaces this session's durable coding task list.
    pub async fn set_tasks(&self, tasks: &crate::coding_tasks::TaskList) -> Result<(), String> {
        crate::daemon::set_session_tasks(
            &self.workspace,
            self.mode.as_str(),
            &self.session_id,
            tasks,
        )
        .await
    }

    /// Deletes the session and its durable transcript.
    pub async fn delete(self) -> Result<(), String> {
        crate::daemon::mutate_session(
            &self.workspace,
            &self.session_id,
            "delete",
            serde_json::Value::Null,
        )
        .await
        .map(|_| ())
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
    use super::{ClientMode, ShareFormat, WorkspaceClient, validate_resume_transcript};
    use serde_json::json;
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

    #[test]
    fn share_format_defaults_to_static_html() {
        assert_eq!(ShareFormat::default(), ShareFormat::Html);
        assert_eq!(ShareFormat::Html.as_str(), "html");
        assert_eq!(ShareFormat::Json.as_str(), "json");
    }

    #[test]
    fn resume_rejects_missing_or_mismatched_session_identity() {
        assert!(validate_resume_transcript(&json!({"session": {"id": "ses_1"}}), "ses_1").is_ok());
        assert!(
            validate_resume_transcript(&json!({"session": {"id": "ses_other"}}), "ses_1").is_err()
        );
        assert!(validate_resume_transcript(&json!({"session": {}}), "ses_1").is_err());
    }
}
