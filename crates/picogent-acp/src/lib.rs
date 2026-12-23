pub use crate::client::ConfigSnapshotProvider;
use crate::client::WorkspaceClient;
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{
    AgentCapabilities, CancelNotification, CloseSessionRequest, CloseSessionResponse, ContentBlock,
    ContentChunk, CreateElicitationRequest, DeleteSessionRequest, DeleteSessionResponse,
    ElicitationAction, ElicitationFormMode, ElicitationSchema, ElicitationSessionScope,
    Implementation, InitializeRequest, InitializeResponse, ListSessionsRequest,
    ListSessionsResponse, LoadSessionRequest, LoadSessionResponse, NewSessionRequest,
    NewSessionResponse, PermissionOption, PermissionOptionKind, PromptCapabilities, PromptRequest,
    PromptResponse, RequestPermissionOutcome, RequestPermissionRequest, ResumeSessionRequest,
    ResumeSessionResponse, SelectedPermissionOutcome, SessionCapabilities,
    SessionCloseCapabilities, SessionDeleteCapabilities, SessionListCapabilities, SessionMode,
    SessionModeId, SessionModeState, SessionNotification, SessionResumeCapabilities,
    SessionTitleCapabilities, SessionUpdate, SetSessionModeRequest, SetSessionModeResponse,
    SetSessionTitleRequest, SetSessionTitleResponse, StopReason, TextContent, ToolCall,
    ToolCallContent, ToolCallId, ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields, ToolKind,
};
use agent_client_protocol::{Agent, Client, Error, Stdio, schema::ProtocolVersion};
use base64::Engine as _;
#[cfg(feature = "legacy-discovery")]
use picogent_client::DaemonEndpointPolicy;
use picogent_client::IpcClient;
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

mod client;

#[derive(Clone)]
struct SessionBinding {
    daemon_session: String,
    permission_mode: String,
    client: WorkspaceClient,
}

type Sessions = Arc<Mutex<HashMap<String, SessionBinding>>>;

const SESSION_LIST_PAGE_SIZE: usize = 100;
const SESSION_LIST_MAX_OFFSET: usize = 1_000_000;
const ACP_EVENT_BUFFER_CAPACITY: usize = 256;

fn enqueue_follow_event(
    sender: &tokio::sync::mpsc::Sender<(String, Value)>,
    overflow: &AtomicBool,
    status: &str,
    event: &Value,
) -> bool {
    let terminal = is_terminal_event(event);
    let sent = match sender.try_send((status.to_owned(), event.clone())) {
        Ok(()) => true,
        Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
            overflow.store(true, Ordering::Release);
            false
        }
        Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => false,
    };
    sent && !terminal
}

struct AbortOnDropTask<T>(Option<tokio::task::JoinHandle<T>>);

impl<T> AbortOnDropTask<T> {
    fn new(task: tokio::task::JoinHandle<T>) -> Self {
        Self(Some(task))
    }

    fn abort(&self) {
        if let Some(task) = &self.0 {
            task.abort();
        }
    }

    async fn join(mut self) -> Result<T, tokio::task::JoinError> {
        self.0.take().expect("task handle is present before join").await
    }
}

impl<T> Drop for AbortOnDropTask<T> {
    fn drop(&mut self) {
        if let Some(task) = &self.0 {
            task.abort();
        }
    }
}

/// Serve ACP over stdin/stdout. Agent execution remains in the Picogent daemon.
#[cfg(feature = "legacy-discovery")]
pub async fn serve() -> Result<(), String> {
    serve_with_endpoint_policy(DaemonEndpointPolicy::Automatic).await
}

/// Serve ACP with one daemon endpoint selected by the executable during startup.
#[cfg(feature = "legacy-discovery")]
pub async fn serve_with_endpoint_policy(
    endpoint_policy: DaemonEndpointPolicy,
) -> Result<(), String> {
    serve_with_ipc(Arc::new(current_ipc_client(endpoint_policy))).await
}

/// Serve ACP using a daemon connection selected and pinned by the host.
pub async fn serve_with_ipc(ipc: Arc<IpcClient>) -> Result<(), String> {
    serve_with_ipc_and_config(ipc, Arc::new(|_| Ok(None))).await
}

