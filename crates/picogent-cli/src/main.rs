//! CLI binary entry.
//!
//! Parses arguments, dispatches once, and maps the result to an exit code.
//! Every subcommand is handled by `commands::run`.

use clap::Parser;
mod cli;
mod commands;
mod runtime;

use cli::Cli;

#[tokio::main]
async fn main() {
    init_tracing();

    match commands::run(Cli::parse()).await {
        Ok(()) => {}
        Err(message) => {
            eprintln!("picogent: {message}");
            std::process::exit(1);
        }
    }
}

/// `PICOGENT_LOG` enables diagnostics; stdout stays reserved for output.
fn init_tracing() {
    let Ok(filter) = std::env::var("PICOGENT_LOG") else {
        return;
    };
    if filter.is_empty() {
        return;
    }
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new(filter))
        .with_writer(std::io::stderr)
        .init();
}
