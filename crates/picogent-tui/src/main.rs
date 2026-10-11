//! Picogent TUI entry.

use std::env;
use std::path::PathBuf;
mod app;

fn main() -> std::io::Result<()> {
    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    println!("Picogent TUI v{}", env!("CARGO_PKG_VERSION"));
    println!("Working directory: {}", cwd.display());
    println!("Press Ctrl+C to exit.");
    println!("Type /settings to configure provider / theme / mouse.");
    println!("Type /provider to add or edit a provider.");
    println!("Type /model to pick a model (needs ANTHROPIC_API_KEY etc.)");

    let result = crate::app::run_app(cwd);
    if result.is_err() {
        eprintln!("TUI exited with error: {:?}", result);
    }
    Ok(())
}
