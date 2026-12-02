//! The per-user local daemon endpoint.
//!
//! The per-user local RPC endpoint. Requests and responses use length-prefixed
//! JSON frames so later operations can share the same transport.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;

const PROTOCOL_VERSION: u16 = 1;
const MAX_FRAME_BYTES: usize = 4096;
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
struct Request {
    protocol: u16,
    operation: String,
    #[serde(default)]
    workspace: Option<String>,
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    session: Option<String>,
    #[serde(default)]
    after: Option<i64>,
}

#[derive(Serialize, Deserialize)]
struct Response {
    protocol: u16,
    status: String,
    version: String,
    pid: u32,
    #[serde(default)]
    data: serde_json::Value,
}

struct DaemonState {
    store: Arc<neurust_store::Store>,
    runtimes: tokio::sync::Mutex<
        std::collections::HashMap<
            (PathBuf, String),
            Arc<tokio::sync::OnceCell<Arc<crate::runtime::Runtime>>>,
        >,
    >,
}

impl DaemonState {
    fn new() -> Result<Self, String> {
        let identity = crate::identity::identity();
        let store = neurust_store::Store::open(&identity.paths().database)
            .map_err(|err| err.to_string())?;
        Ok(Self { store: Arc::new(store), runtimes: tokio::sync::Mutex::default() })
    }

    async fn runtime(
        &self,
        workspace: &str,
        mode: &str,
    ) -> Result<Arc<crate::runtime::Runtime>, String> {
        let workspace = std::fs::canonicalize(workspace)
            .map_err(|err| format!("cannot resolve workspace `{workspace}`: {err}"))?;
        if !workspace.is_dir() {
            return Err(format!("{} is not a directory", workspace.display()));
        }
        let front_end = match mode {
            "terminal" => crate::runtime::FrontEnd::Terminal,
            "deny" => crate::runtime::FrontEnd::Headless(neurust::permission::Mode::DenyAll),
            "auto" => crate::runtime::FrontEnd::Headless(neurust::permission::Mode::AutoAccept),
            "bypass" => crate::runtime::FrontEnd::Headless(neurust::permission::Mode::Bypass),
            other => return Err(format!("unknown daemon client mode `{other}`")),
        };
        let key = (workspace.clone(), mode.to_string());
        let cell = {
            let mut runtimes = self.runtimes.lock().await;
            Arc::clone(
                runtimes.entry(key).or_insert_with(|| Arc::new(tokio::sync::OnceCell::new())),
            )
        };
        let store = Arc::clone(&self.store);
        let runtime = cell
            .get_or_try_init(|| async move {
                crate::runtime::Runtime::with_shared_store(workspace, store, front_end)
                    .await
                    .map(Arc::new)
            })
            .await?;
        Ok(Arc::clone(runtime))
    }
}

#[cfg(unix)]
fn socket_path() -> PathBuf {
    crate::paths::state_dir().join("runtime").join("daemon.sock")
}

#[cfg(unix)]
pub async fn serve() -> Result<(), String> {
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};
    use tokio::net::UnixListener;

    let path = socket_path();
    let state = Arc::new(DaemonState::new()?);
    let parent =
        path.parent().ok_or_else(|| "daemon socket has no parent directory".to_string())?;
    std::fs::create_dir_all(parent)
        .map_err(|err| format!("cannot create daemon directory {}: {err}", parent.display()))?;
    std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))
        .map_err(|err| format!("cannot protect daemon directory {}: {err}", parent.display()))?;

    match std::fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.file_type().is_socket() => {
            match tokio::net::UnixStream::connect(&path).await {
                Ok(_) => return Err("picogent daemon is already accepting connections".to_string()),
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                    ) =>
                {
                    std::fs::remove_file(&path).map_err(|remove_err| {
                        format!("cannot remove stale daemon socket: {remove_err}")
                    })?;
                }
                Err(err) => {
                    return Err(format!("cannot determine whether daemon is running: {err}"));
                }
            }
        }
        Ok(_) => {
            return Err(format!("refusing to replace non-socket daemon path {}", path.display()));
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(format!("cannot inspect daemon socket {}: {err}", path.display())),
    }

    let listener = UnixListener::bind(&path)
        .map_err(|err| format!("cannot bind daemon socket {}: {err}", path.display()))?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
        .map_err(|err| format!("cannot protect daemon socket {}: {err}", path.display()))?;
    tracing::info!(socket = %path.display(), "daemon listening");

    let (shutdown, mut stopped) = tokio::sync::watch::channel(false);
    loop {
        tokio::select! {
            changed = stopped.changed() => {
                if changed.is_err() || *stopped.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                let (stream, _) = accepted.map_err(|err| format!("daemon accept failed: {err}"))?;
                let shutdown = shutdown.clone();
                let state = Arc::clone(&state);
                tokio::spawn(async move {
                    if let Err(err) = handle_unix_connection(stream, shutdown, state).await {
                        tracing::debug!(error = %err, "daemon client disconnected with an error");
                    }
                });
            }
        }
    }
    drop(listener);
    std::fs::remove_file(&path)
        .map_err(|err| format!("cannot remove daemon socket {}: {err}", path.display()))?;
    Ok(())
}

