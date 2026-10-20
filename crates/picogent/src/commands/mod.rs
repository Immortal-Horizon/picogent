//! The headless commands.
//!
//! `main` dispatches here and only here. Every subcommand is reachable; nothing
//! is intercepted before its handler runs.

pub mod ops;
pub mod run;
pub mod sessions;

use crate::cli::{Cli, Commands};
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
                },
            )
            .await
        }
        Commands::Sessions { limit, format } => sessions::list(runtime, limit, format),
        Commands::Session { id, format } => sessions::show(runtime, &id, format),
        Commands::Replay { id, after, format } => sessions::replay(runtime, &id, after, format),
        Commands::Fork { id, at } => ops::fork(runtime, &id, at.as_deref()).await,
        Commands::Revert { id, from } => ops::revert(runtime, &id, from.as_deref()).await,
        Commands::Undo { id } => ops::undo(runtime, &id).await,
        Commands::Rename { id, title } => ops::rename(runtime, &id, &title).await,
        Commands::Stats { days, all, format } => ops::stats(runtime, days, all, format),
        Commands::Tasks { id } => ops::tasks(runtime, &id),
        Commands::Agent { id, list } => agents(runtime, id, list),
        Commands::Config { agent, model, show } => config(runtime, agent, model, show),
        Commands::Tui {} => {
            Err("the terminal interface is the default: run `picogent`".to_string())
        }
        Commands::Version {} => {
            println!("picogent {} (rust, edition 2024)", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
    }
}

fn agents(runtime: &Runtime, id: Option<String>, list: bool) -> Result<(), String> {
    let agents = picogent_engine::agent::load(&runtime.config, &runtime.identity);
    if agents.is_empty() {
        return Err("no agents are defined".to_string());
    }
    match id {
        Some(id) if !list => {
            let agent = agents
                .iter()
                .find(|agent| agent.id == id)
                .ok_or_else(|| format!("agent `{id}` not found"))?;
            println!("{}", serde_json::to_string_pretty(agent).map_err(|err| err.to_string())?);
        }
        _ => {
            for agent in &agents {
                if agent.hidden && !list {
                    continue;
                }
                println!(
                    "{:<12} {:<10} steps={:<5} model={}",
                    agent.id,
                    format!("{:?}", agent.mode).to_lowercase(),
                    agent.steps.map(|n| n.to_string()).unwrap_or_else(|| "∞".to_string()),
                    agent.model.as_deref().unwrap_or("-")
                );
            }
        }
    }
    Ok(())
}

fn config(
    _runtime: &Runtime,
    agent: Option<String>,
    model: Option<String>,
    show: bool,
) -> Result<(), String> {
    use std::fs;

    let path = crate::paths::config_dir().join("picogent.json");
    let mut value: serde_json::Value = match fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_else(|_| json!({})),
        Err(_) => json!({}),
    };

    if agent.is_some() || model.is_some() {
        let map = value
            .as_object_mut()
            .ok_or_else(|| format!("{} is not a JSON object", path.display()))?;
        if let Some(agent) = agent {
            map.insert("defaultAgent".to_string(), json!(agent));
        }
        if let Some(model) = model {
            map.insert("model".to_string(), json!(model));
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|err| format!("cannot create {}: {err}", parent.display()))?;
        }
        let text = serde_json::to_string_pretty(&value).map_err(|err| err.to_string())?;
        fs::write(&path, text).map_err(|err| format!("cannot write {}: {err}", path.display()))?;
        eprintln!("updated {}", path.display());
    }

    if show {
        println!("{}", serde_json::to_string_pretty(&value).map_err(|err| err.to_string())?);
    }
    Ok(())
}

/// Formats a session for machine consumption.
#[must_use]
pub fn session_json(session: &picogent_store::Session) -> serde_json::Value {
    json!({
        "id": session.id,
        "title": session.title,
        "agent": session.agent_id,
        "model": session.model_ref,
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
