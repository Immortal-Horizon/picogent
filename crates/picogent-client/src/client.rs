//! Typed convenience API for daemon-backed workspace and session operations.

use crate::ipc::{IpcClient, IpcError};
use crate::protocol::DaemonEndpointPolicy;
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn client_config_snapshot(workspace: &Path) -> Result<serde_json::Value, String> {
    let identity = picogent_engine::identity::identity();
    serde_json::to_value(picogent_engine::config_model::ConfigWalk::client_snapshot(
        &identity, workspace,
    )?)
    .map_err(|error| error.to_string())
}

async fn rpc(
    ipc: &Arc<IpcClient>,
    operation: &str,
    workspace: Option<&Path>,
    mode: Option<&str>,
    session: Option<&str>,
    limit: Option<usize>,
    data: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let client_config = match (workspace, operation) {
        (Some(_), "workspace.revoke" | "workspace.restore") => None,
        (Some(path), _) => Some(client_config_snapshot(path)?),
        (None, _) => None,
    };
    if let Some(workspace) = workspace {
        return crate::WorkspaceRpcClient::new(
            workspace.to_string_lossy().into_owned(),
            Arc::clone(ipc),
        )
        .call(operation, mode, session, limit, data, client_config)
        .await
        .map_err(|error| error.to_string());
    }

    let response = ipc
        .request(&crate::protocol::Request {
            protocol: crate::protocol::PROTOCOL_VERSION,
            operation: operation.to_owned(),
            workspace: None,
            mode: mode.map(str::to_owned),
            limit,
            session: session.map(str::to_owned),
            after: None,
            data,
            client_config,
            client_configs: Vec::new(),
        })
        .await
        .map_err(|error| error.to_string())?;
    if response.protocol != crate::protocol::PROTOCOL_VERSION {
        return Err(format!("daemon protocol mismatch (server protocol {})", response.protocol));
    }
    if response.status != "ok" {
        return Err(response
            .data
            .get("error")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("daemon rejected the request")
            .to_owned());
    }
    Ok(response.data)
}

fn session_mutation_data(action: &str, value: serde_json::Value) -> serde_json::Value {
    serde_json::json!({"action": action, "value": value})
}

fn current_ipc_client() -> Arc<IpcClient> {
    #[cfg(unix)]
    {
        Arc::new(IpcClient::new(
            picogent_engine::paths::state_dir().join("runtime").join("daemon.sock"),
            Some(picogent_engine::paths::system_socket_path()),
            DaemonEndpointPolicy::Automatic,
        ))
    }
    #[cfg(windows)]
    {
        use std::hash::{Hash, Hasher};

        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        picogent_engine::paths::state_dir().hash(&mut hasher);
        let pipe = format!(r"\\.\pipe\picogent-{:016x}", hasher.finish());
        Arc::new(IpcClient::new(pipe, None, DaemonEndpointPolicy::Automatic))
    }
    #[cfg(not(any(unix, windows)))]
    {
        Arc::new(IpcClient::new(PathBuf::from("daemon.sock"), None, DaemonEndpointPolicy::PerUser))
    }
}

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

/// Inputs for one headless daemon run.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct HeadlessRunRequest {
    pub text: String,
    #[serde(default)]
    pub session: Option<String>,
    #[serde(default)]
    pub continue_last: bool,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub new_session_id: Option<String>,
    #[serde(default)]
    pub submission_id: Option<String>,
}

/// A run request prepared once so every retry uses the same session and
/// submission identities and the same client configuration snapshot.
#[derive(Clone, Debug)]
pub struct PreparedRun {
    request: crate::protocol::Request,
    session_id: Option<String>,
}

impl PreparedRun {
    /// Returns the selected or newly assigned session ID, if one is known.
    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    /// Returns the durable submission ID used to deduplicate retries.
    pub fn submission_id(&self) -> Option<&str> {
        self.request.data.get("submission_id").and_then(serde_json::Value::as_str)
    }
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
    ipc: Arc<IpcClient>,
}

impl WorkspaceClient {
    /// Creates a client for `workspace` using interactive permission handling.
    pub fn new(workspace: impl Into<PathBuf>) -> Self {
        Self { workspace: workspace.into(), mode: ClientMode::default(), ipc: current_ipc_client() }
    }

    /// Creates a workspace client using an IPC connection selected by its host.
    ///
    /// Embedding applications can own daemon discovery and pass the selected
    /// connection here, keeping endpoint paths and startup policy out of the
    /// client library.
    pub fn with_ipc(workspace: impl Into<PathBuf>, ipc: Arc<IpcClient>) -> Self {
        Self { workspace: workspace.into(), mode: ClientMode::default(), ipc }
    }

    /// Sets the permission behavior used for session creation and prompts.
    #[must_use]
    pub fn with_mode(mut self, mode: ClientMode) -> Self {
        self.mode = mode;
        self
    }

