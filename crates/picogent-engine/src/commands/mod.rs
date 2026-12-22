//! The headless commands.
//!
//! `main` dispatches here and only here. Every subcommand is reachable; nothing
//! is intercepted before its handler runs.

pub mod ops;
pub mod run;
pub mod sessions;

use crate::cli::{AgentFormat, Cli, Commands};
use crate::runtime::Runtime;
use serde_json::json;

/// Runs the command the arguments selected.
pub async fn run(runtime: &Runtime, args: Cli) -> Result<(), String> {
    // A server that could not be reached is reported before any turn starts.
    // Silently continuing would leave the model advertising a capability that
    // does nothing — the exact failure Phase 5 was opened to undo.
    for failure in runtime.mcp_failures().await {
        eprintln!("warning: MCP server unavailable — {failure}");
    }

    let Some(command) = args.command else {
        return Err("no command given".to_string());
    };

    match command {
        Commands::Run { message, session, r#continue, model, agent, format, .. } => {
            // `auto` and `yolo` were read when the front end was chosen: they
            // decide the permission mode the runtime was built with.
            run::execute(
                runtime,
                run::RunOptions {
                    text: message.join(" "),
                    session,
                    continue_last: r#continue,
                    model,
                    agent,
                    format,
                    permission_mode: runtime.permissions.mode(),
                    session_id: None,
                    submission_id: None,
                },
            )
            .await
        }
        Commands::Review { .. } => Err("review requires the Picogent client daemon service".into()),
        Commands::Worktree { .. } => {
            Err("worktree creation requires the Picogent client process".into())
        }
        Commands::Sessions { limit, pinned, format } => {
            sessions::list(runtime, limit, pinned, format)
        }
        Commands::Search { query, limit, format } => {
            sessions::search(runtime, &query, limit, format)
        }
        Commands::Session { id, format } => sessions::show(runtime, &id, format),
        Commands::Export { id, format, output } => {
            sessions::export(runtime, &id, format, output.as_deref())
        }
        Commands::Share { id, format, output, no_redact } => {
            sessions::share(runtime, &id, format, output.as_deref(), !no_redact)
        }
        Commands::Replay { id, after, format } => sessions::replay(runtime, &id, after, format),
        Commands::Fork { id, at } => ops::fork(runtime, &id, at.as_deref()).await,
        Commands::Revert { id, from } => ops::revert(runtime, &id, from.as_deref()).await,
        Commands::Undo { id } => ops::undo(runtime, &id).await,
        Commands::Rename { id, title } => ops::rename(runtime, &id, &title).await,
        Commands::Pin { .. } => {
            Err("session pinning requires the Picogent client daemon service".into())
        }
        Commands::Stats { days, all, format } => ops::stats(runtime, days, all, format),
        Commands::Tasks { id } => ops::tasks(runtime, &id),
        Commands::Agent { command: None, id, list, format } => agents(runtime, id, list, format),
        Commands::Agent { command: Some(_), .. } => {
            Err("agent profile changes require the Picogent client config service".into())
        }
        Commands::Models { .. } => {
            Err("model discovery requires the Picogent client daemon service".into())
        }
        Commands::Provider { .. } => {
            Err("provider management requires the Picogent client daemon service".into())
        }
        Commands::Config { agent, model, show, .. } => config(runtime, agent, model, show),
        Commands::Tui {} => {
            Err("the terminal interface is the default: run `picogent`".to_string())
        }
        Commands::Init { .. } | Commands::Context { .. } => {
            Err("project context commands require the Picogent client".into())
        }
        #[cfg(windows)]
        Commands::WorkerSid { .. } => {
            Err("worker SID lookup must run before workspace startup".into())
        }
        #[cfg(windows)]
        Commands::WorkerRegister {} => {
            Err("worker profile registration must run before workspace startup".into())
        }
        Commands::Serve {}
        | Commands::SystemServe {}
        | Commands::CredentialBroker {}
        | Commands::DaemonStart {}
        | Commands::DaemonStop {}
        | Commands::DaemonStatus {}
        | Commands::Doctor { .. }
        | Commands::Schedule { .. }
        | Commands::Mcp { .. }
        | Commands::Extensions { .. }
        | Commands::Voice { .. }
        | Commands::Workspace { .. }
        | Commands::Credentials { .. }
        | Commands::Completion { .. }
        | Commands::Acp {}
        | Commands::InternalDaemon { .. } => {
            Err("daemon commands must run before the workspace runtime is created".to_string())
        }
        Commands::Version {} => {
            println!("picogent {} (rust, edition 2024)", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
    }
}

fn agents(
    runtime: &Runtime,
    id: Option<String>,
    list: bool,
    format: AgentFormat,
) -> Result<(), String> {
    let agents = neurust::agent::load(&runtime.config);
    let agents = agents
        .iter()
        .map(serde_json::to_value)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())?;
    print_agents(&agents, id, list, format)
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
            return serde_json::to_string_pretty(agent).map_err(|err| err.to_string());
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
        return serde_json::to_string_pretty(&visible).map_err(|err| err.to_string());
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
            .map(|n| n.to_string())
            .unwrap_or_else(|| "∞".to_string()),
        agent.get("model").and_then(serde_json::Value::as_str).unwrap_or("-")
    )
}

