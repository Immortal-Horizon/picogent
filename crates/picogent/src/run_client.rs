//! Headless run transport and presentation for the `picogent` executable.

use picogent_client::{ClientMode, HeadlessRunRequest, WorkspaceClient};
use picogent_engine::cli::Format;
use std::path::Path;

pub async fn run(
    workspace: &Path,
    mode: &str,
    input: HeadlessRunRequest,
    format: Format,
) -> Result<(), String> {
    let policy = picogent_engine::daemon::ensure_running_endpoint_policy().await?;
    let client_mode = match mode {
        "deny" => ClientMode::Deny,
        "auto" => ClientMode::Auto,
        "bypass" => ClientMode::Bypass,
        _ => ClientMode::Interactive,
    };
    let client = WorkspaceClient::new(workspace.to_path_buf())
        .with_mode(client_mode)
        .with_endpoint_policy(policy);
    let prepared = client.prepare_run(input).await?;
    let mut session_id = None;
    let mut run_started = false;
    let mut turn_error = None;

    client
        .run_stream(&prepared, |response| match response.status.as_str() {
            "started" => {
                run_started = true;
                session_id = response
                    .data
                    .get("session_id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned);
                if format == Format::Default {
                    eprintln!("session {}", session_id.as_deref().unwrap_or("?"));
                    if let Some(model) = response.data.get("model").and_then(serde_json::Value::as_str)
                    {
                        eprintln!("model   {model}");
                    }
                    if let Some(agent) = response.data.get("agent").and_then(serde_json::Value::as_str)
                    {
                        eprintln!("agent   {agent}");
                    }
                    if response.data.get("deny_note").and_then(serde_json::Value::as_bool)
                        == Some(true)
                    {
                        eprintln!(
                            "note    tool permissions default to deny in headless mode; pass --auto or --yolo to allow them"
                        );
                    }
                    eprintln!();
                }
                true
            }
            "event" => {
                render_event(&response.data, format);
                true
            }
            "finished" => {
                session_id = response
                    .data
                    .get("session_id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
                    .or_else(|| session_id.clone());
                false
            }
            "error" => {
                turn_error = response
                    .data
                    .get("error")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
                    .or_else(|| Some("daemon could not start the run".to_owned()));
                false
            }
            status => {
                turn_error = Some(format!("unexpected daemon run status `{status}`"));
                false
            }
        })
        .await
        .map_err(|error| error.to_string())?;

    if turn_error.is_some() && !run_started {
        return Err(turn_error.unwrap_or_default());
    }
    if let Some(id) = session_id {
        let transcript = client.attach_session(id).transcript(10_000).await?;
        render_transcript(&transcript, format)?;
    }
    if let Some(error) = turn_error {
        return Err(error);
    }
    Ok(())
}

fn render_event(event: &serde_json::Value, format: Format) {
    match format {
        Format::Silent => {}
        Format::Json => println!("{event}"),
        Format::Default => render_human_event(event),
        _ => {}
    }
}

fn render_human_event(event: &serde_json::Value) {
    use neurust::bus::kind;

    let event_kind = event
        .get("type")
        .or_else(|| event.get("kind"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let data = event.get("data").unwrap_or(&serde_json::Value::Null);
    match event_kind {
        kind::STEP_STARTED => {
            let model = data.get("model").and_then(serde_json::Value::as_str).unwrap_or("");
            let step = data.get("step").and_then(serde_json::Value::as_u64).unwrap_or(0);
            if model.is_empty() {
                eprintln!("── step {step}");
            } else {
                eprintln!("── step {step} · {model}");
            }
        }
        kind::MESSAGE_PART_UPDATED => {
            let Some(name) = data.get("tool_name").and_then(serde_json::Value::as_str) else {
                return;
            };
            let status = data.get("tool_status").and_then(serde_json::Value::as_str).unwrap_or("");
            let marker = match status {
                "completed" => "✓",
                "error" => "✗",
                _ => "·",
            };
            if let Some(detail) = data
                .get("tool_error")
                .or_else(|| data.get("tool_output"))
                .and_then(serde_json::Value::as_str)
            {
                if let Some(line) = detail.lines().find(|line| !line.trim().is_empty()) {
                    let line = line.trim();
                    let short = if line.chars().count() > 160 {
                        format!("{}…", line.chars().take(157).collect::<String>())
                    } else {
                        line.to_owned()
                    };
                    eprintln!("   {marker} {name}: {short}");
                }
            } else {
                eprintln!("   {marker} {name}");
            }
        }
        kind::TOOL_CALLED => {
            if let Some(name) = data.get("name").and_then(serde_json::Value::as_str) {
                eprintln!("   ⚙ {name}");
            }
        }
        kind::SESSION_EXECUTION_SUCCEEDED => eprintln!("\n── done"),
        kind::SESSION_EXECUTION_FAILED => eprintln!("\n── failed"),
        kind::SESSION_EXECUTION_INTERRUPTED => eprintln!("\n── interrupted"),
        _ => {}
    }
}

fn render_transcript(data: &serde_json::Value, format: Format) -> Result<(), String> {
    let session = &data["session"];
    let messages = data["messages"].as_array().cloned().unwrap_or_default();
    match format {
        Format::Json => {
            let messages: Vec<_> = messages
                .into_iter()
                .map(|message| {
                    serde_json::json!({
                        "sessionID": message["id"],
                        "role": message["role"],
                        "created": message["created"],
                        "parts": message["parts"],
                    })
                })
                .collect();
            println!(
                "{}",
                serde_json::to_string_pretty(
                    &serde_json::json!({"session": session, "messages": messages})
                )
                .map_err(|error| error.to_string())?
            );
        }
        Format::Default if !session.is_null() => {
            eprintln!(
                "\nsession {} · {} in · {} out · ${:.4}",
                session["id"].as_str().unwrap_or("?"),
                session["tokens"]["input"].as_u64().unwrap_or(0),
                session["tokens"]["output"].as_u64().unwrap_or(0),
                session["cost"].as_f64().unwrap_or(0.0)
            );
        }
        _ => {}
    }
    Ok(())
}