    /// Selects the daemon endpoint policy used by this workspace and its sessions.
    #[must_use]
    pub fn with_endpoint_policy(mut self, policy: DaemonEndpointPolicy) -> Self {
        self.ipc = Arc::new(self.ipc.with_policy(policy));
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

    /// Reads health information from the daemon selected for this client.
    pub async fn health(&self) -> Result<crate::protocol::Response, String> {
        let response = self
            .ipc
            .request(&crate::protocol::Request {
                protocol: crate::protocol::PROTOCOL_VERSION,
                operation: "health".to_owned(),
                workspace: None,
                mode: None,
                limit: None,
                session: None,
                after: None,
                data: serde_json::Value::Null,
                client_config: None,
                client_configs: Vec::new(),
            })
            .await
            .map_err(|error| error.to_string())?;
        if response.protocol != crate::protocol::PROTOCOL_VERSION {
            return Err(format!(
                "daemon protocol mismatch (server protocol {})",
                response.protocol
            ));
        }
        if response.status != "ok" {
            return Err(format!("daemon health check failed: {}", response.status));
        }
        Ok(response)
    }

    /// Reports whether the selected daemon is a shared system service.
    ///
    /// The query uses the same pinned endpoint as every other operation on
    /// this client, so authorization decisions cannot silently inspect a
    /// different daemon than the one that will receive subsequent writes.
    pub async fn is_system_daemon(&self) -> Result<bool, String> {
        let response = self.health().await?;
        response
            .data
            .get("system_service")
            .and_then(serde_json::Value::as_bool)
            .ok_or_else(|| "daemon health response omitted system_service".to_owned())
    }

    /// Reloads this workspace's validated client configuration in the daemon.
    pub async fn reload(&self) -> Result<(), String> {
        self.reload_report().await.map(|_| ())
    }

    /// Reloads daemon-owned workspace services and returns the reload report.
    pub async fn reload_report(&self) -> Result<serde_json::Value, String> {
        rpc(
            &self.ipc,
            "workspace.reload",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            None,
            None,
            serde_json::Value::Null,
        )
        .await
    }

    /// Fences this workspace and stops its persistent services before ACL removal.
    pub async fn revoke_workspace(&self) -> Result<serde_json::Value, String> {
        rpc(
            &self.ipc,
            "workspace.revoke",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            None,
            None,
            serde_json::Value::Null,
        )
        .await
    }

    /// Restores workspace runtime access after the service account can reach it.
    pub async fn restore_workspace(&self) -> Result<serde_json::Value, String> {
        rpc(
            &self.ipc,
            "workspace.restore",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            None,
            None,
            serde_json::Value::Null,
        )
        .await
    }

    fn config_walk(&self) -> Result<picogent_engine::config_model::ConfigWalk, String> {
        picogent_engine::config_model::ConfigWalk::load_client(
            &picogent_engine::identity::identity(),
            &self.workspace,
        )
    }

    async fn activate_config(&self) -> Result<serde_json::Value, String> {
        rpc(
            &self.ipc,
            "workspace.config.activate",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            None,
            None,
            serde_json::Value::Null,
        )
        .await
    }

    /// Writes one validated setting to client-owned TOML and activates its snapshot.
    pub async fn set_config(
        &self,
        area: crate::config_model::ConfigArea,
        key: &str,
        value: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let mut walk = self.config_walk()?;
        if let Some(provider_id) = key.strip_prefix("provider.") {
            if provider_id.is_empty() || provider_id.contains('.') {
                return Err("provider config update requires a provider id".into());
            }
            walk.set_provider(area, provider_id, value).map_err(|error| error.to_string())?;
        } else {
            walk.set(area, key, value).map_err(|error| error.to_string())?;
        }
        self.activate_config().await
    }

    /// Restores or removes a setting in client-owned TOML and activates its snapshot.
    pub async fn restore_config(
        &self,
        area: crate::config_model::ConfigArea,
        key: &str,
        value: Option<serde_json::Value>,
    ) -> Result<serde_json::Value, String> {
        let mut walk = self.config_walk()?;
        if let Some(value) = value {
            walk.set(area, key, value).map_err(|error| error.to_string())?;
        } else {
            walk.remove(area, key).map_err(|error| error.to_string())?;
        }
        self.activate_config().await
    }

    /// Applies validated settings together, then activates one resulting snapshot.
    pub async fn set_config_many(
        &self,
        area: crate::config_model::ConfigArea,
        updates: Vec<(String, serde_json::Value)>,
    ) -> Result<serde_json::Value, String> {
        let mut walk = self.config_walk()?;
        walk.set_many(area, &updates).map_err(|error| error.to_string())?;
        self.activate_config().await
    }

    /// Removes one setting, reporting `removed: false` when it was already absent.
    pub async fn remove_config(
        &self,
        area: crate::config_model::ConfigArea,
        key: &str,
    ) -> Result<serde_json::Value, String> {
        let mut walk = self.config_walk()?;
        if !walk.contains_in(area, key) {
            return Ok(serde_json::json!({"removed": false}));
        }
        walk.remove(area, key).map_err(|error| error.to_string())?;
        self.activate_config().await
    }

    /// Saves provider credentials through the configured credential backend.
    ///
    /// Config-file credentials are written by the client before snapshot
    /// activation. Keyring credentials are sent to the daemon broker first;
    /// only after that succeeds does the client persist nonsecret source
    /// markers and activate the new snapshot.
    pub async fn set_provider_secrets(
        &self,
        area: crate::config_model::ConfigArea,
        provider: &str,
        secrets: &[(String, String)],
    ) -> Result<serde_json::Value, String> {
        let mut walk = self.config_walk()?;
        if walk.credential_backend == picogent_engine::credential_store::Backend::Config {
            for (field, value) in secrets {
                walk.set_provider_secret(area, provider, field, value)
                    .map_err(|error| error.to_string())?;
            }
            return self.activate_config().await;
        }

        let secret_values = secrets
            .iter()
            .map(|(field, value)| serde_json::json!({"field": field, "value": value}))
            .collect::<Vec<_>>();
        rpc(
            &self.ipc,
            "provider.secrets.set",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            None,
            None,
            serde_json::json!({
                "area": area,
                "provider": provider,
                "secrets": secret_values,
            }),
        )
        .await?;
        for (field, _) in secrets {
            walk.set_provider_secret(area, provider, field, "")
                .map_err(|error| error.to_string())?;
        }
        self.activate_config().await
    }

    /// Checks the configured credential backend through the authenticated daemon.
    pub async fn credential_backend_status(&self) -> Result<serde_json::Value, String> {
        let backend = picogent_engine::credential_store::backend(
            &picogent_engine::identity::identity().paths().config_dir,
        )?;
        self.validate_credential_backend(backend).await
    }

    /// Changes the user's credential backend and rolls the local selection back
    /// if the selected daemon cannot validate it.
    pub async fn set_credential_backend(
        &self,
        backend: picogent_engine::credential_store::Backend,
    ) -> Result<serde_json::Value, String> {
        let config_dir = picogent_engine::identity::identity().paths().config_dir.clone();
        let previous = picogent_engine::credential_store::backend(&config_dir)?;
        if previous == backend {
            return self.validate_credential_backend(backend).await;
        }

        picogent_engine::credential_store::set_backend(&config_dir, backend)?;
        match self.validate_credential_backend(backend).await {
            Ok(result) => Ok(result),
            Err(error) => {
                if let Err(rollback_error) =
                    picogent_engine::credential_store::set_backend(&config_dir, previous)
                {
                    return Err(format!(
                        "credential backend validation failed ({error}) and selection rollback failed: {rollback_error}"
                    ));
                }
                Err(error)
            }
        }
    }

    /// Copies configured provider secrets to the daemon's credential broker,
    /// switches to keyring storage, then removes source copies and activates.
    pub async fn migrate_credentials(&self) -> Result<usize, String> {
        let identity = picogent_engine::identity::identity();
        let mut walk =
            picogent_engine::config_model::ConfigWalk::load_client(&identity, &self.workspace)?;
        let secrets = walk.provider_secrets();
        for (source, provider, field, value) in &secrets {
            rpc(
                &self.ipc,
                "credentials.migrate.store",
                Some(&self.workspace),
                Some(self.mode.as_str()),
                None,
                None,
                serde_json::json!({
                    "source": source,
                    "provider": provider,
                    "field": field,
                    "value": value,
                }),
            )
            .await?;
        }

        self.set_credential_backend(picogent_engine::credential_store::Backend::Keyring).await?;
        for (source, provider, field, _) in &secrets {
            walk.remove_provider_secret_at(source, provider, field)
                .map_err(|error| error.to_string())?;
        }
        self.activate_config().await?;
        Ok(secrets.len())
    }

    async fn validate_credential_backend(
        &self,
        backend: picogent_engine::credential_store::Backend,
    ) -> Result<serde_json::Value, String> {
        rpc(
            &self.ipc,
            "credentials.backend.status",
            None,
            None,
            None,
            None,
            serde_json::json!({"backend": backend}),
        )
        .await
    }

    /// Reads the daemon's validated, redacted workspace configuration snapshot.
    pub async fn config_snapshot(&self) -> Result<serde_json::Value, String> {
        rpc(
            &self.ipc,
            "workspace.config.snapshot",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            None,
            None,
            serde_json::Value::Null,
        )
        .await
    }

    /// Reads the effective prompt layers for this workspace.
    pub async fn prompt_layers(&self) -> Result<neurust::prompt::PromptLayers, String> {
        let value = rpc(
            &self.ipc,
            "workspace.prompt_layers",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            None,
            None,
            serde_json::Value::Null,
        )
        .await?;
        serde_json::from_value(value)
            .map_err(|error| format!("invalid workspace prompt layers: {error}"))
    }

    /// Reads the full prompt-layer report, including the UI-oriented diff.
    pub async fn prompt_layer_report(&self) -> Result<serde_json::Value, String> {
        rpc(
            &self.ipc,
            "workspace.prompt_layers",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            None,
            None,
            serde_json::Value::Null,
        )
        .await
    }

    /// Lists the agents exposed by the active workspace runtime.
    pub async fn agents(&self) -> Result<Vec<crate::protocol::AgentSummary>, String> {
        let value = rpc(
            &self.ipc,
            "workspace.agents",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            None,
            None,
            serde_json::Value::Null,
        )
        .await?;
        let agents = value
            .get("agents")
            .cloned()
            .ok_or_else(|| "daemon returned an invalid workspace agent list".to_owned())?;
        serde_json::from_value(agents)
            .map_err(|error| format!("invalid workspace agent list: {error}"))
    }

    /// Lists configured agent definitions for workspace configuration screens.
    pub async fn configured_agents(&self) -> Result<Vec<serde_json::Value>, String> {
        let value = rpc(
            &self.ipc,
            "workspace.agent.configured",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            None,
            None,
            serde_json::Value::Null,
        )
        .await?;
        serde_json::from_value(value)
            .map_err(|error| format!("invalid configured agent list: {error}"))
    }

    /// Changes the saved exact executable permission for one extension command tool.
    pub async fn set_command_tool_permission(
        &self,
        tool: &str,
        grant: bool,
    ) -> Result<serde_json::Value, String> {
        rpc(
            &self.ipc,
            "workspace.command_tool_permission",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            None,
            None,
            serde_json::json!({"tool": tool, "grant": grant}),
        )
        .await
    }

    /// Returns a deterministic, bounded manifest of the current project.
    pub async fn project_manifest(&self) -> Result<serde_json::Value, String> {
        rpc(
            &self.ipc,
            "project.manifest",
            Some(&self.workspace),
            Some(ClientMode::Deny.as_str()),
            None,
            None,
            serde_json::Value::Null,
        )
        .await
    }

    /// Generates a project instruction draft from the daemon's configured model.
    pub async fn project_instruction_draft(&self) -> Result<String, String> {
        let value = rpc(
            &self.ipc,
            "project.init.draft",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            None,
            None,
            serde_json::Value::Null,
        )
        .await?;
        value
            .get("draft")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| "daemon returned an invalid project instruction draft".to_owned())
    }

