//! CLI command handlers.

use crate::cli::{Cli, Commands};

pub async fn run(args: Cli) -> Result<(), String> {
    match args.command {
        Commands::Run { message, session, r#continue, model, agent, format, auto, yolo } => {
            println!("Run session: message={:?} session={:?} continue={} model={:?} agent={:?} format={:?} auto={} yolo={}", message, session, r#continue, model, agent, format, auto, yolo);
            // Actual session execution uses session module (not fully wired in minimal CLI)
            Ok(())
        }
        Commands::Sessions { limit, format } => {
            println!("Sessions: limit={} format={:?}", limit, format);
            Ok(())
        }
        Commands::Session { id } => {
            println!("Session {id}");
            Ok(())
        }
        Commands::Agent { id, list } => {
            if list {
                println!("Agents: build (default), plan (read-only), general (subagent)");
            } else if let Some(a) = id {
                println!("Agent: {} (use --list to see all)", a);
            } else {
                println!("Agent commands: --list / --id <name>");
            }
            Ok(())
        }
        Commands::Config { agent, model, show } => {
            use std::path::PathBuf;
            use std::fs;
            let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            // Try project config first, then global
            let config_paths = [
                cwd.join(".picogent.json"),
                cwd.join("picogent.json"),
                picogent_core::paths::global_config_root().join("picogent.json"),
                picogent_core::paths::global_config_root().join("picogent.jsonc"),
            ];
            let mut path = None;
            for p in &config_paths {
                if p.exists() {
                    path = Some(p.clone());
                    break;
                }
            }
            let path = path.unwrap_or_else(|| picogent_core::paths::global_config_root().join("picogent.json"));
            let mut value: serde_json::Value = if path.exists() {
                fs::read_to_string(&path).unwrap_or_default().parse().unwrap_or(serde_json::Value::Object(serde_json::Map::new()))
            } else {
                serde_json::Value::Object(serde_json::Map::new())
            };
            if let Some(ref a) = agent {
                if let serde_json::Value::Object(map) = &mut value {
                    map.insert("agent".to_string(), serde_json::Value::String(a.clone()));
                }
            }
            if let Some(ref m) = model {
                if let serde_json::Value::Object(map) = &mut value {
                    map.insert("model".to_string(), serde_json::Value::String(m.clone()));
                }
            }
            if agent.is_some() || model.is_some() {
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent).ok();
                }
                if let Ok(text) = serde_json::to_string_pretty(&value) {
                    fs::write(&path, text).ok();
                    println!("Updated config at {}", path.display());
                }
            }
            if show {
                println!("{}", serde_json::to_string_pretty(&value).unwrap_or_default());
            }
            Ok(())
        }
        Commands::Tui {} => {
            println!("TUI launched (see picogent-tui binary)");
            Ok(())
        }
        Commands::Version {} => {
            println!("picogent v{}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
    }
}
