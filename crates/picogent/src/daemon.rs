//! The per-user local daemon endpoint.
//!
//! The first protocol revision provides a bounded health handshake. Session
//! operations will move behind the same authenticated local connection in
//! later revisions.

use serde::{Deserialize, Serialize};
#[cfg(unix)]
use std::path::PathBuf;

const PROTOCOL_VERSION: u16 = 1;
const MAX_FRAME_BYTES: usize = 4096;

#[derive(Serialize, Deserialize)]
struct Request {
    protocol: u16,
    operation: String,
}

#[derive(Serialize, Deserialize)]
struct Response {
    protocol: u16,
    status: String,
    version: String,
    pid: u32,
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
                tokio::spawn(async move {
                    if let Err(err) = handle_unix_connection(stream, shutdown).await {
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
) -> Result<(), String> {
    handle_connection(stream, shutdown).await
}

async fn handle_connection<S>(
    mut stream: S,
    shutdown: tokio::sync::watch::Sender<bool>,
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
    let stopping = request.protocol == PROTOCOL_VERSION && request.operation == "shutdown";
    let response = Response {
        protocol: PROTOCOL_VERSION,
        status: if request.protocol != PROTOCOL_VERSION {
            "incompatible".to_string()
        } else if request.operation == "health" {
            "ok".to_string()
        } else if stopping {
            "stopping".to_string()
        } else {
            "unknown_operation".to_string()
        },
        version: env!("CARGO_PKG_VERSION").to_string(),
        pid: std::process::id(),
    };
    let bytes = serde_json::to_vec(&response).map_err(|err| err.to_string())?;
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
    let response = request("shutdown").await?;
    if response.protocol != PROTOCOL_VERSION || response.status != "stopping" {
        return Err(format!("daemon refused shutdown (status {})", response.status));
    }
    println!("picogent daemon is stopping (pid {})", response.pid);
    Ok(())
}

#[cfg(unix)]
async fn probe() -> Result<Response, String> {
    request("health").await
}

#[cfg(unix)]
async fn request(operation: &str) -> Result<Response, String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixStream;

    let path = socket_path();
    let mut stream = UnixStream::connect(&path)
        .await
        .map_err(|err| format!("picogent daemon is not available at {}: {err}", path.display()))?;
    let bytes = encode_request(operation)?;
    stream.write_all(&(bytes.len() as u32).to_be_bytes()).await.map_err(|err| err.to_string())?;
    stream.write_all(&bytes).await.map_err(|err| err.to_string())?;
    let mut length = [0_u8; 4];
    stream.read_exact(&mut length).await.map_err(|err| err.to_string())?;
    let length = u32::from_be_bytes(length) as usize;
    if length == 0 || length > MAX_FRAME_BYTES {
        return Err(format!("invalid daemon response frame size {length}"));
    }
    let mut bytes = vec![0; length];
    stream.read_exact(&mut bytes).await.map_err(|err| err.to_string())?;
    let response: Response = serde_json::from_slice(&bytes).map_err(|err| err.to_string())?;
    if response.protocol != PROTOCOL_VERSION || response.status != "ok" {
        return Err(format!("daemon protocol mismatch (server protocol {})", response.protocol));
    }
    Ok(response)
}

fn encode_request(operation: &str) -> Result<Vec<u8>, String> {
    serde_json::to_vec(&Request { protocol: PROTOCOL_VERSION, operation: operation.to_string() })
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
                let connected = server;
                tokio::spawn(async move {
                    if let Err(err) = handle_connection(connected, shutdown).await {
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
    let response = request("shutdown").await?;
    if response.protocol != PROTOCOL_VERSION || response.status != "stopping" {
        return Err(format!("daemon refused shutdown (status {})", response.status));
    }
    println!("picogent daemon is stopping (pid {})", response.pid);
    Ok(())
}

#[cfg(windows)]
async fn probe() -> Result<Response, String> {
    request("health").await
}

#[cfg(windows)]
async fn request(operation: &str) -> Result<Response, String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::windows::named_pipe::ClientOptions;

    let name = pipe_name();
    let mut stream = ClientOptions::new()
        .open(&name)
        .map_err(|err| format!("picogent daemon is not available at {name}: {err}"))?;
    let bytes = encode_request(operation)?;
    stream.write_all(&(bytes.len() as u32).to_be_bytes()).await.map_err(|err| err.to_string())?;
    stream.write_all(&bytes).await.map_err(|err| err.to_string())?;
    let mut length = [0_u8; 4];
    stream.read_exact(&mut length).await.map_err(|err| err.to_string())?;
    let length = u32::from_be_bytes(length) as usize;
    if length == 0 || length > MAX_FRAME_BYTES {
        return Err(format!("invalid daemon response frame size {length}"));
    }
    let mut bytes = vec![0; length];
    stream.read_exact(&mut bytes).await.map_err(|err| err.to_string())?;
    let response: Response = serde_json::from_slice(&bytes).map_err(|err| err.to_string())?;
    if response.protocol != PROTOCOL_VERSION || response.status != "ok" {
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
