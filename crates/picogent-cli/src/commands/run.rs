//! CLI `run`: create (or resume) a session, run one turn, stream the events.
//!
//! This is the headless path. It subscribes to the bus *before* prompting so no
//! event can be missed, and exits when the turn reaches a terminal state.

use crate::cli::Format;
use crate::runtime::Runtime;
use picogent_engine::bus::{Event, kind};
use picogent_engine::session::{CreateOptions, PromptInput, SessionManager};
use serde_json::json;

/// Events that only drive the live text view; not interesting as records.
fn is_delta(kind: &str) -> bool {
    matches!(kind, kind::TEXT_DELTA | kind::REASONING_DELTA | kind::MESSAGE_PART_DELTA)
}

pub async fn execute(runtime: &Runtime, options: RunOptions) -> Result<(), String> {
    let manager = runtime.session_manager(options.mode);

    if options.text.trim().is_empty() && options.session.is_none() {
        return Err("nothing to do: pass a prompt, or --session <id>".to_string());
    }

    // Anything a previous process left mid-turn is resolved before this run
    // starts one of its own.
    for recovery in runtime.recover(options.mode).await? {
        if options.format == Format::Default {
            eprintln!("recovered session {}: {}", recovery.session, recovery.reason);
        }
    }

    // Subscribe before prompting so the first event cannot be missed.
    let mut events = runtime.bus.subscribe();

    let session = match resolve_session(&manager, &options).await? {
        Some(session) => session,
        None => manager
            .create(CreateOptions {
                title: None,
                agent: options.agent.clone(),
                model: options.model.clone(),
                ..Default::default()
            })
            .await
            .map_err(|err| err.to_string())?,
    };

    if options.text.trim().is_empty() {
        // Resuming without new input: report the transcript and stop.
        emit_transcript(runtime, &session.id, options.format).await?;
        return Ok(());
    }

    if options.format == Format::Default {
        eprintln!("session {}", session.id);
        eprintln!("model   {}", runtime.describe_model(&options));
        eprintln!("agent   {}", options.agent.as_deref().unwrap_or("build"));
        if options.mode == picogent_engine::permission::Mode::DenyAll {
            eprintln!(
                "note    tool permissions default to deny in headless mode; \
                 pass --auto or --yolo to allow them"
            );
        }
        eprintln!();
    }

    // A leading `/name` is expanded before the prompt is built, so a headless
    // run gets the same commands a TUI session does. An unknown slash command is
    // not an error here: it is a message the user wants sent, and `run` has
    // always sent whatever it was given.
    let commands = picogent_engine::session::discover_commands(&runtime.cwd, &runtime.cwd);
    let expansion = picogent_engine::command::resolve(&options.text, &commands);
    let text = expansion.as_ref().map_or_else(|| options.text.clone(), |e| e.text.clone());
    // A command's `agent:` and `model:` are honoured, not parsed and ignored.
    // Ordered agent-then-model so the model resolves against the agent it
    // belongs to. A switch that fails stops the turn rather than running it on
    // the wrong one, which is what "silently does nothing" looks like.
    if let Some(expansion) = &expansion {
        if let Some(agent) = &expansion.agent {
            manager
                .switch_agent(&session.id, agent)
                .await
                .map_err(|err| format!("/{} wants agent `{agent}`: {err}", expansion.command))?;
        }
        if let Some(model) = &expansion.model {
            manager
                .switch_model(&session.id, model)
                .await
                .map_err(|err| format!("/{} wants model `{model}`: {err}", expansion.command))?;
        }
    }

    manager
        .prompt(
            &session.id,
            PromptInput { text, agent: options.agent.clone(), ..Default::default() },
        )
        .await
        .map_err(|err| err.to_string())?;

    let outcome = follow(&mut events, &session.id, options.format).await;

    // Give the store a moment to flush the final message before we read it back.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    emit_transcript(runtime, &session.id, options.format).await?;
    outcome
}

pub struct RunOptions {
    pub text: String,
    pub session: Option<String>,
    pub continue_last: bool,
    pub model: Option<String>,
    pub agent: Option<String>,
    pub format: Format,
    pub mode: picogent_engine::permission::Mode,
}

/// Resolves an explicit `--session` or the most recent session for `--continue`.
async fn resolve_session(
    manager: &SessionManager,
    options: &RunOptions,
) -> Result<Option<picogent_store::Session>, String> {
    if let Some(id) = &options.session {
        return manager.get(id).await.map(Some).map_err(|err| err.to_string());
    }
    if options.continue_last {
        let sessions = manager.list(1).await.map_err(|err| err.to_string())?;
        return Ok(sessions.into_iter().next());
    }
    Ok(None)
}

/// Streams events until the turn reaches a terminal state.
async fn follow(
    events: &mut tokio::sync::broadcast::Receiver<Event>,
    session_id: &str,
    format: Format,
) -> Result<(), String> {
    let live = format == Format::Default;
    loop {
        match events.recv().await {
            Ok(event) => {
                if event.session_id.as_deref() != Some(session_id) {
                    continue;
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
            Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                // A lagging subscriber loses live smoothness only; the durable
                // transcript is read back below.
                if live {
                    eprintln!("(event stream lagged, {skipped} events skipped)");
                }
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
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
    if !live || is_delta(&event.kind) {
        return;
    }
    match event.kind.as_str() {
        kind::STEP_STARTED => {
            let model = short_model(&event.data);
            if model.is_empty() {
                eprintln!("── step {}", data_u64(&event.data, "step"));
            } else {
                eprintln!("── step {} · {model}", data_u64(&event.data, "step"));
            }
        }
        kind::TEXT_DELTA => {
            // Printed incrementally so the transcript reads like a terminal.
            if let Some(delta) = event.data.get("delta").and_then(|v| v.as_str()) {
                print!("{delta}");
                use std::io::Write;
                let _ = std::io::stdout().flush();
            }
        }
        kind::MESSAGE_PART_UPDATED => render_part(event),
        kind::TOOL_CALLED => {
            if let Some(name) = event.data.get("name").and_then(|v| v.as_str()) {
                eprintln!("   ⚙ {name}");
            }
        }
        kind::SESSION_EXECUTION_SUCCEEDED => eprintln!("\n── done"),
        kind::SESSION_EXECUTION_FAILED => eprintln!("\n── failed"),
        kind::SESSION_EXECUTION_INTERRUPTED => eprintln!("\n── interrupted"),
        _ => {}
    }
}

fn render_part(event: &Event) {
    let Some(name) = event.data.get("tool_name").and_then(|v| v.as_str()) else {
        return;
    };
    let status = event.data.get("tool_status").and_then(|v| v.as_str()).unwrap_or("");
    let marker = match status {
        "completed" => "✓",
        "error" => "✗",
        _ => "·",
    };
    if let Some(error) = event.data.get("tool_error").and_then(|v| v.as_str()) {
        eprintln!("   {marker} {name}: {}", first_line(error));
    } else if let Some(output) = event.data.get("tool_output").and_then(|v| v.as_str()) {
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
