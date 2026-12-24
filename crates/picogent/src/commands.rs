//! Terminal formatting for data returned by the daemon.

use crate::cli::{AgentFormat, Format};
use serde::Serialize;
use serde_json::json;

pub mod sessions {
    use super::{Format, json};
    use serde_json::Value;

    pub fn list_rows(
        sessions: &[picogent_protocol::SessionSummary],
        format: Format,
    ) -> Result<(), String> {
        if format == Format::Json {
            let rows = sessions
                .iter()
                .map(|session| {
                    json!({
                        "id": session.id, "title": session.title, "agent": session.agent_id,
                        "model": session.model_ref, "pinned": session.pinned,
                        "created": session.created_at, "updated": session.updated_at,
                        "tokens": session.tokens, "cost": session.cost,
                    })
                })
                .collect::<Vec<_>>();
            println!("{}", serde_json::to_string_pretty(&rows).map_err(|error| error.to_string())?);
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

    pub fn show_data(data: &Value, format: Format) -> Result<(), String> {
        if format == Format::Json {
            println!("{}", serde_json::to_string_pretty(data).map_err(|error| error.to_string())?);
            return Ok(());
        }
        let session = data.get("session").ok_or("daemon session response has no session")?;
        let messages = data
            .get("messages")
            .and_then(Value::as_array)
            .ok_or("daemon session response has no messages")?;
        println!(
            "session {} · agent {} · model {} · {} · ${:.4}",
            session.get("id").and_then(Value::as_str).unwrap_or("-"),
            session.get("agent").and_then(Value::as_str).unwrap_or("-"),
            session.get("model").and_then(Value::as_str).unwrap_or("-"),
            data.get("duration").and_then(Value::as_str).unwrap_or("-"),
            session.get("cost").and_then(Value::as_f64).unwrap_or_default()
        );
        println!();
        for entry in messages {
            let role = entry.get("role").and_then(Value::as_str).unwrap_or("assistant");
            let parts = entry
                .get("parts")
                .and_then(Value::as_array)
                .ok_or("daemon session message has no parts")?;
            for part in parts {
                match part.get("kind").and_then(Value::as_str).unwrap_or("") {
                    "text" => {
                        if let Some(text) = part.get("text").and_then(Value::as_str) {
                            println!("{role}:\n{text}\n");
                        }
                    }
                    "tool" => {
                        let name = part.get("tool_name").and_then(Value::as_str).unwrap_or("tool");
                        let status =
                            part.get("tool_status").and_then(Value::as_str).unwrap_or("unknown");
                        if let Some(error) = part.get("tool_error").and_then(Value::as_str) {
                            println!("  [{name}] {status}: {}", error.trim());
                        } else if let Some(output) = part.get("tool_output").and_then(Value::as_str)
                        {
                            println!(
                                "  [{name}] {status}: {}",
                                output.lines().next().unwrap_or("").trim()
                            );
                        }
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    pub fn replay_data(id: &str, after: i64, page: &Value, format: Format) -> Result<(), String> {
        let cursor = page.get("cursor").and_then(Value::as_i64).unwrap_or_default();
        let events = page
            .get("events")
            .and_then(Value::as_array)
            .ok_or("daemon replay response has no events")?;
        if format == Format::Json {
            println!(
                "{}",
                serde_json::to_string_pretty(
                    &json!({"session": id, "after": after, "cursor": cursor, "events": events})
                )
                .map_err(|error| error.to_string())?
            );
            return Ok(());
        }
        if events.is_empty() {
            println!("no events after seq {after} (cursor {cursor})");
            return Ok(());
        }
        println!("{:<5} {:<34} PAYLOAD", "SEQ", "EVENT");
        for event in events {
            let seq = event.get("seq").and_then(Value::as_i64).unwrap_or_default();
            let kind = event.get("type").and_then(Value::as_str).unwrap_or("unknown");
            let payload = event.get("payload").and_then(Value::as_str).unwrap_or("");
            println!("{seq:<5} {kind:<34} {}", summarise(payload));
        }
        println!("\ncursor {cursor}");
        Ok(())
    }

    fn summarise(payload: &str) -> String {
        let Ok(value) = serde_json::from_str::<Value>(payload) else {
            return payload.chars().take(60).collect();
        };
        match value.as_object() {
            Some(map) if !map.is_empty() => {
                map.keys().take(3).cloned().collect::<Vec<_>>().join(", ")
            }
            _ => payload.chars().take(60).collect(),
        }
    }
}

pub mod ops {
    use super::{Format, Serialize};
    use serde::Deserialize;

    #[derive(Deserialize, Serialize)]
    pub struct UsageReport {
        pub scope: String,
        pub from: i64,
        pub to: i64,
        pub sessions: u64,
        pub input: u64,
        pub output: u64,
        pub reasoning: u64,
        pub cache_read: u64,
        pub cost: f64,
        pub by_model: Vec<UsageRow>,
        pub by_day: Vec<UsageRow>,
    }
    #[derive(Deserialize, Serialize)]
    pub struct UsageRow {
        pub key: String,
        pub messages: u64,
        pub input: u64,
        pub output: u64,
        pub reasoning: u64,
        pub cache_read: u64,
        pub cost: f64,
    }
    impl UsageReport {
        fn is_empty(&self) -> bool {
            self.input == 0 && self.output == 0 && self.reasoning == 0 && self.cost == 0.0
        }
    }

    pub fn print_stats_report(
        report: &UsageReport,
        days: u32,
        format: Format,
    ) -> Result<(), String> {
        if format == Format::Json {
            println!(
                "{}",
                serde_json::to_string_pretty(report).map_err(|error| error.to_string())?
            );
            return Ok(());
        }
        let window = if days == 0 { "all time".to_string() } else { format!("last {days} day(s)") };
        println!(
            "{} · {} session(s) · {} in · {} out · {} reasoning · {} cached · ${:.4}",
            report.scope,
            report.sessions,
            report.input,
            report.output,
            report.reasoning,
            report.cache_read,
            report.cost
        );
        println!("window: {window}\n");
        if report.is_empty() {
            println!("nothing spent in this window");
            return Ok(());
        }
        if !report.by_model.is_empty() {
            println!("{:<34} {:>5} {:>9} {:>9} {:>10}", "MODEL", "MSGS", "INPUT", "OUTPUT", "COST");
            for row in &report.by_model {
                println!(
                    "{:<34} {:>5} {:>9} {:>9} {:>10.4}",
                    row.key, row.messages, row.input, row.output, row.cost
                );
            }
            println!();
        }
        if !report.by_day.is_empty() {
            println!("{:<12} {:>5} {:>9} {:>9} {:>10}", "DAY", "MSGS", "INPUT", "OUTPUT", "COST");
            for row in &report.by_day {
                println!(
                    "{:<12} {:>5} {:>9} {:>9} {:>10.4}",
                    row.key, row.messages, row.input, row.output, row.cost
                );
            }
        }
        Ok(())
    }

    pub fn print_delegations(
        id: &str,
        children: &[picogent_protocol::DelegationSummary],
    ) -> Result<(), String> {
        if children.is_empty() {
            println!("{id} has not delegated to any subagent");
            return Ok(());
        }
        println!(
            "{:<12} {:<28} {:<10} {:>7} {:>7} {:>9}  TASK",
            "STATUS", "ID", "AGENT", "IN", "OUT", "COST"
        );
        for child in children {
            let session = &child.session;
            println!(
                "{:<12} {:<28} {:<10} {:>7} {:>7} {:>9.4}  {}",
                child.status.as_str(),
                session.id,
                session.agent_id.as_deref().unwrap_or("-"),
                session.tokens.input,
                session.tokens.output,
                session.cost,
                session.title.as_deref().unwrap_or("(untitled)")
            );
        }
        let total: f64 = children.iter().map(|child| child.session.cost).sum();
        let tokens: u64 = children
            .iter()
            .map(|child| child.session.tokens.input + child.session.tokens.output)
            .sum();
        println!("\n{} subagent(s) · {tokens} tokens · ${total:.4}", children.len());
        Ok(())
    }
}

pub fn print_agents(
    agents: &[serde_json::Value],
    id: Option<String>,
    list: bool,
    format: AgentFormat,
) -> Result<(), String> {
    if agents.is_empty() {
        return Err("no agents are defined".to_string());
    }
    println!("{}", render_agents(agents, id, list, format)?);
    Ok(())
}

fn render_agents(
    agents: &[serde_json::Value],
    id: Option<String>,
    list: bool,
    format: AgentFormat,
) -> Result<String, String> {
    let inspect_json = matches!(format, AgentFormat::Json)
        || (matches!(format, AgentFormat::Auto) && id.is_some() && !list);
    if let Some(id) = id.as_deref().filter(|_| !list) {
        let agent = agents
            .iter()
            .find(|agent| agent.get("id").and_then(serde_json::Value::as_str) == Some(id))
            .ok_or_else(|| format!("agent `{id}` not found"))?;
        if inspect_json {
            return serde_json::to_string_pretty(agent).map_err(|error| error.to_string());
        }
        return Ok(agent_table_row(agent));
    }
    let visible = agents
        .iter()
        .filter(|agent| {
            list || !agent.get("hidden").and_then(serde_json::Value::as_bool).unwrap_or(false)
        })
        .collect::<Vec<_>>();
    if matches!(format, AgentFormat::Json) {
        return serde_json::to_string_pretty(&visible).map_err(|error| error.to_string());
    }
    Ok(visible.iter().map(|agent| agent_table_row(agent)).collect::<Vec<_>>().join("\n"))
}

fn agent_table_row(agent: &serde_json::Value) -> String {
    format!(
        "{:<12} {:<10} steps={:<5} model={}",
        agent.get("id").and_then(serde_json::Value::as_str).unwrap_or("?"),
        agent.get("mode").and_then(serde_json::Value::as_str).unwrap_or("unknown"),
        agent
            .get("steps")
            .and_then(serde_json::Value::as_u64)
            .map(|number| number.to_string())
            .unwrap_or_else(|| "∞".to_string()),
        agent.get("model").and_then(serde_json::Value::as_str).unwrap_or("-")
    )
}
