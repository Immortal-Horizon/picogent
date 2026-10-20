//! The one entry point.
//!
//! `picogent` with no arguments opens the terminal interface; `picogent run
//! "..."` is headless. They are the same program, built the same way, and
//! they differ only in what they do with the runtime.
//!
//! The dispatch itself is in the library, so that the wiring is testable and
//! the binary is only the shell around it.

use clap::Parser;
use picogent::cli::Cli;

fn main() {
    init_tracing();

    match picogent::dispatch(Cli::parse()) {
        Ok(()) => {}
        Err(message) => {
            eprintln!("picogent: {message}");
            std::process::exit(1);
        }
    }
}

/// `PICOGENT_LOG` enables diagnostics; stdout stays reserved for output.
///
/// The subscriber is installed here and not in the library: a library that
/// installs one takes the choice away from whoever uses it, and two libraries
/// in one process both installing one is a panic at startup.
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
