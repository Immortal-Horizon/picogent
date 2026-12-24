//! Subagents, against a parent that really calls the `task` tool.
//!
//! A subagent that is only ever unit-tested is exactly the Phase-3 failure: the
//! pieces exist, each one returns something sensible, and nothing proves the
//! model can actually reach an answer through it. So the parent model here
//! streams a real `task` tool call, a real child session runs a real turn, and
//! the parent's next step has to carry the child's words back.

use neurust::Bus;
use neurust::catalog::Catalog;
use neurust::config::Config;
use neurust::permission::{Mode, Permissions};
use neurust::provider::registry::Registry;
use neurust::session::subagent::MAX_SUBAGENT_DEPTH;
use neurust::session::subagent::{SubagentHost, SubagentSpec};
use neurust::session::{CreateOptions, PromptInput, SessionManager};
use serde_json::{Value, json};
use std::fmt::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn sse(frames: &[(&str, Value)]) -> String {
    let mut out = String::new();
    for (event, data) in frames {
        write!(out, "event: {event}\ndata: {data}\n\n").ok();
    }
    out
}

fn with_text(text: &str) -> String {
    sse(&[
        (
            "message_start",
            json!({"type": "message_start", "message": {"usage": {"input_tokens": 30, "output_tokens": 0}}}),
        ),
        (
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
        ),
        (
            "message_delta",
            json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 8}}),
        ),
        ("message_stop", json!({"type": "message_stop"})),
    ])
}

fn with_tool_call(name: &str, input: &Value) -> String {
    sse(&[
        (
            "message_start",
            json!({"type": "message_start", "message": {"usage": {"input_tokens": 20, "output_tokens": 0}}}),
        ),
        (
            "content_block_start",
            json!({"type": "content_block_start", "index": 1, "content_block": {"type": "tool_use", "id": "toolu_1", "name": name}}),
        ),
        (
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": input.to_string()}}),
        ),
        ("content_block_stop", json!({"type": "content_block_stop", "index": 1})),
        (
            "message_delta",
            json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 12}}),
        ),
        ("message_stop", json!({"type": "message_stop"})),
    ])
}

struct Mock {
    url: String,
    requests: Arc<Mutex<Vec<Value>>>,
}

impl Mock {
    async fn start() -> Mock {
        Mock::start_with(|_, _| with_text("unused")).await
    }

    /// `handler(request, index)` picks the reply. `index` counts requests
    /// across every session the mock serves, which is how a test tells the
    /// parent's second step from the child's first.
    async fn start_with<F>(handler: F) -> Mock
    where
        F: Fn(&Value, usize) -> String + Send + Sync + 'static,
    {
        Mock::start_with_gate(handler, None).await
    }

    async fn start_with_parallel_children<F>(handler: F) -> Mock
    where
        F: Fn(&Value, usize) -> String + Send + Sync + 'static,
    {
        Mock::start_with_gate(handler, Some(Arc::new(tokio::sync::Barrier::new(2)))).await
    }

    async fn start_with_gate<F>(handler: F, child_gate: Option<Arc<tokio::sync::Barrier>>) -> Mock
    where
        F: Fn(&Value, usize) -> String + Send + Sync + 'static,
    {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let sink = Arc::clone(&requests);
        let handler = Arc::new(handler);
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { break };
                let sink = Arc::clone(&sink);
                let handler = Arc::clone(&handler);
                let child_gate = child_gate.clone();
                tokio::spawn(async move {
                    use tokio::io::AsyncWriteExt;
                    let Some(body) = read_request(&mut socket).await else {
                        return;
                    };
                    let request: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                    let index = {
                        let mut guard = sink.lock().unwrap();
                        guard.push(request.clone());
                        guard.len() - 1
                    };
                    if matches!(index, 1 | 2)
                        && let Some(gate) = child_gate
                    {
                        gate.wait().await;
                    }
                    let payload = handler(&request, index);
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n{}",
                        payload.len(),
                        payload
                    );
                    socket.write_all(response.as_bytes()).await.ok();
                    socket.flush().await.ok();
                });
            }
        });
        Mock { url, requests }
    }

    fn count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    fn request(&self, index: usize) -> Value {
        self.requests.lock().unwrap()[index].clone()
    }
}

