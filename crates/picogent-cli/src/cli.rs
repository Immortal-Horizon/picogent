//! CLI command tree.

use clap::{Parser, Subcommand};

#[derive(Parser, Debug, Clone)]
#[command(name = "picogent", version = env!("CARGO_PKG_VERSION"), about = "Picogent: a tiny agentic harness")]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
    #[arg(long, global = true, default_value = ".")]
    pub directory: String,
}

#[derive(Subcommand, Debug, Clone)]
pub enum Commands {
    /// Run a session (interactive TUI or headless)
    Run {
        /// Prompt text
        message: Vec<String>,
        /// Resume a session
        #[arg(short, long)]
        session: Option<String>,
        /// Continue from the latest session
        #[arg(short, long)]
        r#continue: bool,
        /// Model reference (provider/model#variant)
        #[arg(long)]
        model: Option<String>,
        /// Agent id
        #[arg(long)]
        agent: Option<String>,
        /// Output format: default | json | silent
        #[arg(long, value_enum, default_value_t = Format::Default)]
        format: Format,
        /// Auto-approve all permission requests
        #[arg(long)]
        auto: bool,
        /// Skip all permission checks
        #[arg(long)]
        yolo: bool,
    },
    /// List sessions
    Sessions {
        #[arg(long, default_value = "10")]
        limit: usize,
        #[arg(long, default_value_t = Format::Table)]
        format: Format,
    },
    /// Show a session's transcript
    Session {
        id: String,
        /// Output format: default | json
        #[arg(long, value_enum, default_value_t = Format::Table)]
        format: Format,
    },
    /// Fork a session at a message boundary and print the new session's id
    Fork {
        /// Session to fork
        id: String,
        /// Copy up to and including this message; omit to copy everything
        #[arg(long)]
        at: Option<String>,
    },
    /// Truncate a session's transcript from a message onward
    Revert {
        /// Session to revert
        id: String,
        /// Delete this message and everything after it; omit to empty the session
        #[arg(long)]
        from: Option<String>,
    },
    /// Take back the last revert, if nothing has been said since
    Undo {
        /// Session to undo in
        id: String,
    },
    /// Rename a session
    Rename {
        /// Session to rename
        id: String,
        /// New title
        title: String,
    },
    /// Show token and cost usage
    Stats {
        /// Days back to include; 0 means everything
        #[arg(long, default_value = "30")]
        days: u32,
        /// Across every project rather than just this one
        #[arg(long)]
        all: bool,
        /// Output format: default | json
        #[arg(long, value_enum, default_value_t = Format::Table)]
        format: Format,
    },
    /// List the subagent sessions a session delegated to
    Tasks {
        /// Parent session
        id: String,
    },
    /// Print a session's durable event log
    Replay {
        id: String,
        /// Resume after this sequence number
        #[arg(long, default_value_t = 0)]
        after: i64,
        /// Output format: default | json
        #[arg(long, value_enum, default_value_t = Format::Table)]
        format: Format,
    },
    /// Inspect / update agent settings
    Agent {
        /// Agent id (build | plan | general)
        id: Option<String>,
        /// List available agents
        #[arg(long)]
        list: bool,
    },
    /// Inspect / update configuration
    Config {
        /// Set default agent id
        #[arg(long)]
        agent: Option<String>,
        /// Set default model reference
        #[arg(long)]
        model: Option<String>,
        /// Print current configuration (default)
        #[arg(long, default_value_t = true)]
        show: bool,
    },
    /// Open the TUI
    Tui {},
    /// Show version
    Version {},
}

impl std::fmt::Display for Format {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Format::Default => write!(f, "default"),
            Format::Table => write!(f, "table"),
            Format::Json => write!(f, "json"),
            Format::Silent => write!(f, "silent"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Format {
    Default,
    Table,
    Json,
    Silent,
}
