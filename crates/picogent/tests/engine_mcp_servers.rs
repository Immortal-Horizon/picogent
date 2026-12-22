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
                let text =
                    frame.pointer("/params/arguments/text").and_then(Value::as_str).unwrap_or("");
                json!({"content": [{"type": "text", "text": text}], "isError": false})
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

    let tools = neurust_tools::builtin();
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
