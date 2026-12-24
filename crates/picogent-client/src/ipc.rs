//! Client-owned connection and subscription handling for the local daemon.

use crate::protocol::{self, DaemonEndpointPolicy, Request, Response};
use std::fmt;
use std::path::PathBuf;
use tokio::io::{AsyncRead, AsyncWrite};

trait IpcStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T> IpcStream for T where T: AsyncRead + AsyncWrite + Unpin + Send {}
type BoxedIpcStream = Box<dyn IpcStream>;

/// Failure while writing or reading one streaming daemon RPC.
#[derive(Debug)]
pub enum IpcError {
    /// No daemon is listening at the selected endpoint.
    Unavailable(String),
    /// The operating system denied access to the selected endpoint.
    Authorization(String),
    /// The local socket or pipe failed while transferring a frame.
    Transport(String),
    /// A frame violated the shared wire format or size bounds.
    InvalidFrame(String),
    /// The daemon speaks a different version of the wire protocol.
    IncompatibleProtocol { server: u16, client: u16 },
}

impl fmt::Display for IpcError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(message)
            | Self::Authorization(message)
            | Self::Transport(message)
            | Self::InvalidFrame(message) => formatter.write_str(message),
            Self::IncompatibleProtocol { server, client } => write!(
                formatter,
                "daemon protocol mismatch (server protocol {server}, client protocol {client})"
            ),
        }
    }
}

impl std::error::Error for IpcError {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum EndpointKind {
    PerUser,
    System,
}

#[derive(Debug)]
struct EndpointConnectError {
    unavailable: bool,
    authorization: bool,
    message: String,
}

impl EndpointConnectError {
    fn failed(message: String, unavailable: bool) -> Self {
        Self { unavailable, authorization: false, message }
    }

    fn authorization(message: String) -> Self {
        Self { unavailable: false, authorization: true, message }
    }
}

pub struct IpcClient {
    user_endpoint: PathBuf,
    system_endpoint: Option<PathBuf>,
    policy: DaemonEndpointPolicy,
    selected: tokio::sync::OnceCell<EndpointKind>,
    initial_stream: tokio::sync::Mutex<Option<BoxedIpcStream>>,
}

impl fmt::Debug for IpcClient {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("IpcClient")
            .field("user_endpoint", &self.user_endpoint)
            .field("system_endpoint", &self.system_endpoint)
            .field("policy", &self.policy)
            .field("selected", &self.selected.get())
            .finish_non_exhaustive()
    }
}

impl IpcClient {
    pub fn new(
        user_endpoint: impl Into<PathBuf>,
        system_endpoint: Option<PathBuf>,
        policy: DaemonEndpointPolicy,
    ) -> Self {
        Self {
            user_endpoint: user_endpoint.into(),
            system_endpoint,
            policy,
            selected: tokio::sync::OnceCell::new(),
            initial_stream: tokio::sync::Mutex::new(None),
        }
    }

