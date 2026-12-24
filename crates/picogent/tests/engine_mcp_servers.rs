//! An MCP server as a real subprocess.
//!
//! The fake in `mcp::tests` proves the protocol logic. This proves the part a
//! fake cannot: that the stdio transport actually spawns a process, exchanges
//! newline-delimited JSON-RPC over real pipes, survives a server that prints a
//! banner before it speaks, and shuts the process down on close.

use neurust::config::McpServerConfig;
use neurust::mcp::McpRegistry;
use neurust::mcp::transport::{StdioTransport, Transport};
use neurust::tool::ToolContext;
#[cfg(target_os = "linux")]
use neurust::tool::worker::{
    McpCallScope, McpServerSpec, McpWorkerOutcome, McpWorkerRequest, PROTOCOL_VERSION,
    read_mcp_response, write_mcp_request,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;
#[cfg(target_os = "linux")]
use tokio::io::AsyncWriteExt;
#[cfg(target_os = "linux")]
use tokio::process::Command;

/// Re-executes this test binary as an MCP server.
///
/// `env!("CARGO_BIN_EXE_...")` is only defined for a crate's own binaries, and
/// this fixture must not ship as one — so the current test executable is
/// re-invoked with the name of the test that plays the server. libtest runs
/// exactly that test and nothing else.
fn fixture_command() -> Vec<String> {
    vec![
        std::env::current_exe().expect("test binary").to_string_lossy().to_string(),
        "--exact".to_string(),
        "--nocapture".to_string(),
        "--ignored".to_string(),
        "mcp_fixture_server".to_string(),
    ]
}

fn config() -> McpServerConfig {
    McpServerConfig {
        enabled: Some(true),
        command: Some(fixture_command()),
        timeout_ms: Some(10_000),
        ..Default::default()
    }
}

fn context() -> ToolContext {
    ToolContext {
        workspace_fs: None,
        identity: std::sync::Arc::new(neurust::identity::Identity::anonymous()),
        subagent: None,
        interaction: None,
        interrupt: None,
        shell: None,
        session_id: "ses_1".into(),
        message_id: "msg_1".into(),
        call_id: "call_1".into(),
        agent: neurust::agent::Agent::fallback(),
        cwd: PathBuf::from("."),
        workspace_root: PathBuf::from("."),
        bus: neurust::Bus::new(8),
        permissions: None,
    }
}

fn probe_through_worker_socks_proxy(host: &str, port: u16) -> Result<(), String> {
    use std::io::{Read, Write};
    use std::net::TcpStream;

    let proxy = std::env::var("ALL_PROXY")
        .or_else(|_| std::env::var("all_proxy"))
        .map_err(|_| "worker did not provide an ALL_PROXY endpoint".to_owned())?;
    let endpoint = proxy
        .strip_prefix("socks5h://")
        .ok_or_else(|| format!("unsupported worker proxy endpoint {proxy}"))?;
    let (_, proxy_port) = endpoint
        .rsplit_once(':')
        .ok_or_else(|| format!("invalid worker proxy endpoint {proxy}"))?;
    let mut stream = TcpStream::connect((
        "127.0.0.1",
        proxy_port.parse::<u16>().map_err(|_| format!("invalid worker proxy port {proxy_port}"))?,
    ))
    .map_err(|error| format!("cannot connect to worker SOCKS proxy: {error}"))?;
    stream
        .write_all(&[5, 1, 0])
        .map_err(|error| format!("cannot write SOCKS greeting: {error}"))?;
    let mut greeting = [0_u8; 2];
    stream
        .read_exact(&mut greeting)
        .map_err(|error| format!("cannot read SOCKS greeting: {error}"))?;
    if greeting != [5, 0] {
        return Err(format!("worker SOCKS proxy rejected no-auth negotiation: {greeting:?}"));
    }

    let host = host.as_bytes();
    if host.len() > u8::MAX as usize {
        return Err("probe host is too long".to_owned());
    }
    let mut request = vec![5, 1, 0, 3, host.len() as u8];
    request.extend_from_slice(host);
    request.extend_from_slice(&port.to_be_bytes());
    stream
        .write_all(&request)
        .map_err(|error| format!("cannot write SOCKS connect request: {error}"))?;
    let mut response = [0_u8; 4];
    stream
        .read_exact(&mut response)
        .map_err(|error| format!("cannot read SOCKS connect response: {error}"))?;
    if response[1] != 0 {
        return Err(format!("worker SOCKS proxy denied destination with code {}", response[1]));
    }
    let address_bytes = match response[3] {
        1 => 4,
        3 => {
            let mut length = [0_u8; 1];
            stream
                .read_exact(&mut length)
                .map_err(|error| format!("cannot read SOCKS domain length: {error}"))?;
            usize::from(length[0])
        }
        4 => 16,
        kind => return Err(format!("worker SOCKS proxy returned unknown address type {kind}")),
    };
    let mut discard = vec![0_u8; address_bytes + 2];
    stream
        .read_exact(&mut discard)
        .map_err(|error| format!("cannot read SOCKS connect address: {error}"))?;
    Ok(())
}

/// The server itself.
///
/// Ignored by default; the other tests re-exec the binary to reach it. It opens
/// a temp file as its only side effect so the test can read back exactly what
/// the client sent.
#[test]
#[ignore]
fn mcp_fixture_server() {
    let Ok(transcript) = std::env::var("PICOGENT_MCP_FIXTURE_TRANSCRIPT") else {
        return;
    };

    use std::io::{BufRead, Write};
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();

    // A banner on stdout, as several real servers do. A client that cannot
    // tolerate it is not usable.
    println!("picogent fixture server starting");

    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let Ok(frame) = serde_json::from_str::<Value>(&line) else { continue };
        if let Ok(mut file) =
            std::fs::OpenOptions::new().create(true).append(true).open(&transcript)
        {
            writeln!(file, "{line}").ok();
        }
        let Some(id) = frame.get("id").and_then(Value::as_u64) else {
            // A notification; nothing to answer.
            continue;
        };
        let method = frame.get("method").and_then(Value::as_str).unwrap_or_default();
        let result = match method {
            "initialize" => json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "fixture", "version": "1"},
            }),
            "tools/list" => json!({
                "tools": [{
                    "name": "echo",
                    "description": "Return the text it was given.",
                    "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]},
                }],
            }),
            "tools/call" => {
                if frame.pointer("/params/name").and_then(Value::as_str) == Some("network_probe") {
                    let host = frame
                        .pointer("/params/arguments/host")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let port = frame
                        .pointer("/params/arguments/port")
                        .and_then(Value::as_u64)
                        .and_then(|port| u16::try_from(port).ok())
                        .unwrap_or_default();
                    match probe_through_worker_socks_proxy(host, port) {
                        Ok(()) => {
                            json!({"content": [{"type": "text", "text": "connected"}], "isError": false})
                        }
                        Err(error) => {
                            json!({"content": [{"type": "text", "text": error}], "isError": true})
                        }
                    }
                } else {
                    let text = frame
                        .pointer("/params/arguments/text")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    json!({"content": [{"type": "text", "text": text}], "isError": false})
                }
            }
            other => json!({"error": {"code": -32601, "message": format!("no method {other}")}}),
        };
        // Must be `to_string`, not `{:?}`: `Debug` for a `Value` prints Rust
        // syntax (`Object { .. }`), which is not JSON.
        let response = json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string();
        writeln!(stdout, "{response}").ok();
        stdout.flush().ok();
    }
}