/// Reads a whole HTTP request. Replying after the headers alone leaves the
/// client still writing the body, and the reset that follows surfaces as a
/// transport error that looks nothing like the mock's own bug.
async fn read_request(socket: &mut tokio::net::TcpStream) -> Option<String> {
    use tokio::io::AsyncReadExt;
    let mut buffer: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let read = socket.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
        let text = String::from_utf8_lossy(&buffer).to_string();
        let Some(head_end) = text.find("\r\n\r\n") else { continue };
        let length = text[..head_end]
            .lines()
            .find(|line| line.to_ascii_lowercase().starts_with("content-length:"))
            .and_then(|line| line.split(':').nth(1))
            .and_then(|value| value.trim().parse::<usize>().ok())
            .unwrap_or(0);
        let start = head_end + 4;
        if buffer.len() >= start + length {
            return Some(String::from_utf8_lossy(&buffer[start..start + length]).to_string());
        }
    }
}

fn config_for(url: &str) -> Config {
    Config {
        model: Some("mock/test-model".to_string()),
        default_subagent: Some("general".to_string()),
        agent: [(
            "general".to_string(),
            neurust::config::AgentConfig {
                mode: Some(neurust::config::AgentMode::Subagent),
                ..Default::default()
            },
        )]
        .into_iter()
        .collect(),
        permissions: neurust::config::PermissionSpec(vec![neurust::config::PermissionRule {
            action: "*".to_string(),
            resource: "*".to_string(),
            effect: neurust::config::Effect::Allow,
        }]),
        provider: [(
            "mock".to_string(),
            neurust::config::ProviderConfig {
                api: Some("anthropic".to_string()),
                base_url: Some(url.to_string()),
                ..Default::default()
            },
        )]
        .into_iter()
        .collect(),
        ..Default::default()
    }
}

fn manager(
    config: Config,
    workspace: &std::path::Path,
) -> (SessionManager, Bus, Arc<neurust_store::Store>) {
    let catalog = Catalog::bundled().clone();
    let registry = Registry::build(&config, &catalog, &neurust::identity::Identity::anonymous());
    let store = Arc::new(neurust_store::Store::memory().unwrap());
    let storage = neurust_store::ports::storage(&store);
    let bus = Bus::with_log(2048, storage.log().clone());
    let permissions = Arc::new(Permissions::new(
        &config,
        "prj_test",
        &workspace.to_string_lossy(),
        Mode::DenyAll,
        bus.clone(),
        storage.state().clone(),
    ));
    (
        SessionManager::new(
            Arc::new(config),
            Arc::clone(&storage),
            bus.clone(),
            Arc::new(registry),
            Arc::new(picogent_tools::builtin()),
            permissions,
            workspace.to_path_buf(),
            workspace.to_path_buf(),
            std::sync::Arc::new(neurust::identity::Identity::anonymous()),
        ),
        bus,
        store,
    )
}

async fn turn(manager: &SessionManager, bus: &Bus, session: &str, text: &str) {
    let mut rx = bus.subscribe();
    manager.prompt(session, PromptInput::new(text)).await.unwrap();
    for _ in 0..600 {
        match tokio::time::timeout(Duration::from_millis(100), rx.recv()).await {
            Ok(Ok(event)) => {
                if event.kind == "session.execution.succeeded"
                    && event.session_id.as_deref() == Some(session)
                {
                    return;
                }
                if event.kind == "session.execution.failed"
                    && event.session_id.as_deref() == Some(session)
                {
                    panic!("the turn failed: {}", event.data["error"]);
                }
            }
            Ok(Err(err)) => panic!("bus closed: {err}"),
            Err(_) => {}
        }
    }
    panic!("timed out waiting for the turn to finish");
}