    /// Reads MCP server health, optionally including a session's permission view.
    pub async fn mcp_status(&self, session_id: Option<&str>) -> Result<serde_json::Value, String> {
        rpc(
            &self.ipc,
            "workspace.mcp_status",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            None,
            None,
            session_id.map_or(serde_json::Value::Null, |id| serde_json::json!({"session_id": id})),
        )
        .await
    }

    /// Reads language-server health, optionally for one session.
    pub async fn lsp_status(&self, session_id: Option<&str>) -> Result<serde_json::Value, String> {
        rpc(
            &self.ipc,
            "workspace.lsp_status",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            None,
            None,
            session_id.map_or(serde_json::Value::Null, |id| serde_json::json!({"session_id": id})),
        )
        .await
    }

    /// Reconnects one enabled MCP server from the active workspace config.
    pub async fn reconnect_mcp(&self, server: &str) -> Result<serde_json::Value, String> {
        rpc(
            &self.ipc,
            "workspace.mcp_reconnect",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            None,
            None,
            serde_json::json!({"server": server}),
        )
        .await
    }

    /// Revokes one exact saved MCP action/resource permission.
    pub async fn revoke_mcp_permission(
        &self,
        action: &str,
        resource: &str,
    ) -> Result<serde_json::Value, String> {
        rpc(
            &self.ipc,
            "workspace.mcp_permission_revoke",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            None,
            None,
            serde_json::json!({"action": action, "resource": resource}),
        )
        .await
    }

    /// Adds a disabled local stdio MCP server and activates the saved config.
    pub async fn add_mcp_stdio(
        &self,
        server: &str,
        command: &[String],
        cwd: Option<&str>,
        area: crate::config_model::ConfigArea,
    ) -> Result<serde_json::Value, String> {
        crate::config_model::mcp_server_enabled_updates(server, false)?;
        let config = self.config_walk()?;
        if config.structured.mcp.contains_key(server) {
            return Err(format!("MCP server `{server}` is already configured"));
        }
        let cwd = cwd
            .map(|cwd| crate::config_model::validate_mcp_cwd(&self.workspace, cwd))
            .transpose()?;
        let value = crate::config_model::mcp_stdio_server_config(command, cwd.as_deref())?;
        self.set_config(area, &format!("mcp.{server}"), value).await
    }

    /// Adds a disabled remote HTTP MCP server and activates the saved config.
    pub async fn add_mcp_http(
        &self,
        server: &str,
        endpoint: &str,
        client_metadata_url: Option<&str>,
        area: crate::config_model::ConfigArea,
    ) -> Result<serde_json::Value, String> {
        crate::config_model::mcp_server_enabled_updates(server, false)?;
        let config = self.config_walk()?;
        if config.structured.mcp.contains_key(server) {
            return Err(format!("MCP server `{server}` is already configured"));
        }
        let value = crate::config_model::mcp_http_server_config_with_client_metadata(
            endpoint,
            client_metadata_url,
        )?;
        self.set_config(area, &format!("mcp.{server}"), value).await
    }

