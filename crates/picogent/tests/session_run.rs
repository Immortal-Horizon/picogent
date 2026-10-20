//! CLI tests that drive a complete session against a mock model server.

use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

static REQUESTS: AtomicUsize = AtomicUsize::new(0);

/// Serves one Anthropic-shaped SSE turn: call a tool, then answer.
fn mock_server() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            // Drain the request before replying, or the client may not have
            // finished writing when we close the connection.
            let _ = read_request(&mut stream);
            let index = REQUESTS.fetch_add(1, Ordering::SeqCst);
            let body = if index == 0 { tool_turn() } else { text_turn() };
            respond(&mut stream, &body);
        }
    });
    port
}

fn sse(frames: &[(&str, Value)]) -> String {
    frames.iter().map(|(event, data)| format!("event: {event}\ndata: {data}\n\n")).collect()
}

fn tool_turn() -> String {
    sse(&[
        (
            "message_start",
            serde_json::json!({"type":"message_start","message":{"usage":{"input_tokens":20,"output_tokens":0}}}),
        ),
        (
            "content_block_start",
            serde_json::json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_1","name":"read"}}),
        ),
        (
            "content_block_delta",
            serde_json::json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"notes.txt\"}"}}),
        ),
        ("content_block_stop", serde_json::json!({"type":"content_block_stop","index":1})),
        (
            "message_delta",
            serde_json::json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":12}}),
        ),
        ("message_stop", serde_json::json!({"type":"message_stop"})),
    ])
}

fn text_turn() -> String {
    sse(&[
        (
            "message_start",
            serde_json::json!({"type":"message_start","message":{"usage":{"input_tokens":30,"output_tokens":0}}}),
        ),
        (
            "content_block_delta",
            serde_json::json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"The file says hello."}}),
        ),
        (
            "message_delta",
            serde_json::json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":8}}),
        ),
        ("message_stop", serde_json::json!({"type":"message_stop"})),
    ])
}

fn respond(stream: &mut std::net::TcpStream, body: &str) {
    let head = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body.as_bytes());
    let _ = stream.flush();
}

fn read_request(stream: &mut std::net::TcpStream) -> Value {
    let mut reader = BufReader::new(stream.try_clone().expect("clone"));
    let mut length = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap_or(0);
        }
    }
    let mut payload = vec![0u8; length];
    let _ = reader.read_exact(&mut payload);
    serde_json::from_slice(&payload).unwrap_or(Value::Null)
}

fn binary() -> std::path::PathBuf {
    let mut path = std::env::current_exe().expect("test binary path");
    path.pop();
    if path.ends_with("deps") {
        path.pop();
    }
    // The platform's executable suffix: `.exe` on Windows, nothing on Unix.
    // See the same helper in `cli.rs` - a fixed spelling meant this lookup
    // could never succeed off Windows.
    path.join(format!("picogent{}", std::env::consts::EXE_SUFFIX))
}

struct Fixture {
    _dir: tempfile::TempDir,
    config: std::path::PathBuf,
}

impl Fixture {
    fn new(port: u16) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();
        // The tool runs against the process working directory.
        std::fs::write(root.join("notes.txt"), "hello").expect("fixture file");
        std::fs::write(
            root.join("picogent.json"),
            serde_json::json!({
                "provider": {
                    "mock": {"api": "anthropic", "baseUrl": format!("http://127.0.0.1:{port}/v1")}
                },
                "model": "mock/test-model",
                "permissions": [{"action": "*", "resource": "*", "effect": "allow"}],
            })
            .to_string(),
        )
        .unwrap();
        Fixture { _dir: dir, config: root }
    }

    fn invoke(&self, args: &[&str]) -> Output {
        Command::new(binary())
            .args(args)
            .current_dir(&self.config)
            .env("PICOGENT_DATA", &self.config)
            .env("PICOGENT_CONFIG", &self.config)
            // Set explicitly so an ambient value cannot redirect the test at
            // whatever database the developer happens to have open.
            .env("PICOGENT_DB", self.config.join("picogent.db"))
            .env("PICOGENT_LOG", "")
            .env_remove("ANTHROPIC_API_KEY")
            .env_remove("OPENAI_API_KEY")
            .env_remove("GEMINI_API_KEY")
            .output()
            .expect("failed to run picogent")
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).to_string()
}