/// The whole path: spawn a real process, complete the handshake, discover its
/// tools, and call one.
#[tokio::test]
async fn a_real_subprocess_server_is_discovered_and_called() {
    let dir = tempfile::tempdir().unwrap();
    let transcript = dir.path().join("transcript.jsonl");

    let transport = StdioTransport::spawn(
        &fixture_command(),
        None,
        &HashMap::from([(
            "PICOGENT_MCP_FIXTURE_TRANSCRIPT".to_string(),
            transcript.to_string_lossy().to_string(),
        )]),
        "fixture".to_string(),
    )
    .await
    .expect("the fixture server should start");

    let client = neurust::mcp::McpClient::connect(
        "fixture",
        Box::new(transport),
        Duration::from_secs(10),
        &neurust::identity::Identity::anonymous(),
    )
    .await
    .expect("the handshake should complete");
    let tools = client.list_tools().await.expect("tools/list");
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "echo");

    // The server answered a real `tools/call`, not something the client invented.
    let called = client.call_tool("echo", json!({"text": "round trip"})).await.expect("tools/call");
    let text = called
        .content
        .iter()
        .filter_map(|block| match block {
            neurust::mcp::protocol::Content::Text { text } => Some(text.clone()),
            _ => None,
        })
        .collect::<String>();
    assert_eq!(text, "round trip", "the call did not reach the server");

    // And the frames on the wire were the ones the protocol specifies.
    let transcript = std::fs::read_to_string(&transcript).unwrap_or_default();
    assert!(
        transcript.contains(r#""method":"initialize""#),
        "the client never sent initialize: {transcript}"
    );
    assert!(
        transcript.contains(r#""method":"notifications/initialized""#),
        "the client never confirmed initialization: {transcript}"
    );
    assert!(
        transcript.contains(r#""method":"tools/call""#),
        "the call never reached the server: {transcript}"
    );
}

/// A server that prints a banner to stdout before speaking must not break the
/// exchange. Several real servers do exactly this.
#[tokio::test]
async fn a_banner_on_stdout_does_not_break_the_exchange() {
    let dir = tempfile::tempdir().unwrap();
    let transcript = dir.path().join("transcript.jsonl");
    let transport = StdioTransport::spawn(
        &fixture_command(),
        None,
        &HashMap::from([(
            "PICOGENT_MCP_FIXTURE_TRANSCRIPT".to_string(),
            transcript.to_string_lossy().to_string(),
        )]),
        "fixture".to_string(),
    )
    .await
    .expect("the fixture server should start");

    let value = transport
        .request(1, "initialize", None)
        .await
        .expect("a banner must not be mistaken for the answer");
    assert_eq!(value["protocolVersion"], "2024-11-05");
    transport.close().await;
}

/// A server that dies mid-conversation must report that, not hang.
#[tokio::test]
async fn a_server_that_exits_is_reported_not_hung() {
    // `cmd /c exit` on Windows, `true` elsewhere: starts, says nothing, leaves.
    let command: Vec<String> = if cfg!(windows) {
        vec!["cmd".to_string(), "/c".to_string(), "exit".to_string()]
    } else {
        vec!["true".to_string()]
    };
    let transport = StdioTransport::spawn(&command, None, &HashMap::new(), "doomed".to_string())
        .await
        .expect("it should start");
    let err = transport
        .request(1, "initialize", None)
        .await
        .expect_err("a dead server must not look like a successful handshake");
    assert!(!err.is_empty());
}

/// The daemon launches Picogent's `__mcp_worker` entrypoint in the sandbox.
/// This fixture exercises that worker entrypoint with a real external MCP child,
/// rather than an in-memory transport or a mock backend. The child remains
/// attached to the worker across calls, which is the lifecycle required by a
/// persistent MCP server lease.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn sandbox_worker_launches_and_reuses_an_external_mcp_child() {
    let transcript_dir = tempfile::tempdir().expect("fixture transcript directory");
    let transcript = transcript_dir.path().join("worker-transcript.jsonl");
    let worker_executable = std::path::PathBuf::from(env!("CARGO_BIN_EXE_picogent"));
    let mut child = Command::new(&worker_executable)
        .arg("__mcp_worker")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("Picogent MCP worker should start");
    let mut stdin = child.stdin.take().expect("worker stdin");
    let mut stdout = child.stdout.take().expect("worker stdout");

    let server = McpServerSpec {
        server_id: "fixture".to_owned(),
        command: fixture_command(),
        cwd: None,
        environment: HashMap::from([(
            "PICOGENT_MCP_FIXTURE_TRANSCRIPT".to_owned(),
            transcript.to_string_lossy().into_owned(),
        )]),
        workspace: neurust::tool::worker::WorkspaceAccess::None,
        memory_bytes: 64 * 1024 * 1024,
        process_count: 4,
        timeout_ms: 10_000,
    };
    let make_request = |request_id: u64, method: &str| McpWorkerRequest {
        protocol: PROTOCOL_VERSION,
        request_id,
        method: method.to_owned(),
        params: Some(json!({})),
        server: server.clone(),
        call: McpCallScope {
            session_id: "session-1".to_owned(),
            execution_id: format!("execution-{request_id}"),
            fence_generation: request_id,
            call_id: format!("call-{request_id}"),
            tool: "mcp__fixture__tools_list".to_owned(),
            egress: Vec::new(),
            timeout_ms: 5_000,
            output_bytes: 64 * 1024,
        },
    };

    let initialize = make_request(1, "initialize");
    write_mcp_request(&mut stdin, &initialize).await.expect("write initialize request");
    let initialized =
        tokio::time::timeout(Duration::from_secs(10), read_mcp_response(&mut stdout, &initialize))
            .await
            .expect("initialize response timeout")
            .expect("initialize response");
    match initialized.outcome {
        McpWorkerOutcome::Completed { result } => {
            assert_eq!(result["protocolVersion"], "2024-11-05");
        }
        McpWorkerOutcome::Failed { message } => panic!("worker failed initialize: {message}"),
    }

    let tools = make_request(2, "tools/list");
    write_mcp_request(&mut stdin, &tools).await.expect("write tools/list request");
    let listed =
        tokio::time::timeout(Duration::from_secs(10), read_mcp_response(&mut stdout, &tools))
            .await
            .expect("tools/list response timeout")
            .expect("tools/list response");
    match listed.outcome {
        McpWorkerOutcome::Completed { result } => {
            assert_eq!(result["tools"][0]["name"], "echo");
        }
        McpWorkerOutcome::Failed { message } => panic!("worker failed tools/list: {message}"),
    }

    stdin.shutdown().await.expect("close worker stdin");
    let status = tokio::time::timeout(Duration::from_secs(10), child.wait())
        .await
        .expect("worker shutdown timeout")
        .expect("worker status");
    assert!(status.success(), "worker exited unsuccessfully: {status}");
    let transcript = std::fs::read_to_string(transcript).expect("fixture transcript");
    assert!(transcript.contains(r#""method":"initialize""#));
    assert!(transcript.contains(r#""method":"tools/list""#));
}

/// An MCP child that uses its worker proxy must not reach a destination after
/// the daemon has advanced the active execution fence. The stale request is
/// rejected by the real egress broker before the local target accepts a TCP
/// connection.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn expired_mcp_egress_grant_is_rejected_before_target_connection() {
    let transcript_dir = tempfile::tempdir().expect("fixture transcript directory");
    let transcript = transcript_dir.path().join("expired-grant-transcript.jsonl");
    let target_listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("target listener binds");
    let target_port = target_listener.local_addr().expect("target address").port();
    let target_probe = tokio::spawn(async move {
        tokio::time::timeout(Duration::from_millis(750), target_listener.accept()).await
    });

    let broker_dir = tempfile::tempdir().expect("broker directory");
    let broker_path = broker_dir.path().join("broker.sock");
    let broker_listener = tokio::net::UnixListener::bind(&broker_path).expect("broker binds");
    let policy = neurust::permission::ToolAccessPolicy {
        egress: vec![neurust::permission::EgressGrant {
            tool: "mcp__fixture__network_probe".to_owned(),
            host: "127.0.0.1".to_owned(),
            ports: vec![target_port],
        }],
        ..Default::default()
    };
    let active_execution = "execution-expired".to_owned();
    let broker = tokio::spawn(async move {
        let (stream, _) = broker_listener.accept().await.expect("worker connects to broker");
        picogent_engine::egress_broker::serve_connection(
            stream,
            picogent_engine::egress_broker::ExecutionGrant {
                execution_id: &active_execution,
                fence_generation: 9,
                tool: "mcp__fixture__network_probe",
                policy: &policy,
            },
        )
        .await
        .expect_err("stale fence must be rejected by the daemon broker")
    });

    let worker_executable = std::path::PathBuf::from(env!("CARGO_BIN_EXE_picogent"));
    let mut child = Command::new(&worker_executable)
        .arg("__mcp_worker")
        .env("PICOGENT_WORKER_BROKER_SOCKET", &broker_path)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("Picogent MCP worker should start");
    let mut stdin = child.stdin.take().expect("worker stdin");
    let mut stdout = child.stdout.take().expect("worker stdout");
    let server = McpServerSpec {
        server_id: "fixture".to_owned(),
        command: fixture_command(),
        cwd: None,
        environment: HashMap::from([(
            "PICOGENT_MCP_FIXTURE_TRANSCRIPT".to_owned(),
            transcript.to_string_lossy().into_owned(),
        )]),
        workspace: neurust::tool::worker::WorkspaceAccess::None,
        memory_bytes: 64 * 1024 * 1024,
        process_count: 4,
        timeout_ms: 10_000,
    };
    let initialize = McpWorkerRequest {
        protocol: PROTOCOL_VERSION,
        request_id: 1,
        method: "initialize".to_owned(),
        params: Some(json!({})),
        server: server.clone(),
        call: McpCallScope {
            session_id: "session-1".to_owned(),
            execution_id: active_execution.clone(),
            fence_generation: 1,
            call_id: "call-initialize".to_owned(),
            tool: "mcp__fixture__initialize".to_owned(),
            egress: Vec::new(),
            timeout_ms: 5_000,
            output_bytes: 64 * 1024,
        },
    };
    write_mcp_request(&mut stdin, &initialize).await.expect("write initialize request");
    let initialized =
        tokio::time::timeout(Duration::from_secs(10), read_mcp_response(&mut stdout, &initialize))
            .await
            .expect("initialize response timeout")
            .expect("initialize response");
    assert!(matches!(initialized.outcome, McpWorkerOutcome::Completed { .. }));

    let probe = McpWorkerRequest {
        protocol: PROTOCOL_VERSION,
        request_id: 2,
        method: "tools/call".to_owned(),
        params: Some(json!({
            "name": "network_probe",
            "arguments": {"host": "127.0.0.1", "port": target_port},
        })),
        server,
        call: McpCallScope {
            session_id: "session-1".to_owned(),
            execution_id: active_execution,
            fence_generation: 8,
            call_id: "call-expired".to_owned(),
            tool: "mcp__fixture__network_probe".to_owned(),
            egress: vec![neurust::tool::NetworkDestination {
                host: "127.0.0.1".to_owned(),
                port: target_port,
            }],
            timeout_ms: 5_000,
            output_bytes: 64 * 1024,
        },
    };
    write_mcp_request(&mut stdin, &probe).await.expect("write stale probe request");
    let response =
        tokio::time::timeout(Duration::from_secs(10), read_mcp_response(&mut stdout, &probe))
            .await
            .expect("stale probe response timeout")
            .expect("stale probe response");
    let McpWorkerOutcome::Completed { result } = response.outcome else {
        panic!("stale proxy denial must be returned as an MCP tool error");
    };
    assert_eq!(result["isError"], true);
    let error_text = result["content"][0]["text"].as_str().unwrap_or_default();
    assert!(
        error_text.contains("broker") || error_text.contains("denied"),
        "unexpected stale-grant error: {error_text}"
    );

    stdin.shutdown().await.expect("close worker stdin");
    let status = tokio::time::timeout(Duration::from_secs(10), child.wait())
        .await
        .expect("worker shutdown timeout")
        .expect("worker status");
    assert!(status.success(), "worker exited unsuccessfully: {status}");
    let broker_error = broker.await.expect("broker task completes");
    assert!(broker_error.contains("active execution fence"));
    assert!(target_probe.await.expect("target probe task completes").is_err());
}

/// A command that does not exist must fail at spawn with a message that says
/// which command, rather than surfacing later as an empty tool list.
#[tokio::test]
async fn a_missing_server_binary_names_the_command() {
    let command = vec!["picogent-no-such-binary-xyz".to_string()];
    let err = StdioTransport::spawn(&command, None, &HashMap::new(), "x".to_string())
        .await
        .expect_err("spawning a missing binary must fail");
    assert!(err.contains("picogent-no-such-binary-xyz"), "unhelpful error: {err}");
    assert!(err.contains("could not start"), "unhelpful error: {err}");
}

/// A tool discovered through the legacy stdio factory stays unusable because
/// that transport cannot bind a per-call broker fence.
#[tokio::test]
async fn an_mcp_tool_rejects_a_legacy_unfenced_transport() {
    let dir = tempfile::tempdir().unwrap();
    let transcript = dir.path().join("transcript.jsonl");
    let environment = HashMap::from([(
        "PICOGENT_MCP_FIXTURE_TRANSCRIPT".to_string(),
        transcript.to_string_lossy().to_string(),
    )]);

    let mut servers = HashMap::new();
    servers.insert("fixture".to_string(), McpServerConfig { environment, ..config() });
    let registry =
        McpRegistry::connect_all(&servers, &neurust::identity::Identity::anonymous()).await;

    assert!(
        registry.failures().is_empty(),
        "the fixture server should have started: {:?}",
        registry.failures()
    );
    assert_eq!(registry.server_count(), 1);

    let tools = picogent_tools::builtin();
    for tool in registry.tools() {
        tools.register(neurust::registry::ToolEdit::add(tool));
    }
    let discovered = tools
        .scope()
        .get("mcp__fixture__echo")
        .expect("the discovered tool should be in the registry");
    assert!(
        discovered.description().contains("Return the text"),
        "the description must come from the server, not from us: {}",
        discovered.description()
    );

    let error = discovered
        .execute(&context(), json!({"text": "hello from the model"}))
        .await
        .expect_err("a legacy transport must not receive an unfenced tool call");
    match error {
        neurust::Error::Tool { tool, message } => {
            assert_eq!(tool, "mcp");
            assert!(message.contains("does not support fenced call capabilities"), "{message}");
        }
        error => panic!("unexpected error from an unfenced MCP transport: {error:?}"),
    }
}