fn tool_outputs(
    store: &neurust_store::Store,
    session: &str,
) -> Vec<(String, Option<String>, Option<String>)> {
    store
        .transcript(session, None, 500)
        .unwrap()
        .into_iter()
        .flat_map(|entry| entry.parts)
        .filter(|part| part.kind == neurust_store::PartKind::Tool)
        .map(|part| (part.tool_name.unwrap_or_default(), part.tool_output, part.tool_error))
        .collect()
}

/// The whole chain, end to end: the parent calls `task`, a child session runs, and
/// the child's words come back inside the parent's own transcript.
#[tokio::test]
async fn a_subagent_runs_and_its_answer_reaches_the_parent() {
    let dir = tempfile::tempdir().unwrap();
    // 0: the parent calls `task`. 1: the child's turn. 2: the parent's reply.
    let mock = Mock::start_with(|_, index| match index {
        0 => with_tool_call(
            "task",
            &json!({
                "description": "find the failing test",
                "prompt": "Which test in the suite fails when Docker is down?"
            }),
        ),
        1 => with_text("the sandbox containment test skips without Docker"),
        _ => with_text("understood"),
    })
    .await;

    let (manager, bus, store) = manager(config_for(&mock.url), dir.path());
    let parent = manager.create(CreateOptions::default()).await.unwrap();
    let mut live_events = bus.subscribe();
    turn(&manager, &bus, &parent.id, "delegate this").await;

    let children = store.children_of(&parent.id).unwrap();
    let child_id = &children[0].id;
    let progress_events: Vec<_> = std::iter::from_fn(|| live_events.try_recv().ok())
        .filter(|event| event.kind == neurust::bus::kind::SESSION_DELEGATION_PROGRESS)
        .collect();
    assert!(
        progress_events.iter().any(|event| {
            !event.durable
                && event.data["child_session_id"] == *child_id
                && event.data["activity"]["activity"] == "step_started"
        }),
        "the child step was not forwarded as ephemeral parent progress: {progress_events:?}"
    );

    assert_eq!(mock.count(), 3, "the parent's step, the child's step, the parent's reply");

    // The child really is a session, with the parent recorded on it.
    let created = store.children_of(&parent.id).unwrap();
    assert_eq!(created.len(), 1, "expected exactly one child session");
    let child = &created[0];
    assert_eq!(child.agent_id.as_deref(), Some("general"), "the default subagent is `general`");
    assert_eq!(child.forked_from, None, "a subagent is not a fork");
    assert_eq!(child.title.as_deref(), Some("find the failing test"));

    let lifecycle = manager.replay(&parent.id, 0).unwrap().events;
    let started = lifecycle
        .iter()
        .find(|event| event.kind == neurust::bus::kind::SESSION_DELEGATION_STARTED)
        .expect("parent did not receive a durable delegation-start event");
    let finished = lifecycle
        .iter()
        .find(|event| event.kind == neurust::bus::kind::SESSION_DELEGATION_FINISHED)
        .expect("parent did not receive a durable delegation-finished event");
    assert_eq!(started.payload.parse::<Value>().unwrap()["child_session_id"], child.id);
    assert_eq!(finished.payload.parse::<Value>().unwrap()["outcome"], "succeeded");

    // The child answered, and the answer is in the child's transcript.
    let child_text: String = store
        .transcript(&child.id, None, 50)
        .unwrap()
        .into_iter()
        .flat_map(|entry| entry.parts)
        .filter_map(|part| part.text.clone())
        .collect::<Vec<_>>()
        .join("");
    assert!(
        child_text.contains("the sandbox containment test skips without Docker"),
        "the child did not run: {child_text}"
    );

    // And the parent saw it as a tool result.
    let parent_tools = tool_outputs(&store, &parent.id);
    let task = parent_tools
        .iter()
        .find(|(name, _, _)| name == "task")
        .expect("the parent did not run the task tool");
    assert!(task.1.is_some(), "the task tool reported an error: {:?}", task.2);
    assert!(
        task.1.as_deref().unwrap().contains("the sandbox containment test skips without Docker"),
        "the child answer did not reach the parent: {:?}",
        task.1
    );

    // The parent's *second* request carried the child's words back to the model.
    let second = mock.request(2);
    let rendered = serde_json::to_string(&second["messages"]).unwrap();
    assert!(
        rendered.contains("the sandbox containment test skips without Docker"),
        "the model was never shown the subagent's answer: {rendered}"
    );
}

