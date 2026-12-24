//! Client-side Markdown, JSON, and HTML presentation of daemon transcripts.

use regex::Regex;
use serde_json::{Value, json};
use std::sync::LazyLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExportFormat {
    Json,
    Markdown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShareFormat {
    Html,
    Json,
}

pub fn render_export(data: &Value, format: ExportFormat) -> Result<String, String> {
    match format {
        ExportFormat::Json => serde_json::to_string_pretty(data).map_err(|error| error.to_string()),
        ExportFormat::Markdown => render_markdown(data),
    }
}

pub fn render_share(data: &Value, format: ShareFormat, redact: bool) -> Result<String, String> {
    let session = data.get("session").ok_or("session share has no session")?;
    let title = session
        .get("title")
        .and_then(Value::as_str)
        .filter(|title| !title.trim().is_empty())
        .unwrap_or("Shared session");
    let messages =
        data.get("messages").and_then(Value::as_array).ok_or("session share has no messages")?;
    let mut redacted_values = 0;
    let title = if redact {
        let (title, count) = redact_share_text(title);
        redacted_values += count;
        title
    } else {
        title.to_owned()
    };
    let mut shared_messages = Vec::new();
    for entry in messages {
        let role = entry.get("role").and_then(Value::as_str).unwrap_or("");
        if role != "user" && role != "assistant" {
            continue;
        }
        let Some(parts) = entry.get("parts").and_then(Value::as_array) else { continue };
        let mut content = String::new();
        for part in parts {
            match part.get("kind").and_then(Value::as_str).unwrap_or("") {
                "text" => {
                    if let Some(text) = part.get("text").and_then(Value::as_str)
                        && !text.trim().is_empty()
                    {
                        content.push_str(text);
                        content.push_str("\n\n");
                    }
                }
                "tool" => {
                    let name = part.get("tool_name").and_then(Value::as_str).unwrap_or("tool");
                    content.push_str(&format!("Tool: {name}\n"));
                    for (label, field) in [
                        ("Input", "tool_input"),
                        ("Output", "tool_output"),
                        ("Error", "tool_error"),
                    ] {
                        if let Some(value) = part.get(field).and_then(Value::as_str)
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
            let (content, count) = redact_share_text(&content);
            redacted_values += count;
            content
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
    let payload = json!({"title": title, "warning": warning, "messages": shared_messages});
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
        r"\bgh[pousr]_[A-Za-z0-9]{20,}\b", r"\bgithub_pat_[A-Za-z0-9_]{20,}\b",
        r"\bsk-[A-Za-z0-9_-]{16,}\b", r"\b(?:AKIA|ASIA)[A-Z0-9]{16}\b",
        r"\bxox[abposr]-[A-Za-z0-9-]{10,}\b", r"\bAIza[0-9A-Za-z_-]{35}\b",
        r"\bgl(?:pat|dt|rt|ptt|soat)-[0-9A-Za-z_-]{20,}\b", r"\b(?:sk|rk)_(?:live|test)_[0-9A-Za-z]{16,}\b",
        r"\beyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\b", r"\bnpm_[A-Za-z0-9]{36}\b",
        r"\bhf_[A-Za-z0-9]{30,}\b", r"\bSK[0-9a-fA-F]{32}\b", r"\bSG\.[A-Za-z0-9_-]{22}\.[A-Za-z0-9_-]{43}\b",
        r"\bBearer\s+[A-Za-z0-9._~+/=-]{16,}", r#"(?i)\b(?:[A-Z0-9_.-]*(?:TOKEN|API_KEY|SECRET|PASSWORD|PASSWD|CREDENTIALS?)[A-Z0-9_.-]*\s*[:=]\s*["']?)[^\s,"'}\]]+"#,
        r"(?i)\b(AccountKey\s*=\s*)[A-Za-z0-9+/]{40,}={0,2}", r"(?i)://[^\s/:@]*:[^\s/@]+@",
    ].into_iter().map(|pattern| Regex::new(pattern).expect("static secret redaction regex is valid")).collect()
});

fn redact_share_text(text: &str) -> (String, usize) {
    let mut result = text.to_owned();
    let mut count = 0;
    for pattern in SHARE_SECRET_PATTERNS.iter() {
        count += pattern.find_iter(&result).count();
        result = pattern.replace_all(&result, "[REDACTED]").into_owned();
    }
    (result, count)
}

fn render_share_html(payload: &Value) -> Result<String, String> {
    let title = payload.get("title").and_then(Value::as_str).ok_or("session share has no title")?;
    let warning =
        payload.get("warning").and_then(Value::as_str).ok_or("session share has no warning")?;
    let messages =
        payload.get("messages").and_then(Value::as_array).ok_or("session share has no messages")?;
    let mut html = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\"><meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'\"><title>{}</title><style>body{{margin:0;background:#f4f3ef;color:#242321;font:16px/1.55 system-ui,sans-serif}}main{{max-width:52rem;margin:3rem auto;padding:0 1.25rem}}h1{{font-size:1.8rem;line-height:1.2}}.warning{{border-left:3px solid #a45d12;background:#fff8ed;padding:.8rem 1rem}}article{{margin:1.2rem 0;padding:1rem 1.2rem;background:#fff;border:1px solid #dedbd5;border-radius:5px}}h2{{font-size:.9rem;text-transform:capitalize;color:#57534e}}pre{{white-space:pre-wrap;overflow-wrap:anywhere;font:inherit;margin:0}}</style></head><body><main><h1>{}</h1><p class=\"warning\">{}</p>",
        escape_html(title),
        escape_html(title),
        escape_html(warning)
    );
    for message in messages {
        let role = message.get("role").and_then(Value::as_str).unwrap_or("message");
        let content = message.get("content").and_then(Value::as_str).unwrap_or("");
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

fn render_markdown(data: &Value) -> Result<String, String> {
    let session = data.get("session").ok_or("session export has no session")?;
    let messages =
        data.get("messages").and_then(Value::as_array).ok_or("session export has no messages")?;
    let id = session.get("id").and_then(Value::as_str).unwrap_or("unknown");
    let title = session.get("title").and_then(Value::as_str).unwrap_or(id);
    let mut output = format!("# {title}\n\nSession: `{id}`\n");
    if let Some(agent) = session.get("agent").and_then(Value::as_str) {
        output.push_str(&format!("\nAgent: `{agent}`\n"));
    }
    if let Some(model) = session.get("model").and_then(Value::as_str) {
        output.push_str(&format!("\nModel: `{model}`\n"));
    }
    output.push('\n');
    for entry in messages {
        let role = entry.get("role").and_then(Value::as_str).unwrap_or("assistant");
        let parts = entry
            .get("parts")
            .and_then(Value::as_array)
            .ok_or("session export message has no parts")?;
        for part in parts {
            match part.get("kind").and_then(Value::as_str).unwrap_or("") {
                "text" => {
                    if let Some(text) = part.get("text").and_then(Value::as_str)
                        && !text.trim().is_empty()
                    {
                        output.push_str(&format!("## {}\n\n{}\n\n", title_case(role), text));
                    }
                }
                "tool" => {
                    let name = part.get("tool_name").and_then(Value::as_str).unwrap_or("tool");
                    let status =
                        part.get("tool_status").and_then(Value::as_str).unwrap_or("unknown");
                    output.push_str(&format!("### Tool: {name} ({status})\n\n"));
                    for field in ["tool_input", "tool_output", "tool_error"] {
                        if let Some(value) = part.get(field).and_then(Value::as_str)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markdown_export_uses_a_safe_fence_for_tool_output() {
        let data = json!({"session":{"id":"ses_1","title":"A session"},"messages":[{"role":"assistant","parts":[{"kind":"tool","tool_output":"result\n````\nend"}]}]});
        let markdown = render_export(&data, ExportFormat::Markdown).unwrap();
        assert!(markdown.contains("`````text\nresult\n````\nend\n`````"));
    }

    #[test]
    fn share_redacts_credentials_and_omits_private_roles() {
        let data = json!({"session":{"id":"private-id","title":"Example"},"messages":[{"role":"system","parts":[{"kind":"text","text":"secret instructions"}]},{"role":"user","parts":[{"kind":"text","text":"sk-abcdefghijklmnopqrstuvwxyz123456"}]}]});
        let share = render_share(&data, ShareFormat::Json, true).unwrap();
        assert!(!share.contains("private-id"));
        assert!(!share.contains("secret instructions"));
        assert!(!share.contains("sk-abcdefghijklmnopqrstuvwxyz123456"));
        assert!(share.contains("[REDACTED]"));
    }

    #[test]
    fn html_share_escapes_transcript_text_and_has_no_active_resources() {
        let data = json!({
            "session": {"title": "<script>alert(1)</script>"},
            "messages": [{"role": "assistant", "parts": [{"kind": "text", "text": "<img src=x onerror=alert(1)>"}]}]
        });
        let html = render_share(&data, ShareFormat::Html, true).unwrap();
        assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(html.contains("&lt;img src=x onerror=alert(1)&gt;"));
        assert!(html.contains("default-src 'none'"));
        assert!(!html.contains("<script>"));
        assert!(!html.contains("<img"));
        assert!(!html.contains("https://"));
    }

    #[test]
    fn unredacted_share_says_that_redaction_was_disabled() {
        let data = json!({
            "session": {"title": "Example"},
            "messages": [{"role": "user", "parts": [{"kind": "text", "text": "sk-abcdefghijklmnopqrstuvwxyz123456"}]}]
        });
        let share = render_share(&data, ShareFormat::Json, false).unwrap();
        assert!(share.contains("sk-abcdefghijklmnopqrstuvwxyz123456"));
        assert!(share.contains("redaction was disabled"));
    }
}
