//! CLI `run`: create (or resume) a session, run one turn, stream the events.
//!
//! This is the headless path. It subscribes to the bus *before* prompting so no
//! event can be missed, and exits when the turn reaches a terminal state.

use crate::cli::Format;
use crate::run_service::RunService;
use crate::runtime::Runtime;
use neurust::bus::{Event, kind};
use serde_json::json;

/// Events that only drive the live text view; not interesting as records.
fn is_delta(kind: &str) -> bool {
    matches!(kind, kind::TEXT_DELTA | kind::REASONING_DELTA | kind::MESSAGE_PART_DELTA)
}

pub async fn execute(runtime: &Runtime, options: RunOptions) -> Result<(), String> {
    let mut started = start(runtime, options).await?;
    if !started.has_turn {
        return emit_transcript(runtime, &started.session.id, started.format).await;
    }
    render_start(&started);
    let outcome = follow(
        runtime,
        &mut started.events,
        &started.session.id,
        &mut started.replay_cursor,
        started.format,
    )
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    emit_transcript(runtime, &started.session.id, started.format).await?;
    outcome
}

pub struct StartedRun {
    pub session: neurust_store::Session,
    pub events: tokio::sync::broadcast::Receiver<Event>,
    pub format: Format,
    pub model: String,
    pub agent: String,
    pub deny_note: bool,
    pub has_turn: bool,
    pub replay_cursor: i64,
}

/// Resolves and submits a turn while subscribing before the first event.
pub async fn start(runtime: &Runtime, options: RunOptions) -> Result<StartedRun, String> {
    for recovery in runtime.recover().await? {
        if options.format == Format::Default {
            eprintln!("recovered session {}: {}", recovery.session, recovery.reason);
        }
    }

    let started = RunService::new(runtime)
        .start(crate::run_service::StartRequest {
            text: &options.text,
            session: options.session.as_deref(),
            continue_last: options.continue_last,
            model: options.model.as_deref(),
            agent: options.agent.as_deref(),
            new_session_id: options.session_id.as_deref(),
            submission_id: options.submission_id.as_deref(),
            permission_mode: options.permission_mode,
        })
        .await?;
    Ok(StartedRun {
        session: started.session,
        events: started.events,
        format: options.format,
        model: started.model,
        agent: started.agent,
        deny_note: started.deny_note,
        has_turn: started.has_turn,
        replay_cursor: started.replay_cursor,
    })
}

fn render_start(started: &StartedRun) {
    if started.format != Format::Default {
        return;
    }
    eprintln!("session {}", started.session.id);
    eprintln!("model   {}", started.model);
    eprintln!("agent   {}", started.agent);
    if started.deny_note {
        eprintln!(
            "note    tool permissions default to deny in headless mode; \
             pass --auto or --yolo to allow them"
        );
    }
    eprintln!();
}

pub struct RunOptions {
    pub text: String,
    pub session: Option<String>,
    pub continue_last: bool,
    pub model: Option<String>,
    pub agent: Option<String>,
    pub format: Format,
    pub permission_mode: neurust::permission::Mode,
    pub session_id: Option<String>,
    pub submission_id: Option<String>,
}

/// Streams events until the turn reaches a terminal state.
async fn follow(
    runtime: &Runtime,
    events: &mut tokio::sync::broadcast::Receiver<Event>,
    session_id: &str,
    cursor: &mut i64,
    format: Format,
) -> Result<(), String> {
    let live = format == Format::Default;
    loop {
        match tokio::time::timeout(std::time::Duration::from_millis(250), events.recv()).await {
            Err(_) => {
                if let Some(terminal) = crate::run_service::RunService::new(runtime)
                    .poll_terminal(session_id, cursor)?
                {
                    if terminal.kind == kind::SESSION_EXECUTION_FAILED {
                        let reason = terminal
                            .data
                            .get("error")
                            .and_then(|value| value.as_str())
                            .unwrap_or("turn failed");
                        return Err(reason.to_string());
                    }
                    return Ok(());
                }
            }
            Ok(Ok(event)) => {
                if event.session_id.as_deref() != Some(session_id) {
                    continue;
                }
                if let Some(seq) = event.seq {
                    *cursor = (*cursor).max(seq);
                }
                match format {
                    Format::Json => {
                        // Newline-delimited JSON, one object per event.
                        println!("{}", serde_json::to_string(&event).unwrap_or_default());
                    }
                    _ => render(&event, live),
                }
                if is_terminal(&event.kind) {
                    let failed = matches!(event.kind.as_str(), kind::SESSION_EXECUTION_FAILED);
                    if failed {
                        let reason = event
                            .data
                            .get("error")
                            .and_then(|value| value.as_str())
                            .unwrap_or("turn failed");
                        return Err(reason.to_string());
                    }
                    return Ok(());
                }
            }
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped))) => {
                // A lagging subscriber loses live smoothness only; the durable
                // transcript is read back below.
                if live {
                    eprintln!("(event stream lagged, {skipped} events skipped)");
                }
            }
            Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => {
                return Err("event stream closed before the turn finished".to_string());
            }
        }
    }
}