/// Serve ACP with host-owned configuration snapshots and pinned daemon IPC.
///
/// The host is responsible for loading configuration because this crate does
/// not depend on Picogent's engine or configuration filesystem implementation.
pub async fn serve_with_ipc_and_config(
    ipc: Arc<IpcClient>,
    snapshots: ConfigSnapshotProvider,
) -> Result<(), String> {
    let sessions: Sessions = Arc::default();
    let supports_question_forms = Arc::new(AtomicBool::new(false));
    Agent
        .v1()
        .name("picogent")
        .on_receive_request(
            {
                let supports_question_forms = supports_question_forms.clone();
                async move |request: InitializeRequest, responder, _connection| {
                    supports_question_forms.store(
                        request
                            .client_capabilities
                            .elicitation
                            .as_ref()
                            .is_some_and(|elicitation| elicitation.supports_form()),
                        Ordering::Release,
                    );
                responder.respond(
                    InitializeResponse::new(negotiate_protocol_version(request.protocol_version))
                        .agent_capabilities(agent_capabilities())
                        .agent_info(Implementation::new(
                            "picogent",
                            env!("CARGO_PKG_VERSION"),
                        )),
                )
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let sessions = sessions.clone();
                let ipc = Arc::clone(&ipc);
                let snapshots = Arc::clone(&snapshots);
                async move |request: ListSessionsRequest, responder, _connection| {
                    let offset = match parse_session_list_cursor(request.cursor.as_deref()) {
                        Ok(offset) => offset,
                        Err(error) => {
                            return responder.respond_with_error(
                                Error::invalid_params().data(error),
                            );
                        }
                    };
                    let Some(cwd) = request.cwd else {
                        return responder.respond_with_error(Error::invalid_params().data(
                            "Picogent ACP session listing requires a workspace cwd",
                        ));
                    };
                    let workspace = match canonical_workspace(&cwd) {
                        Ok(path) => path,
                        Err(error) => {
                            return responder.respond_with_error(
                                Error::invalid_params().data(error),
                            );
                        }
                    };
                    let client = WorkspaceClient::new(
                        workspace.to_string_lossy().into_owned(),
                        Arc::clone(&ipc),
                        Arc::clone(&snapshots),
                    );
                    match client.sessions_page(SESSION_LIST_PAGE_SIZE + 1, offset).await {
                        Ok(mut rows) => {
                            let has_more = rows.len() > SESSION_LIST_PAGE_SIZE;
                            rows.truncate(SESSION_LIST_PAGE_SIZE);
                            {
                                let mut bindings = sessions
                                    .lock()
                                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                                for session in &rows {
                                    bindings.insert(
                                        session.id.clone(),
                                        SessionBinding {
                                            daemon_session: session.id.clone(),
                                            permission_mode: session.permission_mode.as_str().into(),
                                            client: client.clone(),
                                        },
                                    );
                                }
                            }
                            let infos = rows
                                .into_iter()
                                .map(|session| {
                                    agent_client_protocol::v1::schema::SessionInfo::new(
                                        session.id,
                                        workspace.clone(),
                                    )
                                    .title(session.title)
                                })
                                .collect();
                            let next_cursor = next_session_list_cursor(offset, has_more);
                            responder.respond(
                                ListSessionsResponse::new(infos).next_cursor(next_cursor),
                            )
                        }
                        Err(error) => {
                            responder.respond_with_error(Error::internal_error().data(error))
                        }
                    }
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let sessions = sessions.clone();
                async move |request: DeleteSessionRequest, responder, _connection| {
                    let id = request.session_id.to_string();
                    let binding = sessions
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .get(&id)
                        .cloned();
                    let Some(binding) = binding else {
                        return responder.respond_with_error(Error::invalid_params().data(
                            "unknown ACP session; list or load it from its workspace first",
                        ));
                    };
                    if let Err(error) = binding.client
                        .attach_session(binding.daemon_session, binding.permission_mode)
                        .delete()
                        .await
                    {
                        return responder.respond_with_error(Error::internal_error().data(error));
                    }
                    sessions
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .remove(&id);
                    responder.respond(DeleteSessionResponse::new())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let sessions = sessions.clone();
                async move |request: CloseSessionRequest, responder, _connection| {
                    let id = request.session_id.to_string();
                    let binding = sessions
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .get(&id)
                        .cloned();
                    let Some(binding) = binding else {
                        return responder.respond_with_error(Error::invalid_params().data(
                            "unknown ACP session",
                        ));
                    };
                    if let Err(error) = binding.client
                        .attach_session(binding.daemon_session, binding.permission_mode)
                        .close()
                        .await
                    {
                        return responder.respond_with_error(Error::internal_error().data(error));
                    }
                    sessions
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .remove(&id);
                    responder.respond(CloseSessionResponse::new())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let sessions = sessions.clone();
                async move |request: SetSessionTitleRequest, responder, _connection| {
                    let id = request.session_id.to_string();
                    let Some(binding) = sessions
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .get(&id)
                        .cloned()
                    else {
                        return responder.respond_with_error(Error::invalid_params().data(
                            "unknown ACP session",
                        ));
                    };
                    let title = request.title.trim();
                    if title.is_empty() {
                        return responder.respond_with_error(Error::invalid_params().data(
                            "session title cannot be empty",
                        ));
                    }
                    let renamed = match binding.client
                        .attach_session(binding.daemon_session, binding.permission_mode)
                        .rename(title)
                        .await
                    {
                        Ok(session) => session,
                        Err(error) => return responder.respond_with_error(Error::invalid_params().data(error)),
                    };
                    responder.respond(SetSessionTitleResponse::new(renamed))
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let sessions = sessions.clone();
                let ipc = Arc::clone(&ipc);
                let snapshots = Arc::clone(&snapshots);
                async move |request: NewSessionRequest, responder, _connection| {
                    if !request.additional_directories.is_empty()
                        || !request.mcp_servers.is_empty()
                        || request.system_prompt.is_some()
                    {
                        return responder.respond_with_error(Error::invalid_params().data(
                            "Picogent ACP accepts only the workspace root and uses workspace-configured MCP servers and instructions; configure them in Picogent first",
                        ));
                    }
                    let workspace = match canonical_workspace(&request.cwd) {
                        Ok(path) => path,
                        Err(error) => return responder.respond_with_error(Error::invalid_params().data(error)),
                    };
                    let client = WorkspaceClient::new(
                        workspace.to_string_lossy().into_owned(),
                        Arc::clone(&ipc),
                        Arc::clone(&snapshots),
                    );
                    if let Err(error) = client.reload().await {
                        return responder.respond_with_error(Error::internal_error().data(error));
                    }
                    match client.create_session().await {
                        Ok(session) => {
                            let id = session.id.clone();
                            sessions.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(
                                id.clone(),
                                SessionBinding {
                                    daemon_session: id.clone(),
                                    permission_mode: session.permission_mode,
                                    client,
                                },
                            );
                            responder.respond(
                                NewSessionResponse::new(id).modes(acp_mode_state("terminal")),
                            )
                        }
                        Err(error) => responder.respond_with_error(Error::internal_error().data(error)),
                    }
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let sessions = sessions.clone();
                let ipc = Arc::clone(&ipc);
                let snapshots = Arc::clone(&snapshots);
                async move |request: LoadSessionRequest, responder, connection: ConnectionTo<Client>| {
                    if !request.additional_directories.is_empty()
                        || !request.mcp_servers.is_empty()
                        || request.system_prompt.is_some()
                    {
                        return responder.respond_with_error(Error::invalid_params().data(
                            "Picogent ACP loads only the workspace root and daemon-owned session configuration, including workspace-configured MCP servers",
                        ));
                    }
                    let workspace = match canonical_workspace(&request.cwd) {
                        Ok(path) => path,
                        Err(error) => return responder.respond_with_error(Error::invalid_params().data(error)),
                    };
                    let workspace_client = WorkspaceClient::new(
                        workspace.to_string_lossy().into_owned(),
                        Arc::clone(&ipc),
                        Arc::clone(&snapshots),
                    );
                    if let Err(error) = workspace_client.reload().await {
                        return responder.respond_with_error(Error::internal_error().data(error));
                    }
                    let id = request.session_id.to_string();
                    let transcript = match workspace_client.attach_session(id.clone(), "terminal").transcript(1000).await {
                        Ok(transcript) => transcript,
                        Err(error) => return responder.respond_with_error(Error::invalid_params().data(error)),
                    };
                    if transcript.pointer("/session/id").and_then(Value::as_str) != Some(id.as_str()) {
                        return responder.respond_with_error(Error::invalid_params().data(
                            "daemon returned a transcript for a different session",
                        ));
                    }
                    let permission_mode = transcript
                        .pointer("/session/permission_mode")
                        .and_then(Value::as_str)
                        .and_then(acp_mode_from_persisted)
                        .unwrap_or("terminal")
                        .to_owned();
                    let returned = transcript.get("messages").and_then(Value::as_array).map_or(0, Vec::len);
                    let total = transcript.get("message_count").and_then(Value::as_u64).unwrap_or(returned as u64);
                    if total > returned as u64 {
                        return responder.respond_with_error(Error::invalid_params().data(
                            "ACP session loading is limited to 1,000 transcript messages; use a shorter Picogent session",
                        ));
                    }
                    let updates = match loaded_session_updates(&transcript) {
                        Ok(updates) => updates,
                        Err(error) => return responder.respond_with_error(Error::internal_error().data(error)),
                    };
                    for update in updates {
                        if let Err(error) = connection.send_notification(SessionNotification::new(id.clone(), update)) {
                            return responder.respond_with_error(Error::internal_error().data(error.to_string()));
                        }
                    }
                    sessions.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(
                        id.clone(),
                        SessionBinding {
                            daemon_session: id,
                            permission_mode: permission_mode.clone(),
                            client: workspace_client,
                        },
                    );
                    responder.respond(
                        LoadSessionResponse::new().modes(acp_mode_state(&permission_mode)),
                    )
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let sessions = sessions.clone();
                let ipc = Arc::clone(&ipc);
                let snapshots = Arc::clone(&snapshots);
                async move |request: ResumeSessionRequest, responder, _connection| {
                    if !request.additional_directories.is_empty()
                        || !request.mcp_servers.is_empty()
                        || request.system_prompt.is_some()
                    {
                        return responder.respond_with_error(Error::invalid_params().data(
                            "Picogent ACP resumes only the workspace root and daemon-owned session configuration, including workspace-configured MCP servers",
                        ));
                    }
                    let workspace = match canonical_workspace(&request.cwd) {
                        Ok(path) => path,
                        Err(error) => {
                            return responder.respond_with_error(
                                Error::invalid_params().data(error),
                            );
                        }
                    };
                    let workspace_client = WorkspaceClient::new(
                        workspace.to_string_lossy().into_owned(),
                        Arc::clone(&ipc),
                        Arc::clone(&snapshots),
                    );
                    if let Err(error) = workspace_client.reload().await {
                        return responder.respond_with_error(Error::internal_error().data(error));
                    }
                    let id = request.session_id.to_string();
                    let transcript = match workspace_client.attach_session(id.clone(), "terminal").transcript(1).await {
                        Ok(transcript) => transcript,
                        Err(error) => {
                            return responder.respond_with_error(
                                Error::invalid_params().data(error),
                            );
                        }
                    };
                    if transcript.pointer("/session/id").and_then(Value::as_str)
                        != Some(id.as_str())
                    {
                        return responder.respond_with_error(Error::invalid_params().data(
                            "daemon returned a transcript for a different session",
                        ));
                    }
                    let permission_mode = transcript
                        .pointer("/session/permission_mode")
                        .and_then(Value::as_str)
                        .and_then(acp_mode_from_persisted)
                        .unwrap_or("terminal")
                        .to_owned();
                    sessions
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .insert(
                            id.clone(),
                            SessionBinding {
                                daemon_session: id,
                                permission_mode: permission_mode.clone(),
                                client: workspace_client,
                            },
                        );
                    responder.respond(
                        ResumeSessionResponse::new().modes(acp_mode_state(&permission_mode)),
                    )
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let sessions = sessions.clone();
                async move |request: SetSessionModeRequest, responder, _connection| {
                    let id = request.session_id.to_string();
                    let requested_id = request.mode_id.to_string();
                    let Some(permission_mode) = acp_permission_mode(&requested_id) else {
                        return responder.respond_with_error(Error::invalid_params().data(
                            format!("unsupported Picogent session mode `{requested_id}`"),
                        ));
                    };
                    let binding = sessions
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .get(&id)
                        .cloned();
                    let Some(mut binding) = binding else {
                        return responder.respond_with_error(Error::invalid_params().data(
                            "unknown ACP session",
                        ));
                    };
                    let mut session = binding.client.attach_session(
                        binding.daemon_session.clone(),
                        binding.permission_mode.clone(),
                    );
                    if let Err(error) = session.set_mode(permission_mode).await {
                        return responder.respond_with_error(Error::internal_error().data(error));
                    }
                    binding.permission_mode = permission_mode.to_owned();
                    sessions
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .insert(id, binding);
                    responder.respond(SetSessionModeResponse::new())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let sessions = sessions.clone();
                let supports_question_forms = supports_question_forms.clone();
                async move |request: PromptRequest, responder, connection: ConnectionTo<Client>| {
                    let Some(binding) = sessions
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .get(&request.session_id.to_string())
                        .cloned()
                    else {
                        return responder.respond_with_error(Error::invalid_params().data("unknown ACP session"));
                    };
                    let input = match prompt_input(request.prompt) {
                        Ok(input) => input,
                        Err(error) => return responder.respond_with_error(Error::invalid_params().data(error)),
                    };
                    let session_id = request.session_id.to_string();
                    let prompt_connection = connection.clone();
                    let supports_question_forms = supports_question_forms.load(Ordering::Acquire);
                    let spawn = connection.spawn(async move {
                        let response = run_prompt(
                            &binding,
                            session_id,
                            input,
                            &prompt_connection,
                            supports_question_forms,
                        )
                        .await;
                        responder.respond_with_result(response)
                    });
                    spawn?;
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            {
                let sessions = sessions.clone();
                async move |notification: CancelNotification, _connection| {
                    let key = notification.session_id.to_string();
                    let Some(binding) = sessions
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .get(&key)
                        .cloned()
                    else { return Ok(()); };
                    let _ = binding
                        .client
                        .attach_session(binding.daemon_session, binding.permission_mode)
                        .interrupt()
                        .await;
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_to(Stdio::new())
        .await
        .map_err(|error| error.to_string())
}

fn agent_capabilities() -> AgentCapabilities {
    AgentCapabilities::new()
        .load_session(true)
        .session_capabilities(
            SessionCapabilities::new()
                .list(SessionListCapabilities::new())
                .delete(SessionDeleteCapabilities::new())
                .resume(SessionResumeCapabilities::new())
                .close(SessionCloseCapabilities::new())
                .title(SessionTitleCapabilities::new()),
        )
        .prompt_capabilities(PromptCapabilities::new().image(true))
}

fn acp_permission_mode(mode_id: &str) -> Option<&'static str> {
    match mode_id {
        "interactive" => Some("terminal"),
        "auto" => Some("auto"),
        "deny" => Some("deny"),
        "bypass" => Some("bypass"),
        _ => None,
    }
}

fn parse_session_list_cursor(cursor: Option<&str>) -> Result<usize, String> {
    let Some(cursor) = cursor else { return Ok(0) };
    let offset = cursor
        .parse::<usize>()
        .map_err(|_| "invalid Picogent ACP session list cursor".to_string())?;
    if offset > SESSION_LIST_MAX_OFFSET || offset % SESSION_LIST_PAGE_SIZE != 0 {
        return Err("Picogent ACP session list cursor is out of bounds".into());
    }
    Ok(offset)
}

fn next_session_list_cursor(offset: usize, has_more: bool) -> Option<String> {
    let next = offset.checked_add(SESSION_LIST_PAGE_SIZE)?;
    (has_more && next <= SESSION_LIST_MAX_OFFSET).then(|| next.to_string())
}

fn acp_mode_from_persisted(mode: &str) -> Option<&'static str> {
    match mode {
        "prompt" | "terminal" => Some("terminal"),
        "auto_accept" | "auto" => Some("auto"),
        "deny_all" | "deny" => Some("deny"),
        "bypass" => Some("bypass"),
        _ => None,
    }
}

fn acp_mode_id(mode: &str) -> &'static str {
    match mode {
        "auto" | "auto_accept" => "auto",
        "deny" | "deny_all" => "deny",
        "bypass" => "bypass",
        _ => "interactive",
    }
}

fn acp_mode_state(mode: &str) -> SessionModeState {
    SessionModeState::new(
        SessionModeId::new(acp_mode_id(mode)),
        vec![
            SessionMode::new("interactive", "Interactive")
                .description("Ask the connected editor to approve permission requests"),
            SessionMode::new("auto", "Auto")
                .description("Automatically approve permission requests subject to policy"),
            SessionMode::new("deny", "Deny").description("Deny operations that require permission"),
            SessionMode::new("bypass", "YOLO")
                .description("Skip tool permission checks for this session"),
        ],
    )
}

fn negotiate_protocol_version(requested: ProtocolVersion) -> ProtocolVersion {
    if requested == ProtocolVersion::V1 { requested } else { ProtocolVersion::V1 }
}

#[cfg(feature = "legacy-discovery")]
fn current_ipc_client(policy: DaemonEndpointPolicy) -> IpcClient {
    #[cfg(unix)]
    {
        IpcClient::new(
            picogent_client::paths::state_dir().join("runtime").join("daemon.sock"),
            Some(picogent_client::paths::system_socket_path()),
            policy,
        )
    }
    #[cfg(windows)]
    {
        use std::hash::{Hash, Hasher};

        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        picogent_client::paths::state_dir().hash(&mut hasher);
        let pipe = format!(r"\\.\pipe\picogent-{:016x}", hasher.finish());
        IpcClient::new(pipe, None, policy)
    }
    #[cfg(not(any(unix, windows)))]
    {
        IpcClient::new("daemon.sock", None, DaemonEndpointPolicy::PerUser)
    }
}

fn canonical_workspace(path: &Path) -> Result<PathBuf, String> {
    let canonical = std::fs::canonicalize(path)
        .map_err(|error| format!("cannot resolve ACP workspace: {error}"))?;
    if !canonical.is_dir() {
        return Err("ACP workspace must be a directory".into());
    }
    Ok(canonical)
}

fn loaded_session_updates(transcript: &Value) -> Result<Vec<SessionUpdate>, String> {
    let messages = transcript
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| "daemon transcript omitted its messages".to_owned())?;
    let mut updates = Vec::new();
    for entry in messages {
        let message = entry
            .get("message")
            .ok_or_else(|| "daemon transcript contained an invalid message".to_owned())?;
        let role = message.get("role").and_then(Value::as_str).unwrap_or_default();
        let parts =
            entry.get("parts").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
        for part in parts {
            match part.get("kind").and_then(Value::as_str).unwrap_or_default() {
                "text" => {
                    let Some(text) =
                        part.get("text").and_then(Value::as_str).filter(|text| !text.is_empty())
                    else {
                        continue;
                    };
                    let update = match role {
                        "user" => SessionUpdate::UserMessageChunk(ContentChunk::new(
                            ContentBlock::Text(TextContent::new(text)),
                        )),
                        "assistant" => SessionUpdate::AgentMessageChunk(ContentChunk::new(
                            ContentBlock::Text(TextContent::new(text)),
                        )),
                        _ => continue,
                    };
                    updates.push(update);
                }
                "tool" if role == "assistant" => {
                    let call_id = part
                        .get("tool_call_id")
                        .and_then(Value::as_str)
                        .or_else(|| part.get("id").and_then(Value::as_str))
                        .unwrap_or("unknown-tool-call")
                        .to_owned();
                    let name =
                        part.get("tool_name").and_then(Value::as_str).unwrap_or("tool").to_owned();
                    let status =
                        match part.get("tool_status").and_then(Value::as_str).unwrap_or_default() {
                            "pending" => ToolCallStatus::Pending,
                            "running" => ToolCallStatus::InProgress,
                            "error" => ToolCallStatus::Failed,
                            _ => ToolCallStatus::Completed,
                        };
                    let raw_input =
                        part.get("tool_input").and_then(Value::as_str).and_then(|input| {
                            serde_json::from_str(input)
                                .ok()
                                .or_else(|| Some(Value::String(input.to_owned())))
                        });
                    let output = part
                        .get("tool_error")
                        .and_then(Value::as_str)
                        .or_else(|| part.get("tool_output").and_then(Value::as_str));
                    let content = output
                        .filter(|output| !output.is_empty())
                        .map(|output| {
                            vec![ToolCallContent::from(ContentBlock::Text(TextContent::new(
                                bounded_acp_text(output),
                            )))]
                        })
                        .unwrap_or_default();
                    let raw_output = output.map(|output| Value::String(bounded_acp_text(output)));
                    let call = ToolCall::new(call_id, name.clone())
                        .name(name)
                        .status(status)
                        .raw_input(raw_input)
                        .raw_output(raw_output)
                        .content(content);
                    updates.push(SessionUpdate::ToolCall(call));
                }
                _ => {}
            }
        }
    }
    Ok(updates)
}

fn tool_call_started_update(data: &Value) -> Option<SessionUpdate> {
    let id = data.get("id").and_then(Value::as_str)?.to_owned();
    let name = data.get("name").and_then(Value::as_str).unwrap_or("tool").to_owned();
    let input = data.get("input").cloned();
    Some(SessionUpdate::ToolCall(
        ToolCall::new(id, name.clone())
            .name(name)
            .kind(ToolKind::Other)
            .status(ToolCallStatus::InProgress)
            .raw_input(input),
    ))
}

fn tool_call_result_update(part: &Value) -> Option<SessionUpdate> {
    if part.get("kind").and_then(Value::as_str) != Some("tool") {
        return None;
    }
    let id = part
        .get("tool_call_id")
        .and_then(Value::as_str)
        .or_else(|| part.get("id").and_then(Value::as_str))?
        .to_owned();
    let name = part.get("tool_name").and_then(Value::as_str).unwrap_or("tool").to_owned();
    let status = match part.get("tool_status").and_then(Value::as_str).unwrap_or_default() {
        "pending" => ToolCallStatus::Pending,
        "running" => ToolCallStatus::InProgress,
        "error" => ToolCallStatus::Failed,
        _ => ToolCallStatus::Completed,
    };
    let output = part
        .get("tool_error")
        .and_then(Value::as_str)
        .or_else(|| part.get("tool_output").and_then(Value::as_str));
    let content = output.filter(|output| !output.is_empty()).map(|output| {
        vec![ToolCallContent::from(ContentBlock::Text(TextContent::new(bounded_acp_text(output))))]
    });
    let raw_input = part.get("tool_input").and_then(Value::as_str).map(|input| {
        serde_json::from_str(input).unwrap_or_else(|_| Value::String(input.to_owned()))
    });
    let raw_output = output.map(|output| Value::String(bounded_acp_text(output)));
    Some(SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
        id,
        ToolCallUpdateFields::new()
            .name(name.clone())
            .title(name)
            .status(status)
            .raw_input(raw_input)
            .raw_output(raw_output)
            .content(content),
    )))
}

fn bounded_acp_text(text: &str) -> String {
    const MAX_CHARS: usize = 32_768;
    let mut characters = text.chars();
    let mut bounded = characters.by_ref().take(MAX_CHARS).collect::<String>();
    if characters.next().is_some() {
        bounded.push_str("\n… output truncated in ACP");
    }
    bounded
}

fn prompt_input(blocks: Vec<ContentBlock>) -> Result<Value, String> {
    const MAX_IMAGE_BYTES: usize = 16 * 1024 * 1024;
    const MAX_TOTAL_IMAGE_BYTES: usize = 32 * 1024 * 1024;
    let mut text = String::new();
    let mut attachments = Vec::new();
    let mut image_bytes = 0usize;
    for block in blocks {
        match block {
            ContentBlock::Text(block) => text.push_str(&block.text),
            ContentBlock::ResourceLink(link) => {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&format!("[context resource: {} ({})]", link.name, link.uri));
            }
            ContentBlock::Image(image) => {
                if !is_image_mime_type(&image.mime_type) {
                    return Err("ACP image blocks must use an image MIME type".into());
                }
                if image.data.is_empty() || image.data.len() > MAX_IMAGE_BYTES {
                    return Err("ACP image data is empty or exceeds the 16 MiB limit".into());
                }
                let decoded_size = base64::engine::general_purpose::STANDARD
                    .decode(&image.data)
                    .map_err(|_| "ACP image data is not valid base64".to_owned())?
                    .len();
                image_bytes = image_bytes
                    .checked_add(decoded_size)
                    .filter(|size| *size <= MAX_TOTAL_IMAGE_BYTES)
                    .ok_or_else(|| "ACP prompt images exceed the 32 MiB total limit".to_owned())?;
                attachments.push(serde_json::json!({
                    "type": "image",
                    "mime": image.mime_type,
                    "data": format!("data:{};base64,{}", image.mime_type, image.data),
                }));
            }
            _ => {
                return Err(
                    "Picogent ACP supports text, image, and resource-link prompt blocks".into()
                );
            }
        }
    }
    if text.trim().is_empty() && attachments.is_empty() {
        return Err("ACP prompt must include text or an image".into());
    }
    Ok(serde_json::json!({"text": text, "attachments": attachments}))
}

fn is_image_mime_type(value: &str) -> bool {
    let Some((media_type, subtype)) = value.split_once('/') else {
        return false;
    };
    media_type.eq_ignore_ascii_case("image")
        && !subtype.is_empty()
        && subtype.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"!#$&^_.+-".contains(&byte))
}

async fn run_prompt(
    binding: &SessionBinding,
    acp_session_id: String,
    input: Value,
    connection: &ConnectionTo<Client>,
    supports_question_forms: bool,
) -> Result<PromptResponse, Error> {
    let session = binding
        .client
        .attach_session(binding.daemon_session.clone(), binding.permission_mode.clone());
    let after = session.cursor().await.map_err(|error| Error::internal_error().data(error))?;
    let (sender, mut receiver) =
        tokio::sync::mpsc::channel::<(String, Value)>(ACP_EVENT_BUFFER_CAPACITY);
    let event_overflow = Arc::new(AtomicBool::new(false));
    let follower_overflow = Arc::clone(&event_overflow);
    let follower_session = session.clone();
    let follower = AbortOnDropTask::new(tokio::spawn(async move {
        follower_session
            .follow(after, |status, event| {
                enqueue_follow_event(&sender, &follower_overflow, status, event)
            })
            .await
    }));
    match receiver.recv().await {
        Some((status, _)) if status == "attached" => {}
        Some((_, event)) => {
            follower.abort();
            return Err(Error::internal_error().data(
                event
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("could not attach to the Picogent session event stream")
                    .to_owned(),
            ));
        }
        None => {
            follower.abort();
            return Err(Error::internal_error().data("Picogent session event stream closed"));
        }
    }
    if let Err(error) = session.prompt(input).await {
        follower.abort();
        return Err(Error::internal_error().data(error));
    }
    let mut stop_reason = StopReason::EndTurn;
    while let Some((status, event)) = receiver.recv().await {
        if status == "gap" {
            return Err(Error::internal_error().data("Picogent event stream reported a gap"));
        }
        match event.get("type").and_then(Value::as_str).unwrap_or_default() {
            picogent_client::protocol::event_kind::TEXT_DELTA => {
                if let Some(delta) = event.pointer("/data/delta").and_then(Value::as_str)
                    && !delta.is_empty()
                {
                    connection
                        .send_notification(SessionNotification::new(
                            acp_session_id.clone(),
                            SessionUpdate::AgentMessageChunk(ContentChunk::new(
                                ContentBlock::Text(TextContent::new(delta)),
                            )),
                        ))
                        .map_err(|error| Error::internal_error().data(error.to_string()))?;
                }
            }
            picogent_client::protocol::event_kind::TOOL_CALLED => {
                let data = event.get("data").cloned().unwrap_or(Value::Null);
                if let Some(update) = tool_call_started_update(&data) {
                    connection
                        .send_notification(SessionNotification::new(acp_session_id.clone(), update))
                        .map_err(|error| Error::internal_error().data(error.to_string()))?;
                }
            }
            picogent_client::protocol::event_kind::MESSAGE_PART_UPDATED => {
                let data = event.get("data").cloned().unwrap_or(Value::Null);
                if let Some(update) = tool_call_result_update(&data) {
                    connection
                        .send_notification(SessionNotification::new(acp_session_id.clone(), update))
                        .map_err(|error| Error::internal_error().data(error.to_string()))?;
                }
            }
            picogent_client::protocol::event_kind::PERMISSION_ASKED => {
                let data = event.get("data").cloned().unwrap_or(Value::Null);
                let Some(id) = data.get("id").and_then(Value::as_str).filter(|id| !id.is_empty())
                else {
                    return Err(
                        Error::internal_error().data("permission event omitted its request id")
                    );
                };
                let reply = match request_permission(connection, &acp_session_id, &data).await {
                    Ok(reply) => reply,
                    Err(error) => {
                        let _ = session.reply_permission(id, "reject").await;
                        return Err(error);
                    }
                };
                let _ = session.reply_permission(id, daemon_permission_choice(&reply)).await;
            }
            picogent_client::protocol::event_kind::QUESTION_ASKED => {
                let data = event.get("data").cloned().unwrap_or(Value::Null);
                let interaction_id = data.get("id").and_then(Value::as_str).unwrap_or_default();
                if interaction_id.is_empty() {
                    return Err(Error::internal_error().data("question event omitted its id"));
                }
                let answers = if supports_question_forms {
                    request_question_answers(connection, &acp_session_id, &data).await?
                } else {
                    None
                };
                let question_cancelled = answers.is_none();
                let outcome = interaction_answer_value(answers);
                session
                    .answer_interaction(interaction_id, outcome)
                    .await
                    .map_err(|error| Error::internal_error().data(error))?;
                if !supports_question_forms || question_cancelled {
                    let reason = if supports_question_forms {
                        "The ACP question was cancelled."
                    } else {
                        "This ACP client does not support form elicitation; the question was cancelled."
                    };
                    connection
                        .send_notification(SessionNotification::new(
                            acp_session_id.clone(),
                            SessionUpdate::AgentMessageChunk(ContentChunk::new(
                                ContentBlock::Text(TextContent::new(reason)),
                            )),
                        ))
                        .map_err(|error| Error::internal_error().data(error.to_string()))?;
                }
            }
            picogent_client::protocol::event_kind::SESSION_EXECUTION_INTERRUPTED => {
                stop_reason = StopReason::Cancelled
            }
            picogent_client::protocol::event_kind::SESSION_EXECUTION_FAILED => {
                stop_reason = StopReason::Refusal;
            }
            _ => {}
        }
        if is_terminal_event(&event) {
            break;
        }
    }
    if event_overflow.load(Ordering::Acquire) {
        return Err(Error::internal_error().data(
            "Picogent event stream exceeded the ACP consumer buffer; reconnect and resume the session",
        ));
    }
    match follower.join().await {
        Ok(Ok(_)) => Ok(PromptResponse::new(stop_reason)),
        Ok(Err(error)) => Err(Error::internal_error().data(error)),
        Err(error) => Err(Error::internal_error().data(error.to_string())),
    }
}

async fn request_question_answers(
    connection: &ConnectionTo<Client>,
    session_id: &str,
    data: &Value,
) -> Result<Option<Vec<String>>, Error> {
    let Some(questions) = data.get("questions").and_then(Value::as_array) else {
        return Ok(None);
    };
    if questions.is_empty() {
        return Ok(None);
    }
    let (request, fields) = question_form_request(session_id, questions)?;
    let response = connection.send_request(request).block_task().await?;
    let ElicitationAction::Accept(accepted) = response.action else {
        return Ok(None);
    };
    let content = accepted.content.unwrap_or_default();
    let mut answers = Vec::new();
    for (key, multiple) in fields {
        let Some(value) = content.get(&key) else {
            continue;
        };
        let value = match value {
            agent_client_protocol::v1::schema::ElicitationContentValue::String(value) => {
                value.clone()
            }
            agent_client_protocol::v1::schema::ElicitationContentValue::StringArray(values) => {
                values.join("\n")
            }
            value => serde_json::to_string(value)
                .map_err(|error| Error::internal_error().data(error.to_string()))?,
        };
        if multiple {
            answers.extend(
                value.lines().map(str::trim).filter(|answer| !answer.is_empty()).map(str::to_owned),
            );
        } else if !value.trim().is_empty() {
            answers.push(value);
        }
    }
    if answers.is_empty() { Ok(None) } else { Ok(Some(answers)) }
}

fn question_form_request(
    session_id: &str,
    questions: &[Value],
) -> Result<(CreateElicitationRequest, Vec<(String, bool)>), Error> {
    let mut properties = serde_json::Map::new();
    let mut required = Vec::new();
    let mut fields = Vec::new();
    let mut messages = Vec::new();
    for (index, question) in questions.iter().enumerate() {
        let key = format!("answer_{}", index + 1);
        let prompt =
            question.get("question").and_then(Value::as_str).unwrap_or("Please provide an answer.");
        let title = question
            .get("header")
            .and_then(Value::as_str)
            .filter(|header| !header.trim().is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("Question {}", index + 1));
        let multiple = question.get("multiple").and_then(Value::as_bool).unwrap_or(false);
        let suggestions = question
            .get("options")
            .and_then(Value::as_array)
            .map(|options| {
                options
                    .iter()
                    .filter_map(|option| {
                        let label = option.get("label")?.as_str()?;
                        let description = option.get("description").and_then(Value::as_str);
                        Some(match description {
                            Some(description) if !description.is_empty() => {
                                format!("{label} — {description}")
                            }
                            _ => label.to_owned(),
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let description = if multiple {
            format!("{prompt} Enter multiple answers on separate lines.")
        } else {
            prompt.to_owned()
        };
        let description = if suggestions.is_empty() {
            description
        } else {
            format!(
                "{description} Suggested answers (you may enter another): {}",
                suggestions.join("; ")
            )
        };
        properties.insert(
            key.clone(),
            serde_json::json!({"type": "string", "title": title, "description": description}),
        );
        required.push(key.clone());
        fields.push((key, multiple));
        messages.push(format!("{title}: {prompt}"));
    }
    let schema: ElicitationSchema = serde_json::from_value(serde_json::json!({
        "type": "object",
        "title": "Picogent question",
        "description": messages.join("\n"),
        "properties": properties,
        "required": required,
    }))
    .map_err(|error| Error::internal_error().data(error.to_string()))?;
    let request = CreateElicitationRequest::new(
        ElicitationFormMode::new(ElicitationSessionScope::new(session_id.to_owned()), schema),
        messages.join("\n"),
    );
    Ok((request, fields))
}

async fn request_permission(
    connection: &ConnectionTo<Client>,
    session_id: &str,
    data: &Value,
) -> Result<String, Error> {
    let id = data.get("id").and_then(Value::as_str).unwrap_or_default();
    let action = data.get("action").and_then(Value::as_str).unwrap_or("tool");
    let message = data.get("message").and_then(Value::as_str).unwrap_or(action);
    let options = vec![
        PermissionOption::new("once", "Allow once", PermissionOptionKind::AllowOnce),
        PermissionOption::new("always", "Allow always", PermissionOptionKind::AllowAlways),
        PermissionOption::new("reject", "Reject", PermissionOptionKind::RejectOnce),
    ];
    let call = ToolCallUpdate::new(
        ToolCallId::new(id.to_owned()),
        ToolCallUpdateFields::new()
            .kind(ToolKind::Other)
            .status(ToolCallStatus::Pending)
            .title(message.to_owned())
            .name(action.to_owned())
            .raw_input(Some(data.clone())),
    );
    let response = connection
        .send_request(RequestPermissionRequest::new(session_id.to_owned(), call, options))
        .block_task()
        .await?;
    match response.outcome {
        RequestPermissionOutcome::Selected(SelectedPermissionOutcome { option_id, .. }) => {
            Ok(option_id.to_string())
        }
        RequestPermissionOutcome::Cancelled => Ok("reject".into()),
        _ => Ok("reject".into()),
    }
}

fn daemon_permission_choice(acp_option_id: &str) -> &'static str {
    match acp_option_id {
        "once" => "once",
        "always" => "always",
        _ => "reject",
    }
}

fn is_terminal_event(event: &Value) -> bool {
    matches!(
        event.get("type").and_then(Value::as_str),
        Some(picogent_client::protocol::event_kind::SESSION_EXECUTION_SUCCEEDED)
            | Some(picogent_client::protocol::event_kind::SESSION_EXECUTION_FAILED)
            | Some(picogent_client::protocol::event_kind::SESSION_EXECUTION_INTERRUPTED)
    )
}

fn interaction_answer_value(answers: Option<Vec<String>>) -> Value {
    answers.map_or_else(
        || serde_json::json!({"kind": "cancelled"}),
        |answers| serde_json::json!({"kind": "answered", "answers": answers}),
    )
}

#[cfg(test)]
mod tests {
    use super::{
        acp_mode_from_persisted, acp_mode_id, acp_mode_state, acp_permission_mode,
        agent_capabilities, bounded_acp_text, daemon_permission_choice, enqueue_follow_event,
        interaction_answer_value, is_terminal_event, loaded_session_updates,
        negotiate_protocol_version, next_session_list_cursor, parse_session_list_cursor,
        prompt_input, question_form_request, tool_call_result_update, tool_call_started_update,
    };
    use agent_client_protocol::schema::ProtocolVersion;
    use agent_client_protocol::v1::schema::{
        ContentBlock, ImageContent, ResourceLink, TextContent,
    };
    use serde_json::json;

    #[test]
    fn initialization_advertises_supported_session_and_image_features_only() {
        let capabilities = serde_json::to_value(agent_capabilities()).expect("capabilities");
        assert_eq!(capabilities["loadSession"], true);
        assert!(capabilities["sessionCapabilities"]["list"].is_object());
        assert!(capabilities["sessionCapabilities"]["delete"].is_object());
        assert!(capabilities["sessionCapabilities"]["resume"].is_object());
        assert!(capabilities["sessionCapabilities"]["close"].is_object());
        assert!(capabilities["sessionCapabilities"]["title"].is_object());
        assert_eq!(capabilities["promptCapabilities"]["image"], true);
        assert_eq!(capabilities["promptCapabilities"]["audio"], false);
        assert_eq!(capabilities["promptCapabilities"]["embeddedContext"], false);
        assert_eq!(capabilities["mcpCapabilities"]["http"], false);
        assert_eq!(capabilities["mcpCapabilities"]["sse"], false);
        assert!(capabilities["mcpCapabilities"].get("stdio").is_none());
    }

    #[test]
    fn initialization_selects_v1_and_falls_back_for_unsupported_versions() {
        assert_eq!(negotiate_protocol_version(ProtocolVersion::V1), ProtocolVersion::V1);
        assert_eq!(negotiate_protocol_version(ProtocolVersion::V0), ProtocolVersion::V1);
        assert_eq!(negotiate_protocol_version(ProtocolVersion::from(2_u16)), ProtocolVersion::V1);
    }

    #[test]
    fn session_list_cursors_are_bounded_page_offsets() {
        assert_eq!(parse_session_list_cursor(None), Ok(0));
        assert_eq!(parse_session_list_cursor(Some("200")), Ok(200));
        assert!(parse_session_list_cursor(Some("not-a-cursor")).is_err());
        assert!(parse_session_list_cursor(Some("101")).is_err());
        assert!(parse_session_list_cursor(Some("1000001")).is_err());
        assert_eq!(next_session_list_cursor(0, true), Some("100".into()));
        assert_eq!(next_session_list_cursor(1_000_000, true), None);
        assert_eq!(next_session_list_cursor(999_900, false), None);
    }

    #[test]
    fn session_modes_roundtrip_picogent_permission_modes() {
        for (id, persisted) in [
            ("interactive", "prompt"),
            ("auto", "auto_accept"),
            ("deny", "deny_all"),
            ("bypass", "bypass"),
        ] {
            let internal = acp_permission_mode(id).expect("advertised mode maps");
            assert_eq!(acp_mode_id(internal), id);
            assert_eq!(acp_mode_from_persisted(persisted), Some(internal));
            let state =
                serde_json::to_value(acp_mode_state(internal)).expect("mode state serializes");
            assert_eq!(state["currentModeId"], id);
            assert_eq!(state["availableModes"].as_array().unwrap().len(), 4);
        }
        assert!(acp_permission_mode("unknown").is_none());
        assert!(acp_mode_from_persisted("unknown").is_none());
    }

    #[test]
    fn prompt_input_preserves_text_and_formats_resource_links() {
        let prompt = prompt_input(vec![
            ContentBlock::Text(TextContent::new("Inspect this")),
            ContentBlock::ResourceLink(ResourceLink::new("notes", "file:///notes.md")),
        ])
        .expect("text and linked context are supported");
        assert_eq!(prompt["text"], "Inspect this\n[context resource: notes (file:///notes.md)]");
        assert!(prompt["attachments"].as_array().unwrap().is_empty());
    }

    #[test]
    fn prompt_input_accepts_images_and_validates_their_encoding() {
        let prompt =
            prompt_input(vec![ContentBlock::Image(ImageContent::new("aGVsbG8=", "image/png"))])
                .expect("image-only prompt is valid");
        assert_eq!(prompt["text"], "");
        assert_eq!(prompt["attachments"].as_array().unwrap().len(), 1);
        assert_eq!(prompt["attachments"][0]["mime"], "image/png");
        assert_eq!(prompt["attachments"][0]["data"], "data:image/png;base64,aGVsbG8=");
        assert_eq!(prompt["attachments"][0]["type"], "image");
        assert!(prompt_input(Vec::new()).is_err());
        assert!(prompt_input(vec![ContentBlock::Text(TextContent::new("  "))]).is_err());
        assert!(
            prompt_input(vec![ContentBlock::Image(ImageContent::new("bad", "image/png"))]).is_err()
        );
        assert!(
            prompt_input(vec![ContentBlock::Image(ImageContent::new("aGVsbG8=", "text/plain"))])
                .is_err()
        );
        assert!(
            prompt_input(vec![ContentBlock::Image(ImageContent::new(
                "aGVsbG8=",
                "image/png; charset=utf-8",
            ))])
            .is_err()
        );
    }

    #[test]
    fn terminal_event_detection_matches_execution_lifecycle() {
        assert!(is_terminal_event(&json!({"type": "session.execution.succeeded"})));
        assert!(is_terminal_event(&json!({"type": "session.execution.failed"})));
        assert!(is_terminal_event(&json!({"type": "session.execution.interrupted"})));
        assert!(!is_terminal_event(&json!({"type": "text.delta"})));
    }

    #[tokio::test]
    async fn slow_acp_consumer_is_bounded_and_stream_gap_is_reported() {
        let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
        let overflow = std::sync::atomic::AtomicBool::new(false);
        assert!(enqueue_follow_event(
            &sender,
            &overflow,
            "event",
            &json!({"type": "text.delta", "data": {"delta": "first"}}),
        ));
        assert!(!enqueue_follow_event(
            &sender,
            &overflow,
            "event",
            &json!({"type": "text.delta", "data": {"delta": "second"}}),
        ));
        assert!(overflow.load(std::sync::atomic::Ordering::Acquire));
        assert_eq!(
            receiver.recv().await.expect("buffer retains first event").1["data"]["delta"],
            "first"
        );
    }

    #[test]
    fn interaction_answer_uses_the_daemon_wire_shape() {
        assert_eq!(
            interaction_answer_value(Some(vec!["yes".into(), "details".into()])),
            serde_json::json!({"kind": "answered", "answers": ["yes", "details"]})
        );
        assert_eq!(interaction_answer_value(None), serde_json::json!({"kind": "cancelled"}));
    }

    #[test]
    fn editor_permission_choices_map_to_daemon_policy_replies() {
        assert_eq!(daemon_permission_choice("once"), "once");
        assert_eq!(daemon_permission_choice("always"), "always");
        assert_eq!(daemon_permission_choice("reject"), "reject");
        assert_eq!(daemon_permission_choice("unknown"), "reject");
    }

    #[test]
    fn question_forms_keep_answers_open_ended_and_preserve_multiple_fields() {
        let (request, fields) = question_form_request(
            "session-1",
            &[
                json!({"header": "Platform", "question": "Where should this run?"}),
                json!({"question": "Which checks?", "multiple": true}),
            ],
        )
        .expect("valid ACP form");
        let wire = serde_json::to_value(request).expect("serialize ACP request");
        assert_eq!(wire["sessionId"], "session-1");
        assert_eq!(wire["requestedSchema"]["properties"]["answer_1"]["title"], "Platform");
        assert_eq!(
            wire["requestedSchema"]["properties"]["answer_1"]["description"],
            "Where should this run?"
        );
        assert_eq!(
            wire["requestedSchema"]["properties"]["answer_2"]["description"],
            "Which checks? Enter multiple answers on separate lines."
        );
        assert_eq!(fields, vec![("answer_1".into(), false), ("answer_2".into(), true)]);
    }

    #[test]
    fn session_loading_replays_user_agent_and_tool_records() {
        let updates = loaded_session_updates(&json!({
            "messages": [
                {"message": {"role": "user"}, "parts": [
                    {"kind": "text", "text": "Fix the bug"}
                ]},
                {"message": {"role": "assistant"}, "parts": [
                    {"kind": "tool", "id": "part-1", "tool_call_id": "call-1", "tool_name": "read", "tool_input": "{\"path\":\"src/lib.rs\"}", "tool_output": "source", "tool_status": "completed"},
                    {"kind": "text", "text": "I found the issue."}
                ]},
                {"message": {"role": "system"}, "parts": [
                    {"kind": "text", "text": "internal metadata"}
                ]}
            ]
        }))
        .expect("valid transcript");
        let wire = updates
            .iter()
            .map(|update| serde_json::to_value(update).expect("serialize session update"))
            .collect::<Vec<_>>();
        assert_eq!(wire.len(), 3);
        assert_eq!(wire[0]["sessionUpdate"], "user_message_chunk");
        assert_eq!(wire[1]["sessionUpdate"], "tool_call");
        assert_eq!(wire[1]["toolCallId"], "call-1");
        assert_eq!(wire[1]["rawInput"]["path"], "src/lib.rs");
        assert_eq!(wire[2]["sessionUpdate"], "agent_message_chunk");
    }

    #[test]
    fn live_tool_events_map_to_bounded_acp_call_updates() {
        let started = tool_call_started_update(&json!({
            "id": "call-7",
            "name": "shell",
            "input": {"command": "cargo test"},
            "state": "running"
        }))
        .expect("tool start maps to ACP");
        let started = serde_json::to_value(started).expect("serialize start");
        assert_eq!(started["sessionUpdate"], "tool_call");
        assert_eq!(started["toolCallId"], "call-7");
        assert_eq!(started["status"], "in_progress");

        let finished = tool_call_result_update(&json!({
            "kind": "tool",
            "tool_call_id": "call-7",
            "tool_name": "shell",
            "tool_status": "error",
            "tool_error": "command failed"
        }))
        .expect("tool result maps to ACP");
        let finished = serde_json::to_value(finished).expect("serialize result");
        assert_eq!(finished["sessionUpdate"], "tool_call_update");
        assert_eq!(finished["toolCallId"], "call-7");
        assert_eq!(finished["status"], "failed");
        assert_eq!(finished["content"][0]["content"]["text"], "command failed");
        assert!(tool_call_result_update(&json!({"kind": "text"})).is_none());

        let bounded = bounded_acp_text(&"x".repeat(32_769));
        assert!(bounded.ends_with("… output truncated in ACP"));
    }
}
