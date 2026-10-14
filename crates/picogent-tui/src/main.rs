//! Picogent TUI entry point.

use std::path::PathBuf;

fn main() -> std::io::Result<()> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    picogent_tui::loop_::run(cwd)
}
