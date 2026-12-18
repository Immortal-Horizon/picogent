//! `picogent sessions` and `picogent session <id>`.

use crate::cli::{ExportFormat, Format};
use crate::commands::{age, session_json};
use crate::runtime::Runtime;
use serde_json::json;
use std::path::Path;

pub fn list(
    runtime: &Runtime,
    limit: usize,
    pinned_only: bool,
    format: Format,
) -> Result<(), String> {
    let project = runtime.project_id()?;
    let mut sessions = runtime.store.sessions(&project, limit).map_err(|err| err.to_string())?;
    if pinned_only {
        sessions.retain(|session| session.pinned);
    }
    list_rows(&sessions, format)
}

pub fn list_rows(sessions: &[neurust_store::Session], format: Format) -> Result<(), String> {
    if format == Format::Json {
        let rows: Vec<_> = sessions.iter().map(session_json).collect();
        println!("{}", serde_json::to_string_pretty(&rows).map_err(|err| err.to_string())?);
        return Ok(());
    }

    if sessions.is_empty() {
        println!("no sessions yet");
        return Ok(());
    }

    println!("{:<28} {:<10} {:>7} {:>7} {:>9}  TITLE", "ID", "AGENT", "IN", "OUT", "COST");
    for session in sessions {
        let pin = if session.pinned { "★ " } else { "" };
        println!(
            "{:<28} {:<10} {:>7} {:>7} {:>9.4}  {}{}",
            session.id,
            session.agent_id.as_deref().unwrap_or("-"),
            session.tokens.input,
            session.tokens.output,
            session.cost,
            pin,
            session.title.as_deref().unwrap_or("(untitled)")
        );
    }
    Ok(())
}

/// Search visible transcript text across sessions in the current workspace.
pub fn search(runtime: &Runtime, query: &str, limit: usize, format: Format) -> Result<(), String> {
    let query = query.trim();
    if query.is_empty() {
        return Err("search query cannot be empty".into());
    }
    if query.chars().count() > 256 {
        return Err("search query exceeds the 256-character limit".into());
    }
    if limit == 0 {
        return Err("search result limit must be at least 1".into());
    }
    let project = runtime.project_id()?;
    let hits = runtime
        .store
        .search_messages(&project, query, limit.min(100))
        .map_err(|error| error.to_string())?;
    if format == Format::Json {
        println!("{}", serde_json::to_string_pretty(&hits).map_err(|error| error.to_string())?);
        return Ok(());
    }
    if hits.is_empty() {
        println!("no session messages match {query:?}");
        return Ok(());
    }
    println!("{:<28} {:<28} {:<10} EXCERPT", "SESSION", "MESSAGE", "ROLE");
    for hit in hits {
        let excerpt = hit.excerpt.replace(['\r', '\n'], " ");
        println!("{:<28} {:<28} {:<10} {}", hit.session_id, hit.message_id, hit.role, excerpt);
    }
    Ok(())
}

/// Prints a session's durable event log.
///
/// This is the replay surface: what the log holds is what a restart would
/// reconstruct, independent of the message/part projection.
pub fn replay(runtime: &Runtime, id: &str, after: i64, format: Format) -> Result<(), String> {
    let manager = &runtime.manager;
    let page = manager.replay(id, after).map_err(|err| err.to_string())?;
    replay_data(id, after, &serde_json::to_value(page).map_err(|err| err.to_string())?, format)
}

pub fn replay_data(
    id: &str,
    after: i64,
    page: &serde_json::Value,
    format: Format,
) -> Result<(), String> {
    let cursor = page.get("cursor").and_then(serde_json::Value::as_i64).unwrap_or_default();
    let events = page
        .get("events")
        .and_then(serde_json::Value::as_array)
        .ok_or("daemon replay response has no events")?;
    if format == Format::Json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "session": id,
                "after": after,
                "cursor": cursor,
                "events": events,
            }))
            .map_err(|err| err.to_string())?
        );
        return Ok(());
    }

    if events.is_empty() {
        println!("no events after seq {after} (cursor {cursor})");
        return Ok(());
    }
    println!("{:<5} {:<34} PAYLOAD", "SEQ", "EVENT");
    for event in events {
        let seq = event.get("seq").and_then(serde_json::Value::as_i64).unwrap_or_default();
        let kind = event.get("type").and_then(serde_json::Value::as_str).unwrap_or("unknown");
        let payload = event.get("payload").and_then(serde_json::Value::as_str).unwrap_or("");
        println!("{seq:<5} {kind:<34} {}", summarise(payload));
    }
    println!("\ncursor {cursor}");
    Ok(())
}