    /// Enables or disables an MCP server already present in the active config.
    pub async fn set_mcp_enabled(
        &self,
        server: &str,
        area: crate::config_model::ConfigArea,
        enabled: bool,
    ) -> Result<serde_json::Value, String> {
        let status = self.mcp_status(None).await?;
        let configured = status["configured_servers"]
            .as_array()
            .ok_or_else(|| "daemon returned invalid configured MCP server status".to_owned())?;
        if !configured.iter().any(|entry| entry["name"].as_str() == Some(server)) {
            return Err(format!("MCP server `{server}` is not present in the active config"));
        }
        let updates = crate::config_model::mcp_server_enabled_updates(server, enabled)?;
        let activation = self.set_config_many(area, updates).await?;
        Ok(serde_json::json!({"server": server, "enabled": enabled, "activation": activation}))
    }

    /// Removes a configured MCP server and activates the resulting config.
    pub async fn remove_mcp(
        &self,
        server: &str,
        area: crate::config_model::ConfigArea,
    ) -> Result<serde_json::Value, String> {
        crate::config_model::mcp_server_enabled_updates(server, false)?;
        let status = self.mcp_status(None).await?;
        let configured = status["configured_servers"]
            .as_array()
            .ok_or_else(|| "daemon returned invalid configured MCP server status".to_owned())?;
        if !configured.iter().any(|entry| entry["name"].as_str() == Some(server)) {
            return Err(format!("MCP server `{server}` is not present in the active config"));
        }
        self.remove_config(area, &format!("mcp.{server}")).await
    }

    /// Replaces or clears one configured MCP tool's brokered destinations.
    pub async fn set_mcp_tool_egress(
        &self,
        server: &str,
        tool: &str,
        destinations: Option<&[neurust::tool::NetworkDestination]>,
        area: crate::config_model::ConfigArea,
    ) -> Result<serde_json::Value, String> {
        let config = self.config_walk()?;
        let server_config = config
            .structured
            .mcp
            .get(server)
            .ok_or_else(|| format!("MCP server `{server}` is not configured"))?;
        let target = config.target_for(area);
        let current_egress: std::collections::HashMap<
            String,
            Vec<neurust::tool::NetworkDestination>,
        > = config
            .layers
            .iter()
            .find(|layer| layer.path == target)
            .and_then(|layer| layer.values.get("mcp"))
            .and_then(|servers| servers.get(server))
            .and_then(|server| server.get("tool_egress"))
            .cloned()
            .map(toml::Value::try_into)
            .transpose()
            .map_err(|error| format!("invalid MCP egress config: {error}"))?
            .unwrap_or_default();
        let (key, value) = crate::config_model::mcp_tool_egress_update(
            server_config,
            &current_egress,
            server,
            tool,
            destinations,
        )?;
        self.set_config(area, &key, value).await
    }