fn config(
    runtime: &Runtime,
    agent: Option<String>,
    model: Option<String>,
    show: bool,
) -> Result<(), String> {
    let mut walk =
        runtime.config_walk.lock().map_err(|_| "config lock is unavailable".to_string())?;
    if let Some(agent) = agent {
        walk.set(crate::config_model::ConfigArea::Global, "default_agent", json!(agent))
            .map_err(|error| error.to_string())?;
    }
    if let Some(model) = model {
        walk.set(crate::config_model::ConfigArea::Global, "model", json!(model))
            .map_err(|error| error.to_string())?;
    }
    if show {
        let document = walk.redacted_document()?;
        println!("{}", toml::to_string_pretty(&document).map_err(|error| error.to_string())?);
    }
    Ok(())
}

/// Formats a session for machine consumption.
#[must_use]
pub fn session_json(session: &neurust_store::Session) -> serde_json::Value {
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
}

/// Formats a duration in a compact, human-readable form.
pub fn age(created: i64, updated: i64) -> String {
    let seconds = ((updated - created) / 1000).max(0);
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3600 {
        format!("{}m", seconds / 60)
    } else if seconds < 86_400 {
        format!("{}h", seconds / 3600)
    } else {
        format!("{}d", seconds / 86_400)
    }
}

#[cfg(test)]
mod rendering_tests {
    use super::{render_agents, session_json};
    use crate::cli::AgentFormat;
    use serde_json::json;

    fn agents() -> Vec<serde_json::Value> {
        vec![
            json!({"id": "build", "mode": "primary", "steps": 4, "model": "m"}),
            json!({"id": "hidden", "mode": "subagent", "hidden": true}),
        ]
    }

    #[test]
    fn auto_preserves_json_for_single_agent_inspection() {
        let output =
            render_agents(&agents(), Some("build".to_string()), false, AgentFormat::Auto).unwrap();
        assert!(output.contains("\"id\": \"build\""));
        assert!(output.starts_with('{'));
    }

    #[test]
    fn json_list_hides_hidden_agents_unless_list_is_requested() {
        let output = render_agents(&agents(), None, false, AgentFormat::Json).unwrap();
        assert!(output.contains("build"));
        assert!(!output.contains("hidden"));

        let output = render_agents(&agents(), None, true, AgentFormat::Json).unwrap();
        assert!(output.contains("hidden"));
    }

    #[test]
    fn session_json_includes_pinned_state() {
        let session = neurust_store::Session {
            id: "ses_1".into(),
            parent_id: None,
            forked_from: None,
            project_id: "prj_1".into(),
            title: Some("Pinned work".into()),
            agent_id: Some("build".into()),
            model_ref: None,
            permission_mode: Default::default(),
            policy_generation: 0,
            pinned: true,
            created_at: 1,
            updated_at: 2,
            archived_at: None,
            tokens: Default::default(),
            cost: 0.0,
        };

        assert!(session_json(&session)["pinned"].as_bool().unwrap_or(false));
    }
}