/// Detached dispatch durably claims the child before returning its ID. The
/// caller can then inspect and collect the result after the child finishes.
#[tokio::test]
async fn detached_delegation_returns_a_durable_id_and_collectable_result() {
    let dir = tempfile::tempdir().unwrap();
    let mock = Mock::start_with(|_, _| with_text("background result")).await;
    let (manager, _bus, store) = manager(config_for(&mock.url), dir.path());
    let parent = manager.create(CreateOptions::default()).await.unwrap();
    let host = SubagentHost::new(manager.services_snapshot(), parent.id.clone(), 0, Vec::new());

    let child_id = host
        .dispatch(SubagentSpec {
            description: "run in the background".into(),
            prompt: "return a short result".into(),
            agent: None,
        })
        .await
        .expect("dispatch returns without awaiting the child turn");
    assert_eq!(
        store.execution_claim_attempt(&child_id).unwrap(),
        Some(1),
        "a restart can discover the dispatched child before its actor starts"
    );

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let status = host.inspect_child(&child_id, false).unwrap();
            if status["status"] != "running" && status["status"] != "queued" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("detached child should finish");
    let collected =
        host.inspect_child(&child_id, true).expect("completed child result is collectable");
    assert_eq!(collected["status"], "succeeded");
    assert_eq!(collected["result"], "background result");
    assert_eq!(mock.count(), 1);
    assert!(host.inspect_child("ses_unrelated", false).is_err());
}

#[tokio::test]
async fn interrupting_the_parent_cancels_detached_children_and_prevents_recovery() {
    use tokio::io::AsyncWriteExt;

    let dir = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (request_seen_tx, request_seen_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let Ok((mut socket, _)) = listener.accept().await else { return };
        let Some(_request) = read_request(&mut socket).await else { return };
        let _ = request_seen_tx.send(());
        let _ = release_rx.await;
        let payload = with_text("cancelled child answer");
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n{}",
            payload.len(),
            payload
        );
        let _ = socket.write_all(response.as_bytes()).await;
        let _ = socket.flush().await;
    });

    let (manager, bus, store) = manager(config_for(&url), dir.path());
    let parent = manager.create(CreateOptions::default()).await.unwrap();
    let host = SubagentHost::new(manager.services_snapshot(), parent.id.clone(), 0, Vec::new());
    let child_id = host
        .dispatch(SubagentSpec {
            description: "wait for cancellation".into(),
            prompt: "do not return before the provider responds".into(),
            agent: None,
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), request_seen_rx)
        .await
        .expect("child did not reach the provider")
        .expect("provider task stopped before request");

    manager.interrupt(&parent.id).await.unwrap();
    assert_eq!(host.inspect_child(&child_id, false).unwrap()["status"], "interrupted");
    let recovered = manager.recover().await.unwrap();
    assert!(
        recovered.iter().all(|entry| entry.session != child_id),
        "a child cancelled with its parent must not be recovered"
    );

    let mut events = bus.subscribe();
    let _ = release_tx.send(());
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(event) = events.recv().await
                && event.kind == neurust::bus::kind::SESSION_DELEGATION_FINISHED
                && event.data["child_session_id"] == child_id
            {
                break;
            }
        }
    })
    .await
    .expect("detached child should stop and publish its final lifecycle event");
    assert_eq!(store.execution_claim_attempt(&child_id).unwrap(), None);
}