#[cfg(unix)]
async fn handle_unix_connection(
    stream: tokio::net::UnixStream,
    shutdown: tokio::sync::watch::Sender<bool>,
    state: Arc<DaemonState>,
) -> Result<(), String> {
    handle_connection(stream, shutdown, state).await
}

async fn handle_connection<S>(
    mut stream: S,
    shutdown: tokio::sync::watch::Sender<bool>,
    state: Arc<DaemonState>,
) -> Result<(), String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut length = [0_u8; 4];
    stream.read_exact(&mut length).await.map_err(|err| err.to_string())?;
    let length = u32::from_be_bytes(length) as usize;
    if length == 0 || length > MAX_FRAME_BYTES {
        return Err(format!("invalid request frame size {length}"));
    }
    let mut bytes = vec![0; length];
    stream.read_exact(&mut bytes).await.map_err(|err| err.to_string())?;
    let request: Request = serde_json::from_slice(&bytes).map_err(|err| err.to_string())?;
    let compatible = request.protocol == PROTOCOL_VERSION;
    let stopping = compatible && request.operation == "shutdown";
    let (status, data) = if !compatible {
        ("incompatible", serde_json::Value::Null)
    } else {
        match request.operation.as_str() {
            "health" => ("ok", serde_json::Value::Null),
            "shutdown" => ("stopping", serde_json::Value::Null),
            "workspace.open" => {
                let result = match (request.workspace.as_deref(), request.mode.as_deref()) {
                    (Some(workspace), Some(mode)) => {
                        state.runtime(workspace, mode).await.map(|runtime| {
                            serde_json::json!({
                                "workspace": runtime.cwd.to_string_lossy(),
                                "project": runtime.project,
                            })
                        })
                    }
                    _ => Err("workspace.open requires workspace and mode".to_string()),
                };
                match result {
                    Ok(data) => ("ok", data),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "sessions.list" => {
                let result = match (request.workspace.as_deref(), request.mode.as_deref()) {
                    (Some(workspace), Some(mode)) => {
                        let limit = request.limit.unwrap_or(10).min(1000);
                        state
                            .runtime(workspace, mode)
                            .await
                            .and_then(|runtime| {
                                runtime
                                    .store
                                    .sessions(&runtime.project, limit)
                                    .map_err(|err| err.to_string())
                            })
                            .and_then(|sessions| {
                                serde_json::to_value(sessions).map_err(|err| err.to_string())
                            })
                    }
                    _ => Err("sessions.list requires workspace and mode".to_string()),
                };
                match result {
                    Ok(data) if !data.is_null() => ("ok", data),
                    Ok(_) => ("error", serde_json::json!({"error": "could not encode sessions"})),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "session.read" => {
                let result = match (request.workspace.as_deref(), request.mode.as_deref()) {
                    (Some(workspace), Some(mode)) => {
                        let id = request.session.as_deref().unwrap_or_default();
                        state.runtime(workspace, mode).await.and_then(|runtime| {
                            let session = runtime
                                .store
                                .session(id)
                                .map_err(|err| err.to_string())?
                                .filter(|session| session.project_id == runtime.project)
                                .ok_or_else(|| format!("session `{id}` not found"))?;
                            let history = runtime
                                .store
                                .messages_with_parts(id, 10_000)
                                .map_err(|err| err.to_string())?;
                            let messages: Vec<_> = history
                                .iter()
                                .map(|entry| {
                                    serde_json::json!({
                                        "id": entry.message.id,
                                        "role": entry.message.role,
                                        "created": entry.message.created_at,
                                        "finish": entry.message.finish,
                                        "error": entry.message.error,
                                        "tokens": entry.message.tokens,
                                        "cost": entry.message.cost,
                                        "parts": entry.parts,
                                    })
                                })
                                .collect();
                            Ok(serde_json::json!({
                                "session": crate::commands::session_json(&session),
                                "duration": crate::commands::age(session.created_at, session.updated_at),
                                "messages": messages,
                            }))
                        })
                    }
                    _ => Err("session.read requires workspace and mode".to_string()),
                };
                match result {
                    Ok(data) => ("ok", data),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "session.replay" => {
                let result = match (
                    request.workspace.as_deref(),
                    request.mode.as_deref(),
                    request.session.as_deref(),
                ) {
                    (Some(workspace), Some(mode), Some(id)) => {
                        state.runtime(workspace, mode).await.and_then(|runtime| {
                            let session = runtime
                                .store
                                .session(id)
                                .map_err(|err| err.to_string())?
                                .filter(|session| session.project_id == runtime.project)
                                .ok_or_else(|| format!("session `{id}` not found"))?;
                            let page = runtime
                                .manager
                                .replay(&session.id, request.after.unwrap_or_default())
                                .map_err(|err| err.to_string())?;
                            serde_json::to_value(page).map_err(|err| err.to_string())
                        })
                    }
                    _ => Err("session.replay requires workspace, mode, and session".to_string()),
                };
                match result {
                    Ok(data) => ("ok", data),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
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
    let mut bytes = serde_json::to_vec(&response).map_err(|err| err.to_string())?;
    if bytes.len() > MAX_RESPONSE_BYTES {
        let response = Response {
            protocol: PROTOCOL_VERSION,
            status: "error".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            pid: std::process::id(),
            data: serde_json::json!({"error": "daemon response exceeds maximum frame size"}),
        };
        bytes = serde_json::to_vec(&response).map_err(|err| err.to_string())?;
    }
    stream.write_all(&(bytes.len() as u32).to_be_bytes()).await.map_err(|err| err.to_string())?;
    stream.write_all(&bytes).await.map_err(|err| err.to_string())?;
    stream.shutdown().await.map_err(|err| err.to_string())?;
    if stopping {
        let _ = shutdown.send(true);
    }
    Ok(())
}

#[cfg(unix)]
pub async fn status() -> Result<(), String> {
    let response = probe().await?;
    print_status(response);
    Ok(())
}

#[cfg(unix)]
pub async fn stop() -> Result<(), String> {
    let response = request("shutdown", None, None, None, None, None).await?;
    if response.protocol != PROTOCOL_VERSION || response.status != "stopping" {
        return Err(format!("daemon refused shutdown (status {})", response.status));
    }
    println!("picogent daemon is stopping (pid {})", response.pid);
    Ok(())
}

#[cfg(unix)]
async fn probe() -> Result<Response, String> {
    request("health", None, None, None, None, None).await
}

#[cfg(unix)]
async fn request(
    operation: &str,
    workspace: Option<&str>,
    mode: Option<&str>,
    limit: Option<usize>,
    session: Option<&str>,
    after: Option<i64>,
) -> Result<Response, String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixStream;

    let path = socket_path();
    let mut stream = UnixStream::connect(&path)
        .await
        .map_err(|err| format!("picogent daemon is not available at {}: {err}", path.display()))?;
    let bytes = encode_request(operation, workspace, mode, limit, session, after)?;
    stream.write_all(&(bytes.len() as u32).to_be_bytes()).await.map_err(|err| err.to_string())?;
    stream.write_all(&bytes).await.map_err(|err| err.to_string())?;
    let mut length = [0_u8; 4];
    stream.read_exact(&mut length).await.map_err(|err| err.to_string())?;
    let length = u32::from_be_bytes(length) as usize;
    if length == 0 || length > MAX_RESPONSE_BYTES {
        return Err(format!("invalid daemon response frame size {length}"));
    }
    let mut bytes = vec![0; length];
    stream.read_exact(&mut bytes).await.map_err(|err| err.to_string())?;
    let response: Response = serde_json::from_slice(&bytes).map_err(|err| err.to_string())?;
    if response.protocol != PROTOCOL_VERSION {
        return Err(format!("daemon protocol mismatch (server protocol {})", response.protocol));
    }
    Ok(response)
}

fn encode_request(
    operation: &str,
    workspace: Option<&str>,
    mode: Option<&str>,
    limit: Option<usize>,
    session: Option<&str>,
    after: Option<i64>,
) -> Result<Vec<u8>, String> {
    serde_json::to_vec(&Request {
        protocol: PROTOCOL_VERSION,
        operation: operation.to_string(),
        workspace: workspace.map(str::to_string),
        mode: mode.map(str::to_string),
        limit,
        session: session.map(str::to_string),
        after,
    })
    .map_err(|err| err.to_string())
}

#[cfg(windows)]
fn pipe_name() -> String {
    use std::hash::{Hash, Hasher};

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    crate::paths::state_dir().hash(&mut hasher);
    format!(r"\\.\pipe\picogent-{:016x}", hasher.finish())
}

#[cfg(windows)]
pub async fn serve() -> Result<(), String> {
    use tokio::net::windows::named_pipe::ServerOptions;

    let name = pipe_name();
    let state = Arc::new(DaemonState::new()?);
    let mut server = ServerOptions::new()
        .first_pipe_instance(true)
        .create(&name)
        .map_err(|err| format!("cannot create daemon pipe: {err}"))?;
    tracing::info!(pipe = %name, "daemon listening");
    let (shutdown, mut stopped) = tokio::sync::watch::channel(false);
    loop {
        tokio::select! {
            changed = stopped.changed() => {
                if changed.is_err() || *stopped.borrow() {
                    break;
                }
            }
            connected = server.connect() => {
                connected.map_err(|err| format!("daemon pipe accept failed: {err}"))?;
                let shutdown = shutdown.clone();
                let state = Arc::clone(&state);
                let connected = server;
                tokio::spawn(async move {
                    if let Err(err) = handle_connection(connected, shutdown, state).await {
                        tracing::debug!(error = %err, "daemon client disconnected with an error");
                    }
                });
                server = ServerOptions::new()
                    .create(&name)
                    .map_err(|err| format!("cannot create daemon pipe instance: {err}"))?;
            }
        }
    }
    Ok(())
}

#[cfg(windows)]
pub async fn status() -> Result<(), String> {
    let response = probe().await?;
    print_status(response);
    Ok(())
}

#[cfg(windows)]
pub async fn stop() -> Result<(), String> {
    let response = request("shutdown", None, None, None, None, None).await?;
    if response.protocol != PROTOCOL_VERSION || response.status != "stopping" {
        return Err(format!("daemon refused shutdown (status {})", response.status));
    }
    println!("picogent daemon is stopping (pid {})", response.pid);
    Ok(())
}

#[cfg(windows)]
async fn probe() -> Result<Response, String> {
    request("health", None, None, None, None, None).await
}

#[cfg(windows)]
async fn request(
    operation: &str,
    workspace: Option<&str>,
    mode: Option<&str>,
    limit: Option<usize>,
    session: Option<&str>,
    after: Option<i64>,
) -> Result<Response, String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::windows::named_pipe::ClientOptions;

    let name = pipe_name();
    let mut stream = ClientOptions::new()
        .open(&name)
        .map_err(|err| format!("picogent daemon is not available at {name}: {err}"))?;
    let bytes = encode_request(operation, workspace, mode, limit, session, after)?;
    stream.write_all(&(bytes.len() as u32).to_be_bytes()).await.map_err(|err| err.to_string())?;
    stream.write_all(&bytes).await.map_err(|err| err.to_string())?;
    let mut length = [0_u8; 4];
    stream.read_exact(&mut length).await.map_err(|err| err.to_string())?;
    let length = u32::from_be_bytes(length) as usize;
    if length == 0 || length > MAX_RESPONSE_BYTES {
        return Err(format!("invalid daemon response frame size {length}"));
    }
    let mut bytes = vec![0; length];
    stream.read_exact(&mut bytes).await.map_err(|err| err.to_string())?;
    let response: Response = serde_json::from_slice(&bytes).map_err(|err| err.to_string())?;
    if response.protocol != PROTOCOL_VERSION {
        return Err(format!("daemon protocol mismatch (server protocol {})", response.protocol));
    }
    Ok(response)
}

fn print_status(response: Response) {
    println!("picogent daemon {} is running (pid {})", response.version, response.pid);
}

/// Starts a detached daemon and waits for its protocol handshake.
pub async fn start() -> Result<(), String> {
    ensure_running().await?;
    let response = probe().await?;
    print_status(response);
    Ok(())
}

/// Connects to the daemon, launching it on first use.
pub async fn ensure_running() -> Result<(), String> {
    if probe().await.is_ok() {
        return Ok(());
    }

    let executable = std::env::current_exe()
        .map_err(|err| format!("cannot find the picogent executable: {err}"))?;
    let mut command = std::process::Command::new(executable);
    command
        .arg("__daemon")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(
            windows_sys::Win32::System::Threading::DETACHED_PROCESS
                | windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP,
        );
    }

    let _child = command.spawn().map_err(|err| format!("cannot start picogent daemon: {err}"))?;

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        match probe().await {
            Ok(_) => return Ok(()),
            Err(error) if tokio::time::Instant::now() >= deadline => {
                return Err(format!("picogent daemon did not become ready: {error}"));
            }
            Err(_) => tokio::time::sleep(std::time::Duration::from_millis(50)).await,
        }
    }
}

/// Reads the sessions for one workspace through the daemon's shared store.
pub async fn sessions(
    workspace: &std::path::Path,
    limit: usize,
) -> Result<Vec<neurust_store::Session>, String> {
    let response = request(
        "sessions.list",
        Some(&workspace.to_string_lossy()),
        Some("terminal"),
        Some(limit),
        None,
        None,
    )
    .await?;
    if response.protocol != PROTOCOL_VERSION || response.status != "ok" {
        return Err(response
            .data
            .get("error")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("daemon rejected sessions.list: {}", response.status)));
    }
    serde_json::from_value(response.data).map_err(|err| format!("invalid sessions response: {err}"))
}

pub async fn session(workspace: &std::path::Path, id: &str) -> Result<serde_json::Value, String> {
    let response = request(
        "session.read",
        Some(&workspace.to_string_lossy()),
        Some("terminal"),
        None,
        Some(id),
        None,
    )
    .await?;
    if response.protocol != PROTOCOL_VERSION || response.status != "ok" {
        return Err(response
            .data
            .get("error")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("daemon rejected session.read: {}", response.status)));
    }
    Ok(response.data)
}

pub async fn replay(
    workspace: &std::path::Path,
    id: &str,
    after: i64,
) -> Result<serde_json::Value, String> {
    let response = request(
        "session.replay",
        Some(&workspace.to_string_lossy()),
        Some("terminal"),
        None,
        Some(id),
        Some(after),
    )
    .await?;
    if response.protocol != PROTOCOL_VERSION || response.status != "ok" {
        return Err(response
            .data
            .get("error")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("daemon rejected session.replay: {}", response.status)));
    }
    Ok(response.data)
}

#[cfg(not(any(unix, windows)))]
pub async fn serve() -> Result<(), String> {
    Err("the daemon server is not implemented for this platform yet".to_string())
}

#[cfg(not(any(unix, windows)))]
pub async fn status() -> Result<(), String> {
    Err("the daemon client is not implemented for this platform yet".to_string())
}

#[cfg(not(any(unix, windows)))]
pub async fn stop() -> Result<(), String> {
    Err("the daemon client is not implemented for this platform yet".to_string())
}

#[cfg(not(any(unix, windows)))]
async fn probe() -> Result<Response, String> {
    Err("the daemon client is not implemented for this platform yet".to_string())
}