/// One-line gist of an event payload: its leading keys, not its whole body.
fn summarise(payload: &str) -> String {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(payload) else {
        return payload.chars().take(60).collect();
    };
    match value.as_object() {
        Some(map) if !map.is_empty() => {
            map.keys().take(3).cloned().collect::<Vec<String>>().join(", ")
        }
        _ => payload.chars().take(60).collect(),
    }
}

pub fn show(runtime: &Runtime, id: &str, format: Format) -> Result<(), String> {
    show_data(&session_data(runtime, id)?, format)
}

pub(crate) fn session_data(runtime: &Runtime, id: &str) -> Result<serde_json::Value, String> {
    let session = runtime
        .store
        .session(id)
        .map_err(|err| err.to_string())?
        .ok_or_else(|| format!("session `{id}` not found"))?;
    let history = runtime.store.messages_with_parts(id, 10_000).map_err(|err| err.to_string())?;

    let messages: Vec<_> = history
        .iter()
        .map(|entry| {
            json!({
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
    let data = json!({
        "session": session_json(&session),
        "duration": age(session.created_at, session.updated_at),
        "messages": messages,
    });
    Ok(data)
}

/// Exports a transcript as JSON or Markdown to stdout or a file.
pub fn export(
    runtime: &Runtime,
    id: &str,
    format: ExportFormat,
    output: Option<&Path>,
) -> Result<(), String> {
    let data = session_data(runtime, id)?;
    let content = render_export(&data, format)?;
    if let Some(path) = output {
        std::fs::write(path, content).map_err(|error| {
            format!("could not write session export to {}: {error}", path.display())
        })?;
    } else {
        print!("{content}");
    }
    Ok(())
}

pub fn render_export(data: &serde_json::Value, format: ExportFormat) -> Result<String, String> {
    match format {
        ExportFormat::Json => serde_json::to_string_pretty(data).map_err(|error| error.to_string()),
        ExportFormat::Markdown => render_markdown(data),
    }
}

fn render_markdown(data: &serde_json::Value) -> Result<String, String> {
    let session = data.get("session").ok_or("session export has no session")?;
    let messages = data
        .get("messages")
        .and_then(serde_json::Value::as_array)
        .ok_or("session export has no messages")?;
    let id = session.get("id").and_then(serde_json::Value::as_str).unwrap_or("unknown");
    let title = session.get("title").and_then(serde_json::Value::as_str).unwrap_or(id);
    let mut output = format!("# {title}\n\nSession: `{id}`\n");
    if let Some(agent) = session.get("agent").and_then(serde_json::Value::as_str) {
        output.push_str(&format!("\nAgent: `{agent}`\n"));
    }
    if let Some(model) = session.get("model").and_then(serde_json::Value::as_str) {
        output.push_str(&format!("\nModel: `{model}`\n"));
    }
    output.push('\n');

    for entry in messages {
        let role = entry.get("role").and_then(serde_json::Value::as_str).unwrap_or("assistant");
        let parts = entry
            .get("parts")
            .and_then(serde_json::Value::as_array)
            .ok_or("session export message has no parts")?;
        for part in parts {
            match part.get("kind").and_then(serde_json::Value::as_str).unwrap_or("") {
                "text" => {
                    if let Some(text) = part.get("text").and_then(serde_json::Value::as_str)
                        && !text.trim().is_empty()
                    {
                        output.push_str(&format!("## {}\n\n{}\n\n", title_case(role), text));
                    }
                }
                "tool" => {
                    let name =
                        part.get("tool_name").and_then(serde_json::Value::as_str).unwrap_or("tool");
                    let status = part
                        .get("tool_status")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("unknown");
                    output.push_str(&format!("### Tool: {name} ({status})\n\n"));
                    for field in ["tool_input", "tool_output", "tool_error"] {
                        if let Some(value) = part.get(field).and_then(serde_json::Value::as_str)
                            && !value.is_empty()
                        {
                            output.push_str(&format!("{}\n\n", markdown_code_block(value)));
                        }
                    }
                }
                _ => {}
            }
        }
    }
    Ok(output)
}

fn markdown_code_block(value: &str) -> String {
    let mut longest = 0;
    let mut run = 0;
    for character in value.chars() {
        if character == '`' {
            run += 1;
        } else {
            longest = longest.max(run);
            run = 0;
        }
    }
    longest = longest.max(run);
    let fence = "`".repeat(longest.max(2) + 1);
    format!("{fence}text\n{value}\n{fence}")
}

fn title_case(role: &str) -> &str {
    match role {
        "user" => "User",
        "assistant" => "Assistant",
        "system" => "System",
        _ => "Message",
    }
}

pub fn show_data(data: &serde_json::Value, format: Format) -> Result<(), String> {
    if format == Format::Json {
        println!("{}", serde_json::to_string_pretty(data).map_err(|err| err.to_string())?);
        return Ok(());
    }

    let session = data.get("session").ok_or("daemon session response has no session")?;
    let messages = data
        .get("messages")
        .and_then(serde_json::Value::as_array)
        .ok_or("daemon session response has no messages")?;
    println!(
        "session {} · agent {} · model {} · {} · ${:.4}",
        session.get("id").and_then(serde_json::Value::as_str).unwrap_or("-"),
        session.get("agent").and_then(serde_json::Value::as_str).unwrap_or("-"),
        session.get("model").and_then(serde_json::Value::as_str).unwrap_or("-"),
        data.get("duration").and_then(serde_json::Value::as_str).unwrap_or("-"),
        session.get("cost").and_then(serde_json::Value::as_f64).unwrap_or_default()
    );
    println!();

    for entry in messages {
        let role = entry.get("role").and_then(serde_json::Value::as_str).unwrap_or("assistant");
        let parts = entry
            .get("parts")
            .and_then(serde_json::Value::as_array)
            .ok_or("daemon session message has no parts")?;
        for part in parts {
            match part.get("kind").and_then(serde_json::Value::as_str).unwrap_or("") {
                "text" => {
                    if let Some(text) = part
                        .get("text")
                        .and_then(serde_json::Value::as_str)
                        .filter(|text| !text.trim().is_empty())
                    {
                        println!("{role}: {}", text.trim());
                    }
                }
                "reasoning" => {}
                "tool" => {
                    let name =
                        part.get("tool_name").and_then(serde_json::Value::as_str).unwrap_or("tool");
                    let status = part
                        .get("tool_status")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("pending");
                    let status = match status {
                        "pending" => "Pending",
                        "running" => "Running",
                        "completed" => "Completed",
                        "error" => "Error",
                        _ => "Pending",
                    };
                    if let Some(error) = part.get("tool_error").and_then(serde_json::Value::as_str)
                    {
                        println!("  [{name}] {status}: {}", error.trim());
                    } else if let Some(output) =
                        part.get("tool_output").and_then(serde_json::Value::as_str)
                    {
                        let first = output.lines().next().unwrap_or("").trim();
                        println!("  [{name}] {status}: {first}");
                    }
                }
                _ => {}
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod export_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn markdown_export_preserves_tool_output_inside_a_safe_code_fence() {
        let data = json!({
            "session": {"id": "ses_1", "title": "A session", "agent": "build"},
            "messages": [{
                "role": "assistant",
                "parts": [
                    {"kind": "text", "text": "I found it."},
                    {"kind": "tool", "tool_name": "shell", "tool_status": "completed",
                     "tool_output": "result\n````\nend"}
                ]
            }]
        });

        let markdown = render_markdown(&data).expect("render export");
        assert!(markdown.contains("## Assistant\n\nI found it."));
        assert!(markdown.contains("`````text\nresult\n````\nend\n`````"));
    }

    #[test]
    fn export_renderer_supports_markdown_and_json_for_frontends() {
        let data = json!({
            "session": {"id": "ses_2", "title": "Export me"},
            "messages": []
        });

        let markdown = render_export(&data, ExportFormat::Markdown).expect("render Markdown");
        assert!(markdown.starts_with("# Export me"));
        let json = render_export(&data, ExportFormat::Json).expect("render JSON");
        assert_eq!(serde_json::from_str::<serde_json::Value>(&json).unwrap(), data);
    }
}