fn is_terminal(event_kind: &str) -> bool {
    matches!(
        event_kind,
        kind::SESSION_EXECUTION_SUCCEEDED
            | kind::SESSION_EXECUTION_FAILED
            | kind::SESSION_EXECUTION_INTERRUPTED
    )
}

/// Human-readable rendering of one event.
fn render(event: &Event, live: bool) {
    render_event_data(&event.kind, &event.data, live)
}

pub fn render_serialized_event(event: &serde_json::Value) {
    let event_kind = event
        .get("type")
        .or_else(|| event.get("kind"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let data = event.get("data").unwrap_or(&serde_json::Value::Null);
    render_event_data(event_kind, data, true);
}

fn render_event_data(event_kind: &str, data: &serde_json::Value, live: bool) {
    if !live || is_delta(event_kind) {
        return;
    }
    match event_kind {
        kind::STEP_STARTED => {
            let model = short_model(data);
            if model.is_empty() {
                eprintln!("── step {}", data_u64(data, "step"));
            } else {
                eprintln!("── step {} · {model}", data_u64(data, "step"));
            }
        }
        kind::TEXT_DELTA => {
            // Printed incrementally so the transcript reads like a terminal.
            if let Some(delta) = data.get("delta").and_then(|v| v.as_str()) {
                print!("{delta}");
                use std::io::Write;
                let _ = std::io::stdout().flush();
            }
        }
        kind::MESSAGE_PART_UPDATED => render_part_data(data),
        kind::TOOL_CALLED => {
            if let Some(name) = data.get("name").and_then(|v| v.as_str()) {
                eprintln!("   ⚙ {name}");
            }
        }
        kind::SESSION_EXECUTION_SUCCEEDED => eprintln!("\n── done"),
        kind::SESSION_EXECUTION_FAILED => eprintln!("\n── failed"),
        kind::SESSION_EXECUTION_INTERRUPTED => eprintln!("\n── interrupted"),
        _ => {}
    }
}

fn render_part_data(data: &serde_json::Value) {
    let Some(name) = data.get("tool_name").and_then(|v| v.as_str()) else {
        return;
    };
    let status = data.get("tool_status").and_then(|v| v.as_str()).unwrap_or("");
    let marker = match status {
        "completed" => "✓",
        "error" => "✗",
        _ => "·",
    };
    if let Some(error) = data.get("tool_error").and_then(|v| v.as_str()) {
        eprintln!("   {marker} {name}: {}", first_line(error));
    } else if let Some(output) = data.get("tool_output").and_then(|v| v.as_str()) {
        let text = output.trim();
        if !text.is_empty() {
            eprintln!("   {marker} {name}: {}", first_line(text));
        }
    }
}

fn first_line(text: &str) -> String {
    let line = text.lines().find(|line| !line.trim().is_empty()).unwrap_or("").trim();
    if line.chars().count() > 160 {
        let head: String = line.chars().take(157).collect();
        format!("{head}…")
    } else {
        line.to_string()
    }
}

fn data_u64(data: &serde_json::Value, key: &str) -> u64 {
    data.get(key).and_then(|value| value.as_u64()).unwrap_or(0)
}

fn short_model(data: &serde_json::Value) -> String {
    data.get("model").and_then(|value| value.as_str()).unwrap_or("").to_string()
}

/// Prints the durable transcript, which is what actually happened.
async fn emit_transcript(
    runtime: &Runtime,
    session_id: &str,
    format: Format,
) -> Result<(), String> {
    let history =
        runtime.store.messages_with_parts(session_id, 10_000).map_err(|err| err.to_string())?;
    let session = runtime.store.session(session_id).map_err(|err| err.to_string())?;

    match format {
        Format::Json => {
            let lines: Vec<serde_json::Value> = history
                .iter()
                .map(|entry| {
                    json!({
                        "sessionID": entry.message.id,
                        "role": entry.message.role,
                        "created": entry.message.created_at,
                        "parts": entry.parts,
                    })
                })
                .collect();
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "session": session,
                    "messages": lines,
                }))
                .unwrap_or_default()
            );
        }
        Format::Silent => {}
        _ => {
            if let Some(session) = &session {
                eprintln!(
                    "\nsession {} · {} in · {} out · ${:.4}",
                    session.id, session.tokens.input, session.tokens.output, session.cost
                );
            }
        }
    }
    Ok(())
}