/// Both child turns must reach the provider before either can finish. This
/// catches a regression where the batch API quietly becomes a serial loop.
#[tokio::test]
async fn a_batch_runs_independent_subagents_concurrently() {
    let dir = tempfile::tempdir().unwrap();
    let mock = Mock::start_with_parallel_children(|_, index| match index {
        0 => with_tool_call(
            "task",
            &json!({
                "tasks": [
                    {"description": "inspect tests", "prompt": "inspect tests"},
                    {"description": "inspect docs", "prompt": "inspect docs"}
                ]
            }),
        ),
        1 => with_text("test findings"),
        2 => with_text("documentation findings"),
        _ => with_text("combined findings"),
    })
    .await;

    let (manager, bus, store) = manager(config_for(&mock.url), dir.path());
    let parent = manager.create(CreateOptions::default()).await.unwrap();
    tokio::time::timeout(
        Duration::from_secs(5),
        turn(&manager, &bus, &parent.id, "inspect these independently"),
    )
    .await
    .expect("both delegated turns must reach the provider concurrently");

    assert_eq!(mock.count(), 4, "parent, two children, then parent follow-up");
    let children = store.children_of(&parent.id).unwrap();
    assert_eq!(children.len(), 2);
    let lifecycle = manager.replay(&parent.id, 0).unwrap().events;
    assert_eq!(
        lifecycle
            .iter()
            .filter(|event| event.kind == neurust::bus::kind::SESSION_DELEGATION_STARTED)
            .count(),
        2
    );
    assert_eq!(
        lifecycle
            .iter()
            .filter(|event| event.kind == neurust::bus::kind::SESSION_DELEGATION_FINISHED)
            .count(),
        2
    );
    let output = tool_outputs(&store, &parent.id)
        .into_iter()
        .find(|(name, _, _)| name == "task")
        .expect("parent did not record the task result");
    let result = output.1.expect("batch task failed");
    assert!(result.contains("test findings"), "first child result missing: {result}");
    assert!(result.contains("documentation findings"), "second child result missing: {result}");
}

/// A workflow runs independent prerequisites together, then passes their
/// reports into the dependent agent's actual provider request.
#[tokio::test]
async fn a_workflow_runs_dependencies_before_the_coordinator_stage() {
    let dir = tempfile::tempdir().unwrap();
    let mock = Mock::start_with_parallel_children(|_, index| match index {
        0 => with_tool_call(
            "task",
            &json!({
                "workflow": [
                    {"id": "code", "description": "inspect code", "prompt": "inspect code"},
                    {"id": "tests", "description": "inspect tests", "prompt": "inspect tests"},
                    {"id": "synthesize", "description": "synthesize findings", "prompt": "combine the reports", "depends_on": ["code", "tests"]}
                ]
            }),
        ),
        1 => with_text("CODE_REPORT_SENTINEL"),
        2 => with_text("TEST_REPORT_SENTINEL"),
        3 => with_text("combined workflow result"),
        _ => with_text("parent received workflow result"),
    })
    .await;

    let (manager, bus, store) = manager(config_for(&mock.url), dir.path());
    let parent = manager.create(CreateOptions::default()).await.unwrap();
    tokio::time::timeout(
        Duration::from_secs(5),
        turn(&manager, &bus, &parent.id, "coordinate the review"),
    )
    .await
    .expect("workflow stages should complete");

    assert_eq!(mock.count(), 5, "parent, two prerequisites, coordinator, parent follow-up");
    let coordinator_request = serde_json::to_string(&mock.request(3)["messages"]).unwrap();
    assert!(coordinator_request.contains("CODE_REPORT_SENTINEL"));
    assert!(coordinator_request.contains("TEST_REPORT_SENTINEL"));

    let children = store.children_of(&parent.id).unwrap();
    assert_eq!(children.len(), 3);
    let output = tool_outputs(&store, &parent.id)
        .into_iter()
        .find(|(name, _, _)| name == "task")
        .expect("parent did not record workflow output");
    let result = output.1.expect("workflow task failed");
    assert!(result.contains("synthesize findings [completed]"));
    assert!(result.contains("combined workflow result"));
}

