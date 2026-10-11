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
        cli::Commands::Agent { id, list } => {
            println!("Agent command not fully wired (id={:?} list={})", id, list);
        }
        cli::Commands::Config { .. } => {
            commands::run(args.clone()).await.unwrap_or_else(|err| {
                eprintln!("picogent error: {err}");
                std::process::exit(1);
            });
        }
    }
}