    /// Reads health information from the daemon selected for this client.
    pub async fn health(&self) -> Result<Response, String> {
        let response = self
            .request(&Request {
                protocol: protocol::PROTOCOL_VERSION,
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
        if response.status != "ok" {
            return Err(format!("daemon health check failed: {}", response.status));
        }
        Ok(response)
    }

    /// Requests a graceful shutdown from the daemon selected for this client.
    pub async fn shutdown(&self) -> Result<Response, String> {
        let response = self
            .request(&Request {
                protocol: protocol::PROTOCOL_VERSION,
                operation: "shutdown".to_owned(),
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
        if response.status != "stopping" {
            return Err(format!("daemon refused shutdown (status {})", response.status));
        }
        Ok(response)
    }

    /// Sends one request while preserving endpoint and protocol failure kinds.
    ///
    /// Callers that implement retries should retry only `Unavailable` or
    /// `Transport`; authorization, framing, and protocol errors describe a
    /// selected daemon and must not trigger endpoint fallback or daemon startup.
    pub async fn request(&self, request: &Request) -> Result<Response, IpcError> {
        let mut response = None;
        self.stream_request(request, |next| {
            response = Some(next.clone());
            false
        })
        .await?;
        response.ok_or_else(|| IpcError::Transport("daemon closed without a response".to_owned()))
    }

    /// Sends one request and reads responses until `on_response` returns false.
    ///
    /// The selected daemon is fixed for the lifetime of this client, including
    /// reconnects initiated by later calls. Transport failures remain distinct
    /// from malformed frames and protocol-version mismatches so callers can
    /// retry only failures that are safe to retry.
    pub async fn stream_request<F>(&self, request: &Request, on_response: F) -> Result<(), IpcError>
    where
        F: FnMut(&Response) -> bool,
    {
        let stream = self.connect_classified().await.map_err(|error| {
            if error.unavailable {
                IpcError::Unavailable(error.message)
            } else if error.authorization {
                IpcError::Authorization(error.message)
            } else {
                IpcError::Transport(error.message)
            }
        })?;
        stream_on(stream, request, on_response).await
    }

    pub async fn follow<F>(
        &self,
        workspace: &str,
        mode: &str,
        session: &str,
        after: i64,
        mut on_update: F,
    ) -> Result<i64, String>
    where
        F: FnMut(&str, &serde_json::Value) -> bool,
    {
        let request = Request {
            protocol: protocol::PROTOCOL_VERSION,
            operation: "session.follow".into(),
            workspace: Some(workspace.to_owned()),
            mode: Some(mode.to_owned()),
            limit: None,
            session: Some(session.to_owned()),
            after: Some(after),
            data: serde_json::Value::Null,
            client_config: None,
            client_configs: Vec::new(),
        };
        let mut cursor = after;
        let mut attached_seen = false;
        let mut retry_delay = std::time::Duration::from_millis(100);
        loop {
            let mut request = request.clone();
            request.after = Some(cursor);
            let mut stream_error = None;
            let result = self
                .stream_request(&request, |response| match response.status.as_str() {
                    "error" => {
                        stream_error = Some(
                            response
                                .data
                                .get("error")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or("daemon rejected session.follow")
                                .to_owned(),
                        );
                        false
                    }
                    "attached" => {
                        if attached_seen {
                            true
                        } else {
                            attached_seen = true;
                            on_update(&response.status, &response.data)
                        }
                    }
                    "replay_event" | "live_event" => {
                        if let Some(sequence) =
                            response.data.get("seq").and_then(serde_json::Value::as_i64)
                        {
                            cursor = cursor.max(sequence);
                        }
                        on_update(&response.status, &response.data)
                    }
                    "gap" => {
                        let _ = on_update(&response.status, &response.data);
                        stream_error =
                            Some(format!("session event stream has a gap after sequence {cursor}"));
                        false
                    }
                    status => {
                        stream_error = Some(format!("unexpected daemon follow status: {status}"));
                        false
                    }
                })
                .await;
            if let Some(error) = stream_error {
                return Err(error);
            }
            match result {
                Ok(()) => return Ok(cursor),
                Err(IpcError::Unavailable(_) | IpcError::Transport(_)) => {
                    tokio::time::sleep(retry_delay).await;
                    retry_delay = (retry_delay * 2).min(std::time::Duration::from_secs(2));
                }
                Err(error) => return Err(error.to_string()),
            }
        }
    }

    async fn connect_classified(&self) -> Result<BoxedIpcStream, EndpointConnectError> {
        let endpoint = *self
            .selected
            .get_or_try_init(|| async {
                let (endpoint, stream) = self.discover().await?;
                *self.initial_stream.lock().await = Some(stream);
                Ok(endpoint)
            })
            .await
            .map_err(|error: EndpointConnectError| error)?;
        if let Some(stream) = self.initial_stream.lock().await.take() {
            return Ok(stream);
        }
        self.connect_exact(endpoint).await
    }

    async fn discover(&self) -> Result<(EndpointKind, BoxedIpcStream), EndpointConnectError> {
        match self.policy {
            DaemonEndpointPolicy::PerUser => {
                let stream = self.connect_exact(EndpointKind::PerUser).await?;
                Ok((EndpointKind::PerUser, stream))
            }
            DaemonEndpointPolicy::System => {
                let stream = self.connect_exact(EndpointKind::System).await?;
                Ok((EndpointKind::System, stream))
            }
            DaemonEndpointPolicy::Automatic => {
                if self.system_endpoint.is_some() {
                    match self.connect_exact(EndpointKind::System).await {
                        Ok(stream) => return Ok((EndpointKind::System, stream)),
                        Err(error) if error.unavailable => {}
                        Err(error) => return Err(error),
                    }
                }
                let stream = self.connect_exact(EndpointKind::PerUser).await?;
                Ok((EndpointKind::PerUser, stream))
            }
        }
    }

    async fn connect_exact(
        &self,
        endpoint: EndpointKind,
    ) -> Result<BoxedIpcStream, EndpointConnectError> {
        let path = match endpoint {
            EndpointKind::PerUser => &self.user_endpoint,
            EndpointKind::System => self.system_endpoint.as_ref().ok_or_else(|| {
                EndpointConnectError::failed(
                    "system daemon endpoint is not configured on this platform".into(),
                    true,
                )
            })?,
        };
        let label = match endpoint {
            EndpointKind::PerUser => "per-user",
            EndpointKind::System => "system",
        };

        #[cfg(unix)]
        {
            tokio::net::UnixStream::connect(path)
                .await
                .map(|stream| Box::new(stream) as BoxedIpcStream)
                .map_err(|error| {
                    let unavailable = matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                    );
                    let message = format!(
                        "{label} picogent daemon connection failed at {}: {error}",
                        path.display()
                    );
                    if error.kind() == std::io::ErrorKind::PermissionDenied {
                        EndpointConnectError::authorization(message)
                    } else {
                        EndpointConnectError::failed(message, unavailable)
                    }
                })
        }

        #[cfg(windows)]
        {
            use tokio::net::windows::named_pipe::ClientOptions;

            let name = path.to_string_lossy().into_owned();
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                match ClientOptions::new().open(&name) {
                    Ok(stream) => return Ok(Box::new(stream)),
                    Err(error)
                        if error.raw_os_error() == Some(231)
                            && tokio::time::Instant::now() < deadline =>
                    {
                        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                    }
                    Err(error) => {
                        let message =
                            format!("{label} picogent daemon connection failed at {name}: {error}");
                        if error.raw_os_error() == Some(5) {
                            return Err(EndpointConnectError::authorization(message));
                        }
                        return Err(EndpointConnectError::failed(
                            message,
                            error.raw_os_error() == Some(2),
                        ));
                    }
                }
            }
        }

        #[cfg(not(any(unix, windows)))]
        {
            let _ = (path, label);
            Err(EndpointConnectError::failed(
                "daemon client is not implemented for this platform yet".into(),
                false,
            ))
        }
    }
}

async fn stream_on<S, F>(
    mut stream: S,
    request: &Request,
    mut on_response: F,
) -> Result<(), IpcError>
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: FnMut(&Response) -> bool,
{
    protocol::write_request_classified(&mut stream, request).await.map_err(
        |error| match error {
            protocol::FrameWriteError::Transport(error) => IpcError::Transport(error.to_string()),
            protocol::FrameWriteError::Invalid(message) => IpcError::InvalidFrame(message),
        },
    )?;

    loop {
        let response =
            protocol::read_response_classified(&mut stream).await.map_err(|error| match error {
                protocol::FrameReadError::Transport(error) => {
                    IpcError::Transport(error.to_string())
                }
                protocol::FrameReadError::Invalid(message) => IpcError::InvalidFrame(message),
            })?;
        if response.protocol != protocol::PROTOCOL_VERSION {
            return Err(IpcError::IncompatibleProtocol {
                server: response.protocol,
                client: protocol::PROTOCOL_VERSION,
            });
        }
        if !on_response(&response) {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod stream_tests {
    use super::*;

    fn request() -> Request {
        Request {
            protocol: protocol::PROTOCOL_VERSION,
            operation: "session.follow".into(),
            workspace: Some("workspace".into()),
            mode: Some("terminal".into()),
            limit: None,
            session: Some("session".into()),
            after: Some(0),
            data: serde_json::Value::Null,
            client_config: None,
            client_configs: Vec::new(),
        }
    }

    #[tokio::test]
    async fn stream_request_reads_responses_until_the_client_stops() {
        let (client, mut server) = tokio::io::duplex(4096);
        let server_task = tokio::spawn(async move {
            let request = protocol::read_request(&mut server).await.unwrap();
            assert_eq!(request.operation, "session.follow");
            for sequence in [1, 2] {
                protocol::write_response(
                    &mut server,
                    &Response {
                        protocol: protocol::PROTOCOL_VERSION,
                        status: "live_event".into(),
                        version: "test".into(),
                        pid: 1,
                        data: serde_json::json!({"seq": sequence}),
                    },
                )
                .await
                .unwrap();
            }
        });

        let mut sequences = Vec::new();
        stream_on(client, &request(), |response| {
            sequences.push(response.data["seq"].as_i64().unwrap());
            sequences.len() < 2
        })
        .await
        .unwrap();
        server_task.await.unwrap();
        assert_eq!(sequences, [1, 2]);
    }

    #[tokio::test]
    async fn stream_request_classifies_protocol_mismatch() {
        let (client, mut server) = tokio::io::duplex(4096);
        let server_task = tokio::spawn(async move {
            let _ = protocol::read_request(&mut server).await.unwrap();
            protocol::write_response(
                &mut server,
                &Response {
                    protocol: protocol::PROTOCOL_VERSION + 1,
                    status: "attached".into(),
                    version: "test".into(),
                    pid: 1,
                    data: serde_json::Value::Null,
                },
            )
            .await
            .unwrap();
        });

        let error = stream_on(client, &request(), |_| true).await.unwrap_err();
        assert!(matches!(error, IpcError::IncompatibleProtocol { .. }));
        server_task.await.unwrap();
    }

    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn stream_request_classifies_a_missing_selected_daemon_as_unavailable() {
        let unique =
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        #[cfg(unix)]
        let endpoint = std::env::temp_dir().join(format!("picogent-missing-{unique}.sock"));
        #[cfg(windows)]
        let endpoint = PathBuf::from(format!(r"\\.\pipe\picogent-missing-{unique}"));
        let client = IpcClient::new(endpoint, None, DaemonEndpointPolicy::PerUser);

        let error = client.stream_request(&request(), |_| true).await.unwrap_err();
        assert!(matches!(error, IpcError::Unavailable(_)));
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::protocol::{Request, Response};
    use std::time::{SystemTime, UNIX_EPOCH};
    use tokio::net::UnixListener;

    fn request() -> Request {
        Request {
            protocol: protocol::PROTOCOL_VERSION,
            operation: "health".into(),
            workspace: None,
            mode: None,
            limit: None,
            session: None,
            after: None,
            data: serde_json::Value::Null,
            client_config: None,
            client_configs: Vec::new(),
        }
    }

    #[tokio::test]
    async fn automatic_client_pins_system_for_requests_and_streams() {
        let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let directory = std::env::temp_dir().join(format!("picogent-ipc-{unique}"));
        std::fs::create_dir(&directory).unwrap();
        let user_path = directory.join("user.sock");
        let system_path = directory.join("system.sock");
        let user_listener = UnixListener::bind(&user_path).unwrap();
        let system_listener = UnixListener::bind(&system_path).unwrap();

        let system_server = tokio::spawn(async move {
            let mut responses = 0;
            for index in 0..2 {
                let (mut stream, _) = system_listener.accept().await.unwrap();
                let Ok(request) = protocol::read_request(&mut stream).await else {
                    continue;
                };
                if index == 0 {
                    assert_eq!(request.operation, "health");
                    protocol::write_response(
                        &mut stream,
                        &Response {
                            protocol: protocol::PROTOCOL_VERSION,
                            status: "system".into(),
                            version: "test".into(),
                            pid: 1,
                            data: serde_json::Value::Null,
                        },
                    )
                    .await
                    .unwrap();
                } else {
                    assert_eq!(request.operation, "session.follow");
                    for (status, data) in [
                        ("attached", serde_json::Value::Null),
                        ("replay_event", serde_json::json!({"seq": 1})),
                    ] {
                        protocol::write_response(
                            &mut stream,
                            &Response {
                                protocol: protocol::PROTOCOL_VERSION,
                                status: status.into(),
                                version: "test".into(),
                                pid: 1,
                                data,
                            },
                        )
                        .await
                        .unwrap();
                    }
                }
                responses += 1;
            }
            assert_eq!(responses, 2);
        });

        let client = IpcClient::new(user_path, Some(system_path), DaemonEndpointPolicy::Automatic);
        let response = client.request(&request()).await.unwrap();
        assert_eq!(response.status, "system");
        let mut statuses = Vec::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            client.stream_request(
                &Request { operation: "session.follow".into(), ..request() },
                |response| {
                    statuses.push(response.status.clone());
                    response.status != "replay_event"
                },
            ),
        )
        .await
        .expect("follow uses the previously selected system endpoint")
        .unwrap();
        assert_eq!(statuses, ["attached", "replay_event"]);
        system_server.await.unwrap();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(30), user_listener.accept())
                .await
                .is_err()
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn follow_returns_the_last_durable_replay_or_live_cursor() {
        let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let endpoint = std::env::temp_dir().join(format!("picogent-follow-{unique}.sock"));
        let listener = UnixListener::bind(&endpoint).unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = protocol::read_request(&mut stream).await.unwrap();
            assert_eq!(request.operation, "session.follow");
            assert_eq!(request.after, Some(5));

            for (status, data) in [
                ("attached", serde_json::json!({"cursor": 5})),
                ("replay_event", serde_json::json!({"seq": 7, "type": "first"})),
                ("live_event", serde_json::json!({"seq": 8, "type": "second"})),
            ] {
                protocol::write_response(
                    &mut stream,
                    &Response {
                        protocol: protocol::PROTOCOL_VERSION,
                        status: status.into(),
                        version: "test".into(),
                        pid: 1,
                        data,
                    },
                )
                .await
                .unwrap();
            }
        });

        let client = IpcClient::new(endpoint.clone(), None, DaemonEndpointPolicy::PerUser);
        let mut seen = Vec::new();
        let cursor = client
            .follow("/workspace", "terminal", "ses_test", 5, |status, data| {
                seen.push((status.to_owned(), data.clone()));
                status != "live_event"
            })
            .await
            .unwrap();
        server.await.unwrap();
        std::fs::remove_file(endpoint).unwrap();

        assert_eq!(cursor, 8);
        assert_eq!(seen.len(), 3);
        assert_eq!(seen[1].1["seq"], 7);
        assert_eq!(seen[2].1["seq"], 8);
    }

    #[tokio::test]
    async fn follow_reconnects_from_its_last_durable_cursor_after_transport_loss() {
        let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let endpoint =
            std::env::temp_dir().join(format!("picogent-follow-reconnect-{unique}.sock"));
        let listener = UnixListener::bind(&endpoint).unwrap();
        let server = tokio::spawn(async move {
            let (mut first, _) = listener.accept().await.unwrap();
            let first_request = protocol::read_request(&mut first).await.unwrap();
            assert_eq!(first_request.after, Some(5));
            for (status, data) in [
                ("attached", serde_json::json!({"cursor": 5})),
                ("replay_event", serde_json::json!({"seq": 6, "type": "replayed"})),
            ] {
                protocol::write_response(
                    &mut first,
                    &Response {
                        protocol: protocol::PROTOCOL_VERSION,
                        status: status.into(),
                        version: "test".into(),
                        pid: 1,
                        data,
                    },
                )
                .await
                .unwrap();
            }
            drop(first);

            let (mut second, _) = listener.accept().await.unwrap();
            let second_request = protocol::read_request(&mut second).await.unwrap();
            assert_eq!(second_request.after, Some(6));
            for (status, data) in [
                ("attached", serde_json::json!({"cursor": 6})),
                ("live_event", serde_json::json!({"seq": 7, "type": "finished"})),
            ] {
                protocol::write_response(
                    &mut second,
                    &Response {
                        protocol: protocol::PROTOCOL_VERSION,
                        status: status.into(),
                        version: "test".into(),
                        pid: 1,
                        data,
                    },
                )
                .await
                .unwrap();
            }
        });

        let client = IpcClient::new(endpoint.clone(), None, DaemonEndpointPolicy::PerUser);
        let mut seen = Vec::new();
        let cursor = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            client.follow("/workspace", "terminal", "ses_test", 5, |status, data| {
                seen.push((status.to_owned(), data.clone()));
                status != "live_event"
            }),
        )
        .await
        .expect("follow reconnects within the test deadline")
        .unwrap();
        server.await.unwrap();
        std::fs::remove_file(endpoint).unwrap();

        assert_eq!(cursor, 7);
        assert_eq!(seen.len(), 3, "reconnect must not repeat attachment notifications");
        assert_eq!(seen[0].0, "attached");
        assert_eq!(seen[1].1["seq"], 6);
        assert_eq!(seen[2].1["seq"], 7);
    }

    #[tokio::test]
    async fn follow_does_not_retry_a_daemon_rejection() {
        let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let endpoint = std::env::temp_dir().join(format!("picogent-follow-rejected-{unique}.sock"));
        let listener = UnixListener::bind(&endpoint).unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = protocol::read_request(&mut stream).await.unwrap();
            assert_eq!(request.operation, "session.follow");
            protocol::write_response(
                &mut stream,
                &Response {
                    protocol: protocol::PROTOCOL_VERSION,
                    status: "error".into(),
                    version: "test".into(),
                    pid: 1,
                    data: serde_json::json!({"error": "session not found"}),
                },
            )
            .await
            .unwrap();
        });

        let client = IpcClient::new(endpoint.clone(), None, DaemonEndpointPolicy::PerUser);
        let error = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            client.follow("/workspace", "terminal", "missing", 0, |_, _| true),
        )
        .await
        .expect("application rejections return without a retry")
        .unwrap_err();
        server.await.unwrap();
        assert!(error.contains("session not found"));
        std::fs::remove_file(endpoint).unwrap();
    }

    #[tokio::test]
    async fn pinned_system_client_does_not_fall_back_after_daemon_disappears() {
        let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let directory = std::env::temp_dir().join(format!("picogent-ipc-pinned-{unique}"));
        std::fs::create_dir(&directory).unwrap();
        let user_path = directory.join("user.sock");
        let system_path = directory.join("system.sock");
        let user_listener = UnixListener::bind(&user_path).unwrap();
        let system_listener = UnixListener::bind(&system_path).unwrap();

        let system_server = tokio::spawn(async move {
            let (mut stream, _) = system_listener.accept().await.unwrap();
            let request = protocol::read_request(&mut stream).await.unwrap();
            assert_eq!(request.operation, "health");
            protocol::write_response(
                &mut stream,
                &Response {
                    protocol: protocol::PROTOCOL_VERSION,
                    status: "system".into(),
                    version: "test".into(),
                    pid: 1,
                    data: serde_json::Value::Null,
                },
            )
            .await
            .unwrap();
        });

        let client = IpcClient::new(user_path, Some(system_path), DaemonEndpointPolicy::Automatic);
        assert_eq!(client.request(&request()).await.unwrap().status, "system");
        system_server.await.unwrap();

        assert!(matches!(client.request(&request()).await, Err(IpcError::Unavailable(_))));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(30), user_listener.accept())
                .await
                .is_err(),
            "a selected system client must not switch to per-user storage"
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn automatic_client_does_not_fall_back_after_system_protocol_mismatch() {
        let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let directory = std::env::temp_dir().join(format!("picogent-ipc-incompatible-{unique}"));
        std::fs::create_dir(&directory).unwrap();
        let user_path = directory.join("user.sock");
        let system_path = directory.join("system.sock");
        let user_listener = UnixListener::bind(&user_path).unwrap();
        let system_listener = UnixListener::bind(&system_path).unwrap();

        let system_server = tokio::spawn(async move {
            let (mut stream, _) = system_listener.accept().await.unwrap();
            let _request = protocol::read_request(&mut stream).await.unwrap();
            protocol::write_response(
                &mut stream,
                &Response {
                    protocol: protocol::PROTOCOL_VERSION + 1,
                    status: "incompatible".into(),
                    version: "test".into(),
                    pid: 1,
                    data: serde_json::json!({
                        "requested_protocol": protocol::PROTOCOL_VERSION,
                        "supported_protocols": [protocol::PROTOCOL_VERSION + 1]
                    }),
                },
            )
            .await
            .unwrap();
        });

        let client = IpcClient::new(user_path, Some(system_path), DaemonEndpointPolicy::Automatic);
        assert!(matches!(
            client.request(&request()).await,
            Err(IpcError::IncompatibleProtocol { .. })
        ));
        system_server.await.unwrap();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(30), user_listener.accept())
                .await
                .is_err(),
            "a protocol failure from the selected system daemon must not switch storage"
        );
        std::fs::remove_dir_all(directory).unwrap();
    }
}