/// A subagent's spend is real spend and has to be attributed to the child, not
/// folded into the parent. Otherwise a report of "what did this session cost"
/// would be quietly wrong for exactly the sessions that delegate the most.
#[tokio::test]
async fn a_subagents_spend_is_recorded_on_the_child() {
    let dir = tempfile::tempdir().unwrap();
    let mock = Mock::start_with(|_, index| match index {
        0 => with_tool_call("task", &json!({"description": "d", "prompt": "p"})),
        1 => with_text("child answer"),
        _ => with_text("done"),
    })
    .await;

    let (manager, bus, store) = manager(config_for(&mock.url), dir.path());
    let parent = manager.create(CreateOptions::default()).await.unwrap();
    turn(&manager, &bus, &parent.id, "delegate").await;

    let child =
        store.children_of(&parent.id).unwrap().into_iter().next().expect("no child session");
    assert!(child.tokens.input > 0, "the child spent nothing on the model");
    assert!(child.updated_at >= parent.updated_at - 1);

    // Both sessions are counted, because both were paid for.
    let report = store.usage_report(None, 30).unwrap();
    let total = report.by_model.iter().map(|row| row.messages).sum::<u64>();
    assert_eq!(total, 3, "usage must count the child's step as well as the parent's");
}

/// A child session is hidden from the session list — it exists for its parent,
/// not for the user — but it is not deleted, and it is still reachable.
#[tokio::test]
async fn a_subagent_is_hidden_from_the_session_list_but_kept() {
    let dir = tempfile::tempdir().unwrap();
    let mock = Mock::start_with(|_, index| match index {
        0 => with_tool_call("task", &json!({"description": "d", "prompt": "p"})),
        1 => with_text("child answer"),
        _ => with_text("done"),
    })
    .await;

    let (manager, bus, store) = manager(config_for(&mock.url), dir.path());
    let parent = manager.create(CreateOptions::default()).await.unwrap();
    turn(&manager, &bus, &parent.id, "delegate").await;

    let listed: Vec<String> = manager.list(50).await.unwrap().into_iter().map(|s| s.id).collect();
    assert_eq!(listed, vec![parent.id.clone()], "a subagent cluttered the session list");

    let child = store.children_of(&parent.id).unwrap()[0].clone();
    assert!(
        store.session(&child.id).unwrap().is_some(),
        "the child was deleted rather than hidden"
    );
}

/// The depth bound has to hold in the thing the model is actually sent. At the
/// limit `task` must not appear in the definitions, so there is nothing to call —
/// rather than a call that could only ever be refused.
#[tokio::test]
async fn the_task_tool_is_offered_at_the_top_level() {
    let dir = tempfile::tempdir().unwrap();
    let mock = Mock::start().await;
    let (manager, bus, _store) = manager(config_for(&mock.url), dir.path());
    let session = manager.create(CreateOptions::default()).await.unwrap();
    turn(&manager, &bus, &session.id, "hello").await;

    let request = mock.request(0);
    let tools = request["tools"].as_array().expect("the request had no tools");
    assert!(tools.iter().any(|tool| tool["name"] == "task"), "a top-level session cannot delegate");
}

