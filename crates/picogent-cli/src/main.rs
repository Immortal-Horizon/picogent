//! CLI binary entry.

use clap::Parser;
mod cli;
mod commands;

#[tokio::main]
async fn main() {
    let args = cli::Cli::parse();
    match args.command.clone() {
        cli::Commands::Run { .. } => commands::run(args.clone()).await.unwrap_or_else(|err| {
            eprintln!("picogent error: {err}");
            std::process::exit(1);
        }),
        cli::Commands::Tui {} => commands::run(args.clone()).await.unwrap_or_else(|err| {
            eprintln!("picogent error: {err}");
            std::process::exit(1);
        }),
        cli::Commands::Version {} => commands::run(args.clone()).await.unwrap_or_else(|err| {
            eprintln!("picogent error: {err}");
            std::process::exit(1);
        }),
        cli::Commands::Sessions { .. } => {
            println!("Sessions list (not wired in v1 build)");
        }
        cli::Commands::Session { id } => {
            println!("Session {id} (not fully implemented)");
        }
        cli::Commands::Config {} => {
            println!("Config view (not fully implemented; use `cat ~/.config/picogent/picogent.json`");
        }
        cli::Commands::Serve { hostname, port } => {
            println!("Server would start at {hostname}:{port} (not implemented in v1)");
        }
    }
}