    /// Searches session transcripts visible in this workspace.
    pub async fn search_sessions(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<crate::protocol::SessionSearchHit>, String> {
        let value = rpc(
            &self.ipc,
            "sessions.search",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            None,
            Some(limit),
            serde_json::json!({"query": query}),
        )
        .await?;
        serde_json::from_value(value).map_err(|error| format!("invalid session search: {error}"))
    }

    /// Lists account-specific ChatGPT models available to this user.
    pub async fn chatgpt_models(
        &self,
    ) -> Result<Vec<picogent_engine::chatgpt_oauth::ChatGptModel>, String> {
        let value = rpc(
            &self.ipc,
            "workspace.chatgpt_models",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            None,
            None,
            serde_json::Value::Null,
        )
        .await?;
        serde_json::from_value(value)
            .map_err(|error| format!("invalid ChatGPT model list: {error}"))
    }

    /// Discovers models exposed by configured loopback OpenAI-compatible providers.
    pub async fn local_models(&self, provider: Option<&str>) -> Result<serde_json::Value, String> {
        rpc(
            &self.ipc,
            "workspace.local_models",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            None,
            None,
            provider.map_or(
                serde_json::Value::Null,
                |provider| serde_json::json!({"provider": provider}),
            ),
        )
        .await
    }

    /// Reports secret-free provider configuration and endpoint health.
    pub async fn provider_health(&self) -> Result<serde_json::Value, String> {
        rpc(
            &self.ipc,
            "workspace.provider_health",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            None,
            None,
            serde_json::Value::Null,
        )
        .await
    }

    /// Refreshes the bundled provider/model catalog through the daemon.
    pub async fn refresh_catalog(&self) -> Result<serde_json::Value, String> {
        rpc(
            &self.ipc,
            "workspace.catalog_refresh",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            None,
            None,
            serde_json::Value::Null,
        )
        .await
    }

    /// Reads usage and cost data for this workspace over the requested period.
    pub async fn usage_report(&self, days: usize) -> Result<serde_json::Value, String> {
        self.usage_report_scope(days, false).await
    }

    /// Reads usage data for this workspace or all workspaces owned by the user.
    pub async fn usage_report_scope(
        &self,
        days: usize,
        all_workspaces: bool,
    ) -> Result<serde_json::Value, String> {
        let value = rpc(
            &self.ipc,
            "usage.report",
            (!all_workspaces).then_some(self.workspace.as_path()),
            Some(self.mode.as_str()),
            None,
            Some(days),
            serde_json::json!({"all": all_workspaces}),
        )
        .await?;
        Ok(value)
    }

    /// Lists checkpoints available in this workspace.
    pub async fn checkpoints(
        &self,
        approvals: &crate::checkpoints::WriteApprovals,
    ) -> Result<Vec<crate::checkpoints::Checkpoint>, String> {
        let value = rpc(
            &self.ipc,
            "checkpoint.list",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            None,
            None,
            serde_json::json!({"approvals": approvals}),
        )
        .await?;
        serde_json::from_value(value).map_err(|error| format!("invalid checkpoint list: {error}"))
    }

    /// Creates a checkpoint through the daemon's isolated Git worker.
    pub async fn create_checkpoint(
        &self,
        name: &str,
        approvals: &crate::checkpoints::WriteApprovals,
    ) -> Result<crate::checkpoints::Checkpoint, String> {
        let value = rpc(
            &self.ipc,
            "checkpoint.create",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            None,
            None,
            serde_json::json!({"name": name, "approvals": approvals}),
        )
        .await?;
        serde_json::from_value(value).map_err(|error| format!("invalid checkpoint: {error}"))
    }

    /// Applies a checkpoint after the UI has confirmed the operation.
    pub async fn apply_checkpoint(
        &self,
        checkpoint: &crate::checkpoints::Checkpoint,
        approvals: &crate::checkpoints::WriteApprovals,
    ) -> Result<(), String> {
        rpc(
            &self.ipc,
            "checkpoint.apply",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            None,
            None,
            serde_json::json!({"checkpoint": checkpoint, "approvals": approvals}),
        )
        .await
        .map(|_| ())
    }

    /// Resolves continuation and assigns durable IDs before any run attempt.
    /// The resulting request and workspace configuration are reused verbatim
    /// across retries.
    pub async fn prepare_run(&self, mut input: HeadlessRunRequest) -> Result<PreparedRun, String> {
        if !input.text.trim().is_empty() {
            if input.session.is_none() && input.continue_last {
                input.session = self.sessions_page(1, 0).await?.into_iter().next().map(|s| s.id);
                input.continue_last = false;
            }
            if input.session.is_none() {
                input.new_session_id.get_or_insert_with(neurust::id::session);
            }
            input.submission_id.get_or_insert_with(neurust::id::inbox);
        }
        let session_id = input.session.clone().or_else(|| input.new_session_id.clone());
        let request = crate::protocol::Request {
            protocol: crate::protocol::PROTOCOL_VERSION,
            operation: "session.run".to_owned(),
            workspace: Some(self.workspace.to_string_lossy().into_owned()),
            mode: Some(self.mode.as_str().to_owned()),
            limit: None,
            session: None,
            after: None,
            data: serde_json::to_value(input).map_err(|error| error.to_string())?,
            client_config: Some(client_config_snapshot(&self.workspace)?),
            client_configs: Vec::new(),
        };
        Ok(PreparedRun { request, session_id })
    }

    /// Sends a prepared run and streams daemon frames to the frontend.
    ///
    /// Only unavailable endpoints and transport errors are retried. The
    /// prepared submission ID and configuration snapshot stay fixed, allowing
    /// the daemon's durable inbox to deduplicate a retry after a lost reply.
    pub async fn run_stream<F>(
        &self,
        prepared: &PreparedRun,
        mut on_response: F,
    ) -> Result<(), IpcError>
    where
        F: FnMut(&crate::protocol::Response) -> bool,
    {
        let mut last_error = None;
        for attempt in 0..3 {
            match self.ipc.stream_request(&prepared.request, &mut on_response).await {
                Ok(()) => return Ok(()),
                Err(error)
                    if matches!(&error, IpcError::Unavailable(_) | IpcError::Transport(_)) =>
                {
                    last_error = Some(error);
                }
                Err(error) => return Err(error),
            }
            if attempt < 2 {
                tokio::time::sleep(std::time::Duration::from_millis(100 * (attempt + 1))).await;
            }
        }
        Err(last_error.expect("every failed run attempt records its error"))
    }

    /// Lists sessions belonging to this workspace.
    pub async fn sessions(&self, limit: usize) -> Result<Vec<neurust_store::Session>, String> {
        self.sessions_page(limit, 0).await
    }

    /// Reads one bounded page of sessions, ordered by the daemon's session list.
    pub async fn sessions_page(
        &self,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<neurust_store::Session>, String> {
        let value = rpc(
            &self.ipc,
            "sessions.list",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            None,
            Some(limit),
            serde_json::json!({"offset": offset}),
        )
        .await?;
        serde_json::from_value(value).map_err(|error| format!("invalid session list: {error}"))
    }

    /// Creates a daemon-owned session in this workspace.
    pub async fn create_session(
        &self,
        options: crate::protocol::CreateSessionRequest,
    ) -> Result<SessionClient, String> {
        let value = rpc(
            &self.ipc,
            "session.create",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            None,
            None,
            serde_json::to_value(options).map_err(|error| error.to_string())?,
        )
        .await?;
        let session: neurust_store::Session = serde_json::from_value(value)
            .map_err(|error| format!("invalid created session: {error}"))?;
        Ok(self.attach_session(session.id))
    }

    /// Attaches a handle to an existing session in this workspace.
    pub fn attach_session(&self, session_id: impl Into<String>) -> SessionClient {
        SessionClient {
            workspace: self.workspace.clone(),
            mode: self.mode,
            session_id: session_id.into(),
            ipc: Arc::clone(&self.ipc),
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
        let transcript = rpc(
            &self.ipc,
            "session.transcript",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            Some(&session_id),
            Some(1),
            serde_json::Value::Null,
        )
        .await?;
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
    ipc: Arc<IpcClient>,
}

impl SessionClient {
    /// Returns the daemon session identifier.
    pub fn id(&self) -> &str {
        &self.session_id
    }

    /// Reads the session metadata and its bounded durable message history.
    pub async fn read(&self) -> Result<serde_json::Value, String> {
        rpc(
            &self.ipc,
            "session.read",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            Some(&self.session_id),
            None,
            serde_json::Value::Null,
        )
        .await
    }

    /// Changes the durable permission mode used for future turns in this session.
    ///
    /// Prompts already admitted by the daemon retain the mode captured when
    /// they were submitted.
    pub async fn set_mode(&mut self, mode: ClientMode) -> Result<(), String> {
        rpc(
            &self.ipc,
            "session.permission_mode.set",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            Some(&self.session_id),
            None,
            serde_json::json!({"permission_mode": mode.as_str()}),
        )
        .await?;
        self.mode = mode;
        Ok(())
    }

    /// Interrupts active work in this session.
    pub async fn interrupt(&self) -> Result<(), String> {
        rpc(
            &self.ipc,
            "session.interrupt",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            Some(&self.session_id),
            None,
            serde_json::Value::Null,
        )
        .await
        .map(|_| ())
    }

    /// Cancels active work and releases session resources while preserving history.
    pub async fn close(&self) -> Result<(), String> {
        rpc(
            &self.ipc,
            "session.close",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            Some(&self.session_id),
            None,
            serde_json::Value::Null,
        )
        .await
        .map(|_| ())
    }

    /// Submits a prompt to this session.
    ///
    /// Set [`crate::PromptInput::id`] to a stable caller-generated
    /// value when a lost connection may lead to retrying the same submission.
    pub async fn prompt(&self, input: crate::PromptInput, queue: bool) -> Result<(), String> {
        let input = serde_json::to_value(input).map_err(|error| error.to_string())?;
        rpc(
            &self.ipc,
            "session.prompt",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            Some(&self.session_id),
            None,
            serde_json::to_value(crate::protocol::SessionPromptRequest { input, queue })
                .map_err(|error| error.to_string())?,
        )
        .await
        .map(|_| ())
    }

    /// Replies to one pending tool permission request.
    pub async fn reply_permission(&self, id: &str, reply: &str) -> Result<bool, String> {
        let value = rpc(
            &self.ipc,
            "permission.reply",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            Some(&self.session_id),
            None,
            serde_json::json!({"id": id, "reply": reply}),
        )
        .await?;
        Ok(value.get("accepted").and_then(serde_json::Value::as_bool).unwrap_or(false))
    }

    /// Answers or cancels one pending agent question.
    pub async fn answer_interaction(
        &self,
        id: &str,
        outcome: serde_json::Value,
    ) -> Result<bool, String> {
        let value = rpc(
            &self.ipc,
            "interaction.answer",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            Some(&self.session_id),
            None,
            serde_json::json!({"id": id, "outcome": outcome}),
        )
        .await?;
        Ok(value.get("accepted").and_then(serde_json::Value::as_bool).unwrap_or(false))
    }

    /// Reads a bounded transcript page and its session metadata from the daemon.
    pub async fn transcript(&self, limit: usize) -> Result<serde_json::Value, String> {
        rpc(
            &self.ipc,
            "session.transcript",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            Some(&self.session_id),
            Some(limit),
            serde_json::Value::Null,
        )
        .await
    }

    /// Reads one oldest-first transcript page.
    pub async fn transcript_page(
        &self,
        offset: usize,
        limit: usize,
    ) -> Result<serde_json::Value, String> {
        rpc(
            &self.ipc,
            "session.transcript",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            Some(&self.session_id),
            Some(limit),
            serde_json::json!({"offset": offset}),
        )
        .await
    }

    /// Reads durable session events after `after` for replay or recovery.
    pub async fn replay(&self, after: i64) -> Result<serde_json::Value, String> {
        let request = crate::protocol::Request {
            protocol: crate::protocol::PROTOCOL_VERSION,
            operation: "session.replay".to_owned(),
            workspace: Some(self.workspace.to_string_lossy().into_owned()),
            mode: Some(self.mode.as_str().to_owned()),
            limit: None,
            session: Some(self.session_id.clone()),
            after: Some(after),
            data: serde_json::Value::Null,
            client_config: None,
            client_configs: Vec::new(),
        };
        let response = self.ipc.request(&request).await.map_err(|error| error.to_string())?;
        if response.protocol != crate::protocol::PROTOCOL_VERSION {
            return Err(format!(
                "daemon protocol mismatch (server protocol {})",
                response.protocol
            ));
        }
        match response.status.as_str() {
            "ok" => Ok(response.data),
            "incompatible" | "error" => Err(response
                .data
                .get("error")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("daemon rejected session replay")
                .to_owned()),
            status => Err(format!("unexpected session replay status `{status}`")),
        }
    }

    /// Reads the latest durable event cursor for this session.
    pub async fn cursor(&self) -> Result<i64, String> {
        let value = rpc(
            &self.ipc,
            "session.cursor",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            Some(&self.session_id),
            None,
            serde_json::Value::Null,
        )
        .await?;
        value
            .get("cursor")
            .and_then(serde_json::Value::as_i64)
            .ok_or_else(|| "daemon returned an invalid session cursor".to_owned())
    }

    /// Reads pending permission and question prompts for this session.
    pub async fn inbox(&self) -> Result<serde_json::Value, String> {
        rpc(
            &self.ipc,
            "session.inbox",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            Some(&self.session_id),
            None,
            serde_json::Value::Null,
        )
        .await
    }

    /// Reads the session's undo and revert confirmation state.
    pub async fn revert_state(&self, from: Option<&str>) -> Result<serde_json::Value, String> {
        rpc(
            &self.ipc,
            "session.revert_state",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            Some(&self.session_id),
            None,
            serde_json::json!({"from": from}),
        )
        .await
    }

    /// Applies a daemon-defined session mutation and returns its result.
    pub async fn mutate(
        &self,
        action: &str,
        value: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        rpc(
            &self.ipc,
            "session.mutate",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            Some(&self.session_id),
            None,
            session_mutation_data(action, value),
        )
        .await
    }

    /// Lists durable child delegation records for this session.
    pub async fn delegations(&self) -> Result<Vec<crate::daemon::DelegationSummary>, String> {
        let value = rpc(
            &self.ipc,
            "session.delegations",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            Some(&self.session_id),
            None,
            serde_json::Value::Null,
        )
        .await?;
        serde_json::from_value(value).map_err(|error| format!("invalid delegation list: {error}"))
    }

    /// Lists background shell jobs owned by this session.
    pub async fn shell_jobs(&self) -> Result<Vec<neurust::shell::Job>, String> {
        let value = rpc(
            &self.ipc,
            "session.shell_jobs",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            Some(&self.session_id),
            None,
            serde_json::Value::Null,
        )
        .await?;
        let jobs = value.get("jobs").cloned().unwrap_or(value);
        serde_json::from_value(jobs).map_err(|error| format!("invalid shell job list: {error}"))
    }

    /// Reads the next bounded output chunk from a background shell job.
    pub async fn shell_output(
        &self,
        job_id: &str,
        cursor: u64,
        limit: usize,
    ) -> Result<crate::protocol::ShellChunk, String> {
        let value = rpc(
            &self.ipc,
            "session.shell_output",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            Some(&self.session_id),
            None,
            serde_json::json!({"job_id": job_id, "cursor": cursor, "limit": limit}),
        )
        .await?;
        serde_json::from_value(value).map_err(|error| format!("invalid shell output: {error}"))
    }

    /// Stops a background shell job owned by this session.
    pub async fn kill_shell_job(&self, job_id: &str) -> Result<bool, String> {
        let value = rpc(
            &self.ipc,
            "session.shell_kill",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            Some(&self.session_id),
            None,
            serde_json::json!({"job_id": job_id}),
        )
        .await?;
        value
            .get("stopped")
            .and_then(serde_json::Value::as_bool)
            .ok_or_else(|| "daemon returned an invalid shell job result".to_owned())
    }

    /// Exports the complete transcript in `markdown` or `json` format.
    pub async fn export(&self, format: &str) -> Result<String, String> {
        let value = rpc(
            &self.ipc,
            "session.export",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            Some(&self.session_id),
            None,
            serde_json::json!({"format": format}),
        )
        .await?;
        value
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| "daemon returned an invalid session export".to_owned())
    }

    /// Runs an interactive check command through the session shell policy.
    pub async fn check(&self, command: &str) -> Result<crate::protocol::CheckOutput, String> {
        let value = rpc(
            &self.ipc,
            "session.check",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            Some(&self.session_id),
            None,
            serde_json::json!({"command": command}),
        )
        .await?;
        serde_json::from_value(value)
            .map_err(|error| format!("daemon returned an invalid check result: {error}"))
    }

    /// Admits a tool operation through this session's interactive policy.
    pub async fn tool_preflight(&self, name: &str, input: serde_json::Value) -> Result<(), String> {
        let value = rpc(
            &self.ipc,
            "session.tool.preflight",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            Some(&self.session_id),
            None,
            serde_json::json!({"name": name, "input": input}),
        )
        .await?;
        if value == serde_json::Value::Bool(true) {
            Ok(())
        } else {
            Err("daemon returned an invalid tool preflight result".to_owned())
        }
    }

    /// Expands a slash command using a durable caller-provided submission ID.
    pub async fn expand_command(
        &self,
        text: &str,
        submission_id: &str,
    ) -> Result<Option<neurust::command::Expansion>, String> {
        let value = rpc(
            &self.ipc,
            "command.expand",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            Some(&self.session_id),
            None,
            serde_json::json!({"text": text, "submission_id": submission_id}),
        )
        .await?;
        serde_json::from_value(value).map_err(|error| format!("invalid command expansion: {error}"))
    }

    /// Builds a local HTML or JSON sharing artifact from this session.
    ///
    /// Redaction is best effort; callers should show the returned warning and
    /// ask people to inspect an artifact before sending it to others.
    pub async fn share(&self, format: ShareFormat, redact: bool) -> Result<String, String> {
        let value = rpc(
            &self.ipc,
            "session.share",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            Some(&self.session_id),
            None,
            serde_json::json!({"format": format.as_str(), "redact": redact}),
        )
        .await?;
        value
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| "daemon returned an invalid session share artifact".to_owned())
    }

    /// Renames this session and returns the daemon's updated session record.
    pub async fn rename(&self, title: &str) -> Result<neurust_store::Session, String> {
        let value = self.mutate("rename", serde_json::json!({"title": title})).await?;
        serde_json::from_value(value).map_err(|error| format!("invalid renamed session: {error}"))
    }

    /// Marks this session pinned or unpinned in durable workspace state.
    pub async fn set_pinned(&self, pinned: bool) -> Result<(), String> {
        let value = self.mutate("set_pinned", serde_json::json!(pinned)).await?;
        if value.get("pinned").and_then(serde_json::Value::as_bool) != Some(pinned) {
            return Err("daemon returned an invalid session pin result".to_owned());
        }
        Ok(())
    }

    /// Forks this session, optionally through a specific transcript message.
    pub async fn fork(&self, at: Option<&str>) -> Result<SessionClient, String> {
        let value = self.mutate("fork", serde_json::json!({"at": at})).await?;
        let fork: neurust_store::Session = serde_json::from_value(value)
            .map_err(|error| format!("invalid forked session: {error}"))?;
        Ok(SessionClient {
            workspace: self.workspace.clone(),
            mode: self.mode,
            session_id: fork.id,
            ipc: Arc::clone(&self.ipc),
        })
    }

    /// Selects a model for future turns in this session.
    pub async fn set_model(&self, model: &str) -> Result<(), String> {
        self.mutate("switch_model", serde_json::json!({"model": model})).await.map(|_| ())
    }

    /// Selects an agent for future turns in this session.
    pub async fn set_agent(&self, agent: &str) -> Result<(), String> {
        self.mutate("switch_agent", serde_json::json!({"agent": agent})).await.map(|_| ())
    }

    /// Reads the durable coding plan attached to this session.
    pub async fn plan(&self) -> Result<Option<crate::coding_plan::Plan>, String> {
        let value = rpc(
            &self.ipc,
            "session.plan.get",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            Some(&self.session_id),
            None,
            serde_json::Value::Null,
        )
        .await?;
        if value.is_null() {
            return Ok(None);
        }
        let plan: crate::coding_plan::Plan = serde_json::from_value(value)
            .map_err(|error| format!("invalid session plan: {error}"))?;
        plan.validate()?;
        Ok(Some(plan))
    }

    /// Saves or replaces this session's durable coding plan.
    pub async fn set_plan(&self, plan: &crate::coding_plan::Plan) -> Result<(), String> {
        plan.validate()?;
        rpc(
            &self.ipc,
            "session.plan.set",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            Some(&self.session_id),
            None,
            serde_json::to_value(plan).map_err(|error| error.to_string())?,
        )
        .await
        .map(|_| ())
    }

    /// Reads prompt overlays captured for future turns of this session.
    pub async fn prompt_layers(&self) -> Result<neurust::prompt::PromptLayers, String> {
        let value = rpc(
            &self.ipc,
            "session.prompt_layers.get",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            Some(&self.session_id),
            None,
            serde_json::Value::Null,
        )
        .await?;
        serde_json::from_value(value)
            .map_err(|error| format!("invalid session prompt layers: {error}"))
    }

    /// Replaces this session's prompt overlays for future turns.
    pub async fn set_prompt_layers(
        &self,
        layers: &neurust::prompt::PromptLayers,
    ) -> Result<(), String> {
        layers.validate().map_err(|error| error.to_string())?;
        rpc(
            &self.ipc,
            "session.prompt_layers.set",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            Some(&self.session_id),
            None,
            serde_json::to_value(layers).map_err(|error| error.to_string())?,
        )
        .await
        .map(|_| ())
    }

    /// Clears this session's prompt overlays and returns to workspace layers.
    pub async fn reset_prompt_layers(&self) -> Result<(), String> {
        rpc(
            &self.ipc,
            "session.prompt_layers.reset",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            Some(&self.session_id),
            None,
            serde_json::Value::Null,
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
        let value = rpc(
            &self.ipc,
            "session.sandbox_modes.get",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            Some(&self.session_id),
            None,
            serde_json::Value::Null,
        )
        .await?;
        serde_json::from_value(value).map_err(|error| format!("invalid sandbox modes: {error}"))
    }

    /// Saves per-capability sandbox selections for future turns.
    pub async fn set_sandbox_modes(
        &self,
        modes: std::collections::BTreeMap<
            crate::security_policy::SandboxCapability,
            crate::security_policy::SandboxSelection,
        >,
    ) -> Result<(), String> {
        rpc(
            &self.ipc,
            "session.sandbox_modes.set",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            Some(&self.session_id),
            None,
            serde_json::to_value(modes).map_err(|error| error.to_string())?,
        )
        .await
        .map(|_| ())
    }

    /// Reads the session's interactive shell host/port allowlist.
    pub async fn shell_egress(&self) -> Result<Vec<neurust::tool::NetworkDestination>, String> {
        let value = rpc(
            &self.ipc,
            "session.shell_egress.get",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            Some(&self.session_id),
            None,
            serde_json::Value::Null,
        )
        .await?;
        serde_json::from_value(value).map_err(|error| format!("invalid shell egress: {error}"))
    }

    /// Replaces the session's interactive shell host/port allowlist.
    pub async fn set_shell_egress(
        &self,
        destinations: Vec<neurust::tool::NetworkDestination>,
    ) -> Result<(), String> {
        rpc(
            &self.ipc,
            "session.shell_egress.set",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            Some(&self.session_id),
            None,
            serde_json::to_value(destinations).map_err(|error| error.to_string())?,
        )
        .await
        .map(|_| ())
    }

    /// Reads this session's durable coding task list.
    pub async fn tasks(&self) -> Result<crate::coding_tasks::TaskList, String> {
        let value = rpc(
            &self.ipc,
            "session.tasks.get",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            Some(&self.session_id),
            None,
            serde_json::Value::Null,
        )
        .await?;
        serde_json::from_value(value).map_err(|error| format!("invalid session tasks: {error}"))
    }

    /// Replaces this session's durable coding task list.
    pub async fn set_tasks(&self, tasks: &crate::coding_tasks::TaskList) -> Result<(), String> {
        rpc(
            &self.ipc,
            "session.tasks.set",
            Some(&self.workspace),
            Some(self.mode.as_str()),
            Some(&self.session_id),
            None,
            serde_json::to_value(tasks).map_err(|error| error.to_string())?,
        )
        .await
        .map(|_| ())
    }

    /// Deletes the session and its durable transcript.
    pub async fn delete(self) -> Result<(), String> {
        self.mutate("delete", serde_json::Value::Null).await.map(|_| ())
    }

    /// Follows durable session events after `cursor` until `on_update` returns false.
    pub async fn follow<F>(&self, cursor: i64, on_update: F) -> Result<i64, String>
    where
        F: FnMut(&str, &serde_json::Value) -> bool,
    {
        self.ipc
            .follow(
                &self.workspace.to_string_lossy(),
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
    use super::{
        ClientMode, PreparedRun, ShareFormat, WorkspaceClient, session_mutation_data,
        validate_resume_transcript,
    };
    use serde_json::json;
    use std::path::Path;

    #[test]
    fn prepared_run_exposes_stable_retry_identities() {
        let prepared = PreparedRun {
            request: crate::protocol::Request {
                protocol: crate::protocol::PROTOCOL_VERSION,
                operation: "session.run".into(),
                workspace: Some("project".into()),
                mode: Some("deny".into()),
                limit: None,
                session: None,
                after: None,
                data: json!({
                    "session": "ses_existing",
                    "submission_id": "sub_stable"
                }),
                client_config: None,
                client_configs: Vec::new(),
            },
            session_id: Some("ses_existing".into()),
        };

        assert_eq!(prepared.session_id(), Some("ses_existing"));
        assert_eq!(prepared.submission_id(), Some("sub_stable"));
    }

    #[test]
    fn workspace_client_keeps_workspace_and_mode() {
        let client = WorkspaceClient::new("project").with_mode(ClientMode::Deny);

        assert_eq!(client.workspace(), Path::new("project"));
        assert_eq!(client.mode(), ClientMode::Deny);
        assert_eq!(client.attach_session("session-1").id(), "session-1");
    }

    #[test]
    fn host_supplied_ipc_is_shared_by_workspace_and_session_handles() {
        let ipc = std::sync::Arc::new(crate::ipc::IpcClient::new(
            "host-selected.sock",
            None,
            crate::protocol::DaemonEndpointPolicy::PerUser,
        ));
        let client = WorkspaceClient::with_ipc("project", std::sync::Arc::clone(&ipc));
        let session = client.attach_session("session-1");

        assert!(std::sync::Arc::ptr_eq(&client.ipc, &ipc));
        assert!(std::sync::Arc::ptr_eq(&session.ipc, &ipc));
    }

    #[test]
    fn cloned_workspace_and_session_handles_share_the_selected_ipc_client() {
        let client = WorkspaceClient::new("project");
        let clone = client.clone();
        let session = client.attach_session("session-1");

        assert!(std::sync::Arc::ptr_eq(&client.ipc, &clone.ipc));
        assert!(std::sync::Arc::ptr_eq(&client.ipc, &session.ipc));
        assert!(std::sync::Arc::ptr_eq(
            &client.ipc,
            &client.clone().with_mode(ClientMode::Auto).ipc
        ));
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

    #[test]
    fn session_mutations_keep_values_inside_the_v1_envelope() {
        let request = session_mutation_data("rename", json!({"title": "Review"}));
        assert_eq!(request, json!({"action": "rename", "value": {"title": "Review"}}));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn daemon_classification_uses_the_automatically_selected_system_endpoint() {
        use crate::protocol::{PROTOCOL_VERSION, Response};
        use std::time::{SystemTime, UNIX_EPOCH};
        use tokio::net::UnixListener;

        let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let directory = std::env::temp_dir().join(format!("picogent-client-health-{unique}"));
        std::fs::create_dir(&directory).unwrap();
        let user_endpoint = directory.join("user.sock");
        let system_endpoint = directory.join("system.sock");
        let user_listener = UnixListener::bind(&user_endpoint).unwrap();
        let system_listener = UnixListener::bind(&system_endpoint).unwrap();
        let system_server = tokio::spawn(async move {
            let (mut stream, _) = system_listener.accept().await.unwrap();
            let request = crate::protocol::read_request(&mut stream).await.unwrap();
            assert_eq!(request.operation, "health");
            crate::protocol::write_response(
                &mut stream,
                &Response {
                    protocol: PROTOCOL_VERSION,
                    status: "ok".into(),
                    version: "test".into(),
                    pid: 1,
                    data: json!({"system_service": true}),
                },
            )
            .await
            .unwrap();
        });
        let user_server = tokio::spawn(async move {
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(50), user_listener.accept())
                    .await
                    .is_err()
            );
        });
        let client = WorkspaceClient {
            workspace: directory.clone(),
            mode: ClientMode::Interactive,
            ipc: std::sync::Arc::new(crate::ipc::IpcClient::new(
                user_endpoint,
                Some(system_endpoint),
                crate::protocol::DaemonEndpointPolicy::Automatic,
            )),
        };

        assert!(client.is_system_daemon().await.unwrap());
        system_server.await.unwrap();
        user_server.await.unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }
}