/// The schema is the contract with the model, and `description` and `prompt` are
/// both load-bearing: one names the session, the other is the entire brief.
#[tokio::test]
async fn the_offered_task_schema_supports_single_and_parallel_tasks() {
    let dir = tempfile::tempdir().unwrap();
    let mock = Mock::start().await;
    let (manager, bus, _store) = manager(config_for(&mock.url), dir.path());
    let session = manager.create(CreateOptions::default()).await.unwrap();
    turn(&manager, &bus, &session.id, "hello").await;

    let task = mock.request(0)["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "task")
        .cloned()
        .expect("no task tool");
    let schema = &task["input_schema"];
    assert_eq!(schema["oneOf"][0]["required"], json!(["description", "prompt"]));
    assert_eq!(schema["oneOf"][1]["required"], json!(["tasks"]));
    assert_eq!(schema["oneOf"][2]["required"], json!(["workflow"]));
    assert_eq!(schema["properties"]["tasks"]["minItems"], 2);
    assert_eq!(schema["properties"]["tasks"]["maxItems"], 8);
    assert_eq!(
        schema["properties"]["tasks"]["items"]["required"],
        json!(["description", "prompt"])
    );
    assert_eq!(schema["properties"]["workflow"]["maxItems"], 8);
    assert_eq!(
        schema["properties"]["workflow"]["items"]["required"],
        json!(["id", "description", "prompt"])
    );
}

/// The guidance has to say the child cannot see this conversation. Without that
/// sentence a model writes "as discussed above" and the subagent gets a brief
/// with no context in it.
#[tokio::test]
async fn the_task_guidance_warns_that_the_child_cannot_see_the_conversation() {
    let guidance = picogent_tools::builtin().guidance(&neurust::agent::Agent::fallback());
    let task =
        guidance.iter().find(|entry| entry.name == "task").expect("no guidance for the task tool");
    assert!(
        task.line.contains("cannot see this conversation"),
        "the guidance does not warn the model: {}",
        task.line
    );
}

/// The bound itself, stated once so a test and a comment cannot disagree about
/// what "too deep" means.
#[test]
fn the_depth_bound_is_two() {
    assert_eq!(MAX_SUBAGENT_DEPTH, 2);
}
/// The bound, tested on a real chain rather than on the constant.
///
/// Parent → child → grandchild. The grandchild's request must not offer `task`
/// at all: a definition the model can see but cannot use costs a turn to fail,
/// and a tool that refuses is a tool that was offered.
#[tokio::test]
async fn a_grandchild_is_not_offered_the_task_tool() {
    let dir = tempfile::tempdir().unwrap();
    // 0: parent calls task. 1: child calls task. 2: grandchild answers.
    // 3: child answers. 4: parent answers.
    let mock = Mock::start_with(|_, index| match index {
        0 | 1 => {
            with_tool_call("task", &json!({"description": format!("level {index}"), "prompt": "p"}))
        }
        2 => with_text("deepest answer"),
        3 => with_text("middle answer"),
        _ => with_text("top answer"),
    })
    .await;

    let (manager, bus, store) = manager(config_for(&mock.url), dir.path());
    let parent = manager.create(CreateOptions::default()).await.unwrap();
    turn(&manager, &bus, &parent.id, "delegate twice").await;

    let child = store.children_of(&parent.id).unwrap();
    assert_eq!(child.len(), 1, "the child did not run");
    let grandchild = store.children_of(&child[0].id).unwrap();
    assert_eq!(
        grandchild.len(),
        1,
        "the grandchild did not run: {:#?}",
        store.children_of(&child[0].id)
    );

    // The grandchild's first request is index 2 — the one it was answered on.
    let deepest = mock.request(2);
    let tools = deepest["tools"].as_array().cloned().unwrap_or_default();
    assert!(
        !tools.iter().any(|tool| tool["name"] == "task"),
        "a session at the depth limit was still offered `task`"
    );
    assert!(
        tools.iter().any(|tool| tool["name"] == "read"),
        "the grandchild was offered no tools at all, which is a different bug"
    );

    // And the chain stopped there: no great-grandchild was created.
    assert!(store.children_of(&grandchild[0].id).unwrap().is_empty());
}
