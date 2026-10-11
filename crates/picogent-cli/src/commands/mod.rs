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
        Commands::Config {} => {
            println!("Config (use ~/.config/picogent/picogent.json)");
            Ok(())
        }
        Commands::Serve { hostname, port } => {
            println!("Serve at {hostname}:{port}");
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
