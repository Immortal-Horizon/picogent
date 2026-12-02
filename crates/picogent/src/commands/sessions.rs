//! `picogent sessions` and `picogent session <id>`.

use crate::cli::Format;
use crate::commands::{age, session_json};
use crate::runtime::Runtime;
use serde_json::json;

pub fn list(runtime: &Runtime, limit: usize, format: Format) -> Result<(), String> {
    let project = runtime.project_id()?;
    let sessions = runtime.store.sessions(&project, limit).map_err(|err| err.to_string())?;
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
        println!(
            "{:<28} {:<10} {:>7} {:>7} {:>9.4}  {}",
            session.id,
            session.agent_id.as_deref().unwrap_or("-"),
            session.tokens.input,
            session.tokens.output,
            session.cost,
            session.title.as_deref().unwrap_or("(untitled)")
        );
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

    if format == Format::Json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "session": id,
                "after": after,
                "cursor": page.cursor,
                "events": page.events,
            }))
            .map_err(|err| err.to_string())?
        );
        return Ok(());
    }

    if page.events.is_empty() {
        println!("no events after seq {after} (cursor {})", page.cursor);
        return Ok(());
    }
    println!("{:<5} {:<34} PAYLOAD", "SEQ", "EVENT");
    for event in &page.events {
        println!("{:<5} {:<34} {}", event.seq, event.kind, summarise(&event.payload));
    }
    println!("\ncursor {}", page.cursor);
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
    let session = runtime
        .store
        .session(id)
        .map_err(|err| err.to_string())?
        .ok_or_else(|| format!("session `{id}` not found"))?;
    let history = runtime.store.messages_with_parts(id, 10_000).map_err(|err| err.to_string())?;

    if format == Format::Json {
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
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "session": session_json(&session),
                "duration": age(session.created_at, session.updated_at),
                "messages": messages,
            }))
            .map_err(|err| err.to_string())?
        );
        return Ok(());
    }

    println!(
        "session {} · agent {} · model {} · {} · ${:.4}",
        session.id,
        session.agent_id.as_deref().unwrap_or("-"),
        session.model_ref.as_deref().unwrap_or("-"),
        age(session.created_at, session.updated_at),
        session.cost
    );
    println!();

    for entry in &history {
        for part in &entry.parts {
            match part.kind {
                neurust_store::PartKind::Text => {
                    if let Some(text) = part.text.as_deref().filter(|t| !t.trim().is_empty()) {
                        let role = match entry.message.role {
                            neurust_store::Role::User => "user",
                            neurust_store::Role::Assistant => "assistant",
                            neurust_store::Role::System => "system",
                        };
                        println!("{role}: {}", text.trim());
                    }
                }
                neurust_store::PartKind::Reasoning => {}
                neurust_store::PartKind::Tool => {
                    let name = part.tool_name.as_deref().unwrap_or("tool");
                    let status = format!(
                        "{:?}",
                        part.tool_status.as_ref().unwrap_or(&neurust_store::ToolStatus::Pending)
                    );
                    if let Some(error) = part.tool_error.as_deref() {
                        println!("  [{name}] {status}: {}", error.trim());
                    } else if let Some(output) = part.tool_output.as_deref() {
                        let first = output.lines().next().unwrap_or("").trim();
                        println!("  [{name}] {status}: {first}");
                    }
                }
            }
        }
    }
    Ok(())
}