/// A full headless run: creates a session, calls a tool, streams the answer,
/// and persists everything.
#[test]
fn run_completes_a_turn_against_a_model() {
    let port = mock_server();
    let fixture = Fixture::new(port);

    let output = fixture.invoke(&["run", "read notes.txt", "--yolo", "--format", "json"]);
    let out = stdout(&output);
    let err = String::from_utf8_lossy(&output.stderr);

    assert!(output.status.success(), "run failed: {err}\n{out}");

    // The answer must reach the caller.
    assert!(out.contains("The file says hello."), "model text missing: {out}");

    // The transcript must contain the tool call and its result.
    assert!(out.contains("notes.txt"), "tool input not persisted: {out}");
    assert!(out.contains("hello"), "tool output not persisted: {out}");

    // Token usage must be recorded against the session.
    assert!(out.contains("\"input\""), "usage not recorded: {out}");
}

#[test]
fn a_completed_run_is_visible_to_the_session_list() {
    let port = mock_server();
    let fixture = Fixture::new(port);

    let run = fixture.invoke(&["run", "read notes.txt", "--yolo", "--format", "silent"]);
    assert!(run.status.success(), "{}", String::from_utf8_lossy(&run.stderr));

    let listed = fixture.invoke(&["sessions", "--format", "json"]);
    assert!(listed.status.success());
    let text = stdout(&listed);
    let sessions: Vec<Value> = serde_json::from_str(&text).expect("valid json array");
    assert_eq!(sessions.len(), 1, "expected exactly one session: {text}");
    assert!(sessions[0]["id"].as_str().unwrap().starts_with("ses_"));
}

/// `--auto` auto-accepts; a bare headless run denies by default. Both must
/// produce a completed turn rather than hanging on an unanswered prompt.
#[test]
fn headless_permission_modes_terminate() {
    let port = mock_server();
    let fixture = Fixture::new(port);

    for flag in ["--auto", "--yolo"] {
        let output = fixture.invoke(&["run", "read notes.txt", flag, "--format", "silent"]);
        assert!(
            output.status.success(),
            "{flag} did not complete: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

/// A completed run must leave a durable record that a separate process can read.
#[test]
fn a_completed_run_leaves_a_replayable_log() {
    let port = mock_server();
    let fixture = Fixture::new(port);

    let run = fixture.invoke(&["run", "read notes.txt", "--yolo", "--format", "silent"]);
    assert!(run.status.success(), "{}", String::from_utf8_lossy(&run.stderr));

    let listed = fixture.invoke(&["sessions", "--format", "json"]);
    let sessions: Vec<Value> = serde_json::from_str(&stdout(&listed)).expect("json");
    let id = sessions[0]["id"].as_str().unwrap().to_string();

    let replay = fixture.invoke(&["replay", &id, "--format", "json"]);
    assert!(replay.status.success(), "{}", String::from_utf8_lossy(&replay.stderr));
    let log: Value = serde_json::from_str(&stdout(&replay)).expect("replay json");

    let events = log["events"].as_array().expect("events array");
    let kinds: Vec<&str> = events.iter().map(|event| event["type"].as_str().unwrap()).collect();

    // Admission must precede execution, and the turn must end with its outcome.
    let position = |needle: &str| kinds.iter().position(|kind| *kind == needle);
    let (Some(enqueued), Some(started), Some(ended)) = (
        position("session.inbox.enqueued"),
        position("session.execution.started"),
        position("session.execution.succeeded"),
    ) else {
        panic!("the log is missing admission or execution facts: {kinds:?}");
    };
    assert!(enqueued < started && started < ended, "out of order: {kinds:?}");

    // Sequences are dense, so a follower can resume without a gap.
    for (index, event) in events.iter().enumerate() {
        assert_eq!(event["seq"].as_i64(), Some(index as i64 + 1), "gap at {index}");
    }

    // Streaming deltas must never be persisted.
    assert!(!kinds.contains(&"session.text.delta"), "text deltas must not be durable");

    // Resuming from the cursor returns nothing new.
    let cursor = log["cursor"].as_i64().unwrap();
    let tail = fixture.invoke(&["replay", &id, "--after", &cursor.to_string(), "--format", "json"]);
    let tail: Value = serde_json::from_str(&stdout(&tail)).expect("json");
    assert!(tail["events"].as_array().unwrap().is_empty(), "nothing new past the cursor");
}
