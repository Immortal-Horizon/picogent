//! `picogent sessions` and `picogent session <id>`.

use crate::cli::{ExportFormat, Format, ShareFormat};
use crate::commands::{age, session_json};
use crate::runtime::Runtime;
use regex::Regex;
use serde_json::json;
use std::path::Path;
use std::sync::LazyLock;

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
    let summaries = sessions.iter().map(session_summary).collect::<Vec<_>>();
    list_rows(&summaries, format)
}

pub fn list_rows(
    sessions: &[picogent_protocol::SessionSummary],
    format: Format,
) -> Result<(), String> {
    if format == Format::Json {
        let rows = sessions
            .iter()
            .map(|session| {
                json!({
                    "id": session.id,
                    "title": session.title,
                    "agent": session.agent_id,
                    "model": session.model_ref,
                    "pinned": session.pinned,
                    "created": session.created_at,
                    "updated": session.updated_at,
                    "tokens": session.tokens,
                    "cost": session.cost,
                })
            })
            .collect::<Vec<_>>();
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

fn session_summary(session: &neurust_store::Session) -> picogent_protocol::SessionSummary {
    picogent_protocol::SessionSummary {
        id: session.id.clone(),
        parent_id: session.parent_id.clone(),
        forked_from: session.forked_from.clone(),
        project_id: session.project_id.clone(),
        title: session.title.clone(),
        agent_id: session.agent_id.clone(),
        model_ref: session.model_ref.clone(),
        permission_mode: session.permission_mode.as_str().to_owned(),
        policy_generation: session.policy_generation,
        pinned: session.pinned,
        created_at: session.created_at,
        updated_at: session.updated_at,
        archived_at: session.archived_at,
        tokens: picogent_protocol::SessionTokenUsage {
            input: session.tokens.input,
            output: session.tokens.output,
            reasoning: session.tokens.reasoning,
            cache_read: session.tokens.cache_read,
            cache_write: session.tokens.cache_write,
        },
        cost: session.cost,
    }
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

pub fn share(
    runtime: &Runtime,
    id: &str,
    format: ShareFormat,
    output: Option<&Path>,
    redact: bool,
) -> Result<(), String> {
    let content = render_share(&session_data(runtime, id)?, format, redact)?;
    if let Some(path) = output {
        std::fs::write(path, content).map_err(|error| {
            format!("could not write session share to {}: {error}", path.display())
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

/// Renders a local sharing artifact with a deliberately small public payload.
/// System instructions, reasoning, session IDs, timestamps, and usage metadata
/// are omitted. Secret detection is best effort and cannot guarantee that all
/// sensitive content is removed.
pub fn render_share(
    data: &serde_json::Value,
    format: ShareFormat,
    redact: bool,
) -> Result<String, String> {
    let session = data.get("session").ok_or("session share has no session")?;
    let title = session
        .get("title")
        .and_then(serde_json::Value::as_str)
        .filter(|title| !title.trim().is_empty())
        .unwrap_or("Shared session");
    let messages = data
        .get("messages")
        .and_then(serde_json::Value::as_array)
        .ok_or("session share has no messages")?;

    let mut redacted_values = 0usize;
    let title = if redact {
        let (title, count) = redact_share_text(title);
        redacted_values += count;
        title
    } else {
        title.to_owned()
    };
    let mut shared_messages = Vec::new();
    for entry in messages {
        let role = entry.get("role").and_then(serde_json::Value::as_str).unwrap_or("");
        if role != "user" && role != "assistant" {
            continue;
        }
        let Some(parts) = entry.get("parts").and_then(serde_json::Value::as_array) else {
            continue;
        };
        let mut content = String::new();
        for part in parts {
            match part.get("kind").and_then(serde_json::Value::as_str).unwrap_or("") {
                "text" => {
                    if let Some(text) = part.get("text").and_then(serde_json::Value::as_str)
                        && !text.trim().is_empty()
                    {
                        content.push_str(text);
                        content.push_str("\n\n");
                    }
                }
                "tool" => {
                    let name =
                        part.get("tool_name").and_then(serde_json::Value::as_str).unwrap_or("tool");
                    content.push_str(&format!("Tool: {name}\n"));
                    for (label, field) in [
                        ("Input", "tool_input"),
                        ("Output", "tool_output"),
                        ("Error", "tool_error"),
                    ] {
                        if let Some(value) = part.get(field).and_then(serde_json::Value::as_str)
                            && !value.trim().is_empty()
                        {
                            content.push_str(&format!("{label}:\n{value}\n"));
                        }
                    }
                    content.push('\n');
                }
                _ => {}
            }
        }
        let content = content.trim().to_owned();
        if content.is_empty() {
            continue;
        }
        let content = if redact {
            let (value, count) = redact_share_text(&content);
            redacted_values += count;
            value
        } else {
            content
        };
        shared_messages.push(json!({"role": role, "content": content}));
    }

    let warning = if redact {
        format!(
            "Best-effort redaction masked {redacted_values} recognized secret pattern(s). Inspect this file before sharing; detection is not exhaustive."
        )
    } else {
        "Secret redaction was disabled. Inspect this file carefully before sharing.".to_owned()
    };
    let payload = json!({
        "title": title,
        "warning": warning,
        "messages": shared_messages,
    });
    match format {
        ShareFormat::Json => {
            serde_json::to_string_pretty(&payload).map_err(|error| error.to_string())
        }
        ShareFormat::Html => render_share_html(&payload),
    }
}

static SHARE_SECRET_PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----[\s\S]*?-----END [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----",
        r"\bgh[pousr]_[A-Za-z0-9]{20,}\b",
        r"\bgithub_pat_[A-Za-z0-9_]{20,}\b",
        r"\bsk-[A-Za-z0-9_-]{16,}\b",
        r"\b(?:AKIA|ASIA)[A-Z0-9]{16}\b",
        r"\bxox[abposr]-[A-Za-z0-9-]{10,}\b",
        r"\bAIza[0-9A-Za-z_-]{35}\b",
        r"\bgl(?:pat|dt|rt|ptt|soat)-[0-9A-Za-z_-]{20,}\b",
        r"\b(?:sk|rk)_(?:live|test)_[0-9A-Za-z]{16,}\b",
        r"\beyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\b",
        r"\bnpm_[A-Za-z0-9]{36}\b",
        r"\bhf_[A-Za-z0-9]{30,}\b",
        r"\bSK[0-9a-fA-F]{32}\b",
        r"\bSG\.[A-Za-z0-9_-]{22}\.[A-Za-z0-9_-]{43}\b",
        r"\bBearer\s+[A-Za-z0-9._~+/=-]{16,}",
        r#"(?i)\b(?:[A-Z0-9_.-]*(?:TOKEN|API_KEY|SECRET|PASSWORD|PASSWD|CREDENTIALS?)[A-Z0-9_.-]*\s*[:=]\s*["']?)[^\s,"'}\]]+"#,
        r"(?i)\b(AccountKey\s*=\s*)[A-Za-z0-9+/]{40,}={0,2}",
        r"(?i)://[^\s/:@]*:[^\s/@]+@",
    ]
    .into_iter()
    .map(|pattern| Regex::new(pattern).expect("static secret redaction regex is valid"))
    .collect()
});

fn redact_share_text(text: &str) -> (String, usize) {
    let mut result = text.to_owned();
    let mut count = 0usize;
    for pattern in SHARE_SECRET_PATTERNS.iter() {
        count += pattern.find_iter(&result).count();
        result = pattern.replace_all(&result, "[REDACTED]").into_owned();
    }
    (result, count)
}

fn render_share_html(payload: &serde_json::Value) -> Result<String, String> {
    let title = payload
        .get("title")
        .and_then(serde_json::Value::as_str)
        .ok_or("session share has no title")?;
    let warning = payload
        .get("warning")
        .and_then(serde_json::Value::as_str)
        .ok_or("session share has no warning")?;
    let messages = payload
        .get("messages")
        .and_then(serde_json::Value::as_array)
        .ok_or("session share has no messages")?;
    let mut html = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\"><meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'\"><title>{}</title><style>body{{margin:0;background:#f4f3ef;color:#242321;font:16px/1.55 system-ui,sans-serif}}main{{max-width:52rem;margin:3rem auto;padding:0 1.25rem}}h1{{font-size:1.8rem;line-height:1.2}}.warning{{border-left:3px solid #a45d12;background:#fff8ed;padding:.8rem 1rem}}article{{margin:1.2rem 0;padding:1rem 1.2rem;background:#fff;border:1px solid #dedbd5;border-radius:5px}}h2{{font-size:.9rem;text-transform:capitalize;color:#57534e}}pre{{white-space:pre-wrap;overflow-wrap:anywhere;font:inherit;margin:0}}</style></head><body><main><h1>{}</h1><p class=\"warning\">{}</p>",
        escape_html(title),
        escape_html(title),
        escape_html(warning)
    );
    for message in messages {
        let role = message.get("role").and_then(serde_json::Value::as_str).unwrap_or("message");
        let content = message.get("content").and_then(serde_json::Value::as_str).unwrap_or("");
        html.push_str(&format!(
            "<article><h2>{}</h2><pre>{}</pre></article>",
            escape_html(role),
            escape_html(content)
        ));
    }
    html.push_str("</main></body></html>");
    Ok(html)
}

fn escape_html(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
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

    #[test]
    fn share_redacts_common_credentials_and_excludes_private_harness_data() {
        let data = json!({
            "session": {"id": "secret-session-id", "title": "Build sk-abcdefghijklmnopqrstuvwxyz123456", "created": 123},
            "messages": [
                {"role": "system", "parts": [{"kind": "text", "text": "private instructions"}]},
                {"role": "assistant", "parts": [{"kind": "reasoning", "text": "private reasoning"}]},
                {"role": "user", "parts": [{"kind": "text", "text": "Use sk-abcdefghijklmnopqrstuvwxyz123456"}]},
                {"role": "assistant", "parts": [{"kind": "tool", "tool_name": "shell", "tool_output": "TOKEN=super-secret-value"}]}
            ]
        });

        let share = render_share(&data, ShareFormat::Json, true).expect("render share JSON");
        let payload: serde_json::Value = serde_json::from_str(&share).expect("valid JSON");
        let serialized = payload.to_string();
        assert!(!serialized.contains("secret-session-id"));
        assert!(!serialized.contains("private instructions"));
        assert!(!serialized.contains("private reasoning"));
        assert!(!serialized.contains("sk-abcdefghijklmnopqrstuvwxyz123456"));
        assert!(!serialized.contains("super-secret-value"));
        assert!(serialized.contains("[REDACTED]"));
        assert!(payload["warning"].as_str().unwrap().contains("Best-effort"));
    }

    #[test]
    fn share_html_escapes_content_and_has_no_active_or_remote_resources() {
        let data = json!({
            "session": {"title": "<script>alert(1)</script>"},
            "messages": [{"role": "assistant", "parts": [{"kind": "text", "text": "<img src=x onerror=alert(1)>"}]}]
        });
        let html = render_share(&data, ShareFormat::Html, true).expect("render share HTML");
        assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(html.contains("&lt;img src=x onerror=alert(1)&gt;"));
        assert!(html.contains("default-src 'none'"));
        assert!(!html.contains("<script>"));
        assert!(!html.contains("<img"));
        assert!(!html.contains("https://"));
    }

    #[test]
    fn share_can_disable_redaction_but_discloses_that_choice() {
        let data = json!({
            "session": {"title": "Example"},
            "messages": [{"role": "user", "parts": [{"kind": "text", "text": "token sk-abcdefghijklmnopqrstuvwxyz123456"}]}]
        });
        let share = render_share(&data, ShareFormat::Json, false).expect("render unredacted share");
        assert!(share.contains("sk-abcdefghijklmnopqrstuvwxyz123456"));
        assert!(share.contains("redaction was disabled"));
    }
}
