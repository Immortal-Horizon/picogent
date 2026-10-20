//! The one entry point.
//!
//! `picogent` with no arguments opens the terminal interface; `picogent run
//! "..."` is headless. They are the same program, built the same way, and
//! they differ only in what they do with the runtime.

use clap::Parser;
use picogent::cli::Cli;
use picogent::runtime::{FrontEnd, Runtime};

fn main() {
    init_tracing();

    match dispatch(Cli::parse()) {
        Ok(()) => {}
        Err(message) => {
            eprintln!("picogent: {message}");
            std::process::exit(1);
        }
    }
}

/// Builds the runtime, then hands it to the front end the arguments select.
fn dispatch(args: Cli) -> Result<(), String> {
    let front_end = args.front_end();
    let cwd = args.cwd()?;

    // One async runtime and one product runtime for the whole process. The
    // terminal interface used to build its own and the headless commands built
    // another, which is how the two ended up disagreeing about the tool set.
    let tokio = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|err| format!("cannot start the async runtime: {err}"))?;
    let runtime = tokio.block_on(Runtime::new(cwd, front_end)).map_err(|err| err.to_string())?;

    match front_end {
        FrontEnd::Terminal => {
            picogent::tui::run(&runtime, tokio.handle()).map_err(|err| err.to_string())
        }
        FrontEnd::Headless(_) => tokio.block_on(picogent::commands::run(&runtime, args)),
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
