//! CLI `run` subcommand: creates a session and streams events.

use crate::cli::{Cli, Commands, Format};
use picogent_core::config::Config;
use picogent_core::session::{CreateOptions, PromptInput, SessionManager};
use std::path::PathBuf;
use std::sync::Arc;

pub async fn run(args: Cli) -> Result<(), String> {
    let commands = args.command.clone();
    match commands {
        Commands::Run { message, session, continue: resume, model, agent, format, auto, yolo } => {
            let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
            let config = Config::load(&cwd).unwrap_or_default();
            let store = Arc::new(picogent_store::Store::memory().map_err(|e| e.to_string())?);
            let bus = picogent_core::bus::Bus::new(256);

            if resume || session.is_some() {
                // In a real build, load an existing session from the store.
            }

            let manager = SessionManager::new(
                Arc::new(config.clone()),
                store,
                bus.clone(),
                Arc::new(picogent_core::provider::registry::Registry::build(&config, picogent_core::catalog::Catalog::bundled())),
                Arc::new(picogent_core::tool::ToolRegistry::builtin()),
                Arc::new(picogent_core::permission::Permissions::new(
                    &config,
                    "prj_cli",
                    &cwd.to_string_lossy(),
                    if yolo {
                        picogent_core::permission::Mode::DenyAll
                    } else if auto {
                        picogent_core::permission::Mode::AutoAccept
                    } else {
                        picogent_core::permission::Mode::Prompt
                    },
                    bus.clone(),
                    Arc::new(picogent_store::Store::memory().map_err(|e| e.to_string())?),
                )),
                cwd.clone(),
                cwd.clone(),
            );

            let session_id = session.unwrap_or_else(|| "ses_new".to_string());
            if !session_id.starts_with("ses_") {
                return Err("invalid session id".to_string());
            }

            let prompt_text = message.join(" ");
            if prompt_text.trim().is_empty() && session.is_none() {
                println!("Usage: picogent run \"your request\"");
                println!("Or set ANTHROPIC_API_KEY and run with a prompt.");
                return Ok(());
            }

            // For now, print instructions for interactive mode and exit.
            println!("Picogent CLI `run` mode");
            println!("Session: {session_id}");
            println!("Model: {}", model.as_deref().unwrap_or(config.model.as_deref().unwrap_or("default")));
            println!("Agent: {}", agent.as_deref().unwrap_or(&config.default_agent.as_deref().unwrap_or("build").to_string()));
            if auto || yolo {
                println!("Auto-approve mode enabled (permissions bypassed or auto-approved)");
            }
            println!("This is a headless agent harness. To use interactively, run `picogent tui`.");
            println!("To stream in JSON, use --format json (not yet fully wired in this build).");

            Ok(())
        }
        Commands::Tui {} => {
            println!("Opening TUI... (not fully implemented in this build; use the TUI crate directly)");
            Ok(())
        }
        Commands::Version {} => {
            println!("picogent {} (rust, edition 2024)", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        _ => {
            println!("Not implemented: {:?}", commands);
            Ok(())
        }
    }
}
