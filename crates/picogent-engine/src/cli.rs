//! CLI command tree.

use crate::runtime::FrontEnd;
use clap::{Parser, Subcommand, ValueEnum};
use neurust::permission::Mode;
use std::path::PathBuf;

#[derive(Parser, Debug, Clone)]
#[command(name = "picogent", version = env!("CARGO_PKG_VERSION"), about = "Picogent: a tiny agentic harness")]
pub struct Cli {
    /// The command to run. With none, the terminal interface opens.
    #[command(subcommand)]
    pub command: Option<Commands>,
    /// The workspace to act on, relative to the current directory.
    #[arg(long, global = true, default_value = ".")]
    pub directory: String,
}

#[derive(Subcommand, Debug, Clone)]
pub enum Commands {
    /// Analyze the selected project and create an AGENTS.md after confirmation
    Init {
        /// Print the deterministic project manifest instead of generating instructions
        #[arg(long)]
        manifest: bool,
        /// Print the generated draft without writing or asking for confirmation
        #[arg(long)]
        dry_run: bool,
        /// Print machine-readable JSON for the manifest or draft metadata
        #[arg(long)]
        json: bool,
    },
    /// Inspect bounded project context used by Picogent
    Context {
        #[command(subcommand)]
        command: ContextCommands,
    },
    /// Run a session, headless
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
    /// Run the read-only review agent against the current workspace
    Review {
        /// Optional review scope or target description
        target: Vec<String>,
        /// Resume a session instead of creating a review session
        #[arg(short, long)]
        session: Option<String>,
        /// Model reference (provider/model#variant)
        #[arg(long)]
        model: Option<String>,
        /// Output format: default | json | silent
        #[arg(long, value_enum, default_value_t = Format::Default)]
        format: Format,
    },
    /// Create an isolated Git worktree for a branch, tag, or commit
    Worktree {
        /// Git reference to check out in the new worktree
        reference: String,
        /// Destination path; relative paths are resolved from the repository root
        #[arg(long)]
        path: Option<PathBuf>,
        /// Create a detached worktree instead of checking out a branch
        #[arg(long)]
        detach: bool,
    },
    /// List sessions
    Sessions {
        #[arg(long, default_value = "10")]
        limit: usize,
        /// Show only pinned sessions
        #[arg(long)]
        pinned: bool,
        #[arg(long, default_value_t = Format::Table)]
        format: Format,
    },
    /// Search message text and tool output in this workspace's sessions
    Search {
        /// Literal, ASCII case-insensitive text to find
        query: String,
        /// Maximum results to print
        #[arg(long, default_value = "30")]
        limit: usize,
        /// Output format: default | json
        #[arg(long, value_enum, default_value_t = Format::Table)]
        format: Format,
    },
    /// Show a session's transcript
    Session {
        id: String,
        /// Output format: default | json
        #[arg(long, value_enum, default_value_t = Format::Table)]
        format: Format,
    },
    /// Export a session transcript to stdout or a file
    Export {
        id: String,
        /// Output format: json | markdown
        #[arg(long, value_enum, default_value_t = ExportFormat::Markdown)]
        format: ExportFormat,
        /// Write the export to this path instead of stdout
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// Create a local, redacted-first share artifact for a session
    Share {
        id: String,
        /// Output format: html | json
        #[arg(long, value_enum, default_value_t = ShareFormat::Html)]
        format: ShareFormat,
        /// Write the artifact to this path instead of the default filename
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Include transcript text without best-effort secret redaction
        #[arg(long)]
        no_redact: bool,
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
    /// Pin a session in workspace listings
    Pin {
        id: String,
        /// Remove the session pin instead of adding it
        #[arg(long)]
        unpin: bool,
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
    /// List, inspect, or create agent profiles
    Agent {
        #[command(subcommand)]
        command: Option<AgentCommands>,
        /// Agent id (build | plan | general)
        id: Option<String>,
        /// List available agents
        #[arg(long)]
        list: bool,
        /// Output format: auto | table | json
        #[arg(long, value_enum, default_value_t = AgentFormat::Auto)]
        format: AgentFormat,
    },
    /// Discover and search provider models
    Models {
        /// Search terms matched against provider, model id, name, or capabilities
        query: Vec<String>,
        /// Refresh the public models.dev catalog before searching
        #[arg(long)]
        refresh: bool,
        /// Model source to query
        #[arg(long, value_enum, default_value_t = ModelSource::Catalog)]
        source: ModelSource,
        /// Restrict local discovery or catalog search to one provider id
        #[arg(long)]
        provider: Option<String>,
        /// Output format: table | json
        #[arg(long, value_enum, default_value_t = DoctorFormat::Table)]
        format: DoctorFormat,
    },
    /// Configure provider profiles and credentials
    Provider {
        #[command(subcommand)]
        command: ProviderCommands,
    },
    /// Configure local speech models for dictation and voice mode
    Voice {
        #[command(subcommand)]
        command: VoiceCommands,
    },
    /// Inspect / update configuration
    Config {
        /// Reload the current workspace's client config snapshot into the daemon
        #[arg(long, conflicts_with_all = ["agent", "model"])]
        reload: bool,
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
    /// Open the terminal interface
    Tui {},
    /// Serve the Agent Client Protocol over stdio for editor integrations
    Acp {},
    /// Run the per-user daemon in the foreground
    Serve {},
    /// Run the multi-user system daemon in the foreground (service manager use)
    SystemServe {},
    /// Run the per-user OS-keyring broker service
    #[command(name = "credential-broker", hide = true)]
    CredentialBroker {},
    /// Start the per-user daemon in the background if it is not running
    DaemonStart {},
    /// Stop the per-user daemon
    DaemonStop {},
    /// Manage per-user scheduled tasks
    Schedule {
        #[command(subcommand)]
        command: ScheduleCommands,
    },
    /// Enable or disable configured MCP servers
    Mcp {
        #[command(subcommand)]
        command: McpCommands,
    },
    /// Inspect and manage local extension bundles
    Extensions {
        #[command(subcommand)]
        command: ExtensionCommands,
    },
    /// Stop all workspace workers before revoking the daemon service ACL
    Workspace {
        #[command(subcommand)]
        command: WorkspaceCommands,
    },
    /// Inspect or change provider credential storage
    Credentials {
        #[command(subcommand)]
        command: CredentialCommands,
    },
    /// Show whether the per-user daemon is reachable
    DaemonStatus {},
    /// Diagnose workspace config, daemon reachability, and sandbox support
    Doctor {
        /// Output format: table | json
        #[arg(long, value_enum, default_value_t = DoctorFormat::Table)]
        format: DoctorFormat,
    },
    /// Print this user's AppContainer SID for provisioning the selected workspace ACL
    #[cfg(windows)]
    WorkerSid {
        /// Test AppContainer and job assignment without running any worker code
        #[arg(long)]
        verify_launch: bool,
    },
    /// Register this user's AppContainer profile for the selected workspace without changing ACLs
    #[cfg(windows)]
    WorkerRegister {},
    /// Internal daemon process entry point
    #[command(name = "__daemon", hide = true)]
    InternalDaemon {
        #[arg(long)]
        exit_on_stdin_close: bool,
    },
    /// Show version
    Version {},
    /// Generate shell completion scripts
    Completion {
        /// Shell to generate for
        #[arg(value_enum)]
        shell: CompletionShell,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum ContextCommands {
    /// Print the deterministic project manifest
    Manifest {
        /// Print JSON instead of the human-readable report
        #[arg(long)]
        json: bool,
    },
    /// Print the resolved instruction import graph
    Instructions,
    /// Print visible and ignored context paths with bounded reasons
    Ignores,
}

#[derive(Subcommand, Debug, Clone)]
pub enum ScheduleCommands {
    /// Validate and activate the current tasks.toml configuration
    Reload {},
    /// Show the active task configuration generation
    Status {},
}

#[derive(Subcommand, Debug, Clone)]
pub enum McpCommands {
    /// Connect, inspect, or disconnect OAuth credentials for a remote server
    Auth {
        #[command(subcommand)]
        command: McpAuthCommands,
    },
    /// Show configured MCP server health and exposed tools
    Status {
        /// Output format: table | json
        #[arg(long, value_enum, default_value_t = DoctorFormat::Table)]
        format: DoctorFormat,
    },
    /// Reconnect one enabled server
    Reconnect {
        server: String,
        /// Output format: table | json
        #[arg(long, value_enum, default_value_t = DoctorFormat::Table)]
        format: DoctorFormat,
    },
    /// Add a local stdio server in the disabled state
    AddStdio {
        /// Config key used to identify the server
        name: String,
        /// Executable to run
        #[arg(long)]
        command: String,
        /// Working directory relative to the selected workspace
        #[arg(long)]
        cwd: Option<String>,
        /// Argument passed to the executable; may be repeated
        #[arg(long = "arg")]
        args: Vec<String>,
        /// Change the workspace config instead of user config
        #[arg(long)]
        local: bool,
    },
    /// Add a remote HTTP MCP server in the disabled state
    AddHttp {
        /// Config key used to identify the server
        name: String,
        /// HTTP(S) MCP endpoint URL
        #[arg(long)]
        url: String,
        /// Public OAuth Client ID Metadata Document URL (otherwise use DCR)
        #[arg(long)]
        client_metadata_url: Option<String>,
        /// Change the workspace config instead of user config
        #[arg(long)]
        local: bool,
    },
    /// Remove a configured server and stop it on reload
    Remove {
        server: String,
        /// Change the workspace config instead of user config
        #[arg(long)]
        local: bool,
    },
    /// Set or clear one MCP tool's per-call destination allowlist
    Egress {
        #[command(subcommand)]
        command: McpEgressCommands,
    },
    /// Explicitly enable a configured server and reload workspace config
    Enable {
        server: String,
        /// Change the workspace config instead of user config
        #[arg(long)]
        local: bool,
    },
    /// Disable a configured server and stop its daemon-owned process
    Disable {
        server: String,
        /// Change the workspace config instead of user config
        #[arg(long)]
        local: bool,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum McpAuthCommands {
    /// Authorize a configured remote MCP server
    Connect { server: String },
    /// Show whether this workspace has OAuth credentials for a server
    Status { server: String },
    /// Remove this workspace's OAuth credentials for a server
    Disconnect { server: String },
}

#[derive(Subcommand, Debug, Clone)]
pub enum McpEgressCommands {
    /// Replace the destinations a tool may request for interactive approval
    Set {
        server: String,
        tool: String,
        /// Exact host:port; repeat for each destination
        #[arg(long = "destination", required = true)]
        destinations: Vec<String>,
        /// Change the workspace config instead of user config
        #[arg(long)]
        local: bool,
    },
    /// Remove one tool's destination allowlist
    Clear {
        server: String,
        tool: String,
        /// Change the workspace config instead of user config
        #[arg(long)]
        local: bool,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum AgentCommands {
    /// Create a user-configured agent profile
    Create {
        /// New agent id (letters, numbers, `-`, and `_`)
        id: String,
        /// Instructions added to the agent's system context
        #[arg(long, required = true)]
        system_prompt: String,
        /// Short purpose shown by `picogent agent --list`
        #[arg(long)]
        description: Option<String>,
        /// Model reference (`provider/model`)
        #[arg(long)]
        model: Option<String>,
        /// Run this profile as a delegated subagent
        #[arg(long)]
        subagent: bool,
        /// Save the profile in this workspace instead of the user config
        #[arg(long)]
        local: bool,
        /// Disable a named tool for this agent; may be repeated
        #[arg(long = "disable-tool")]
        disabled_tools: Vec<String>,
    },
    /// Update selected fields of a user-configured agent
    Update {
        id: String,
        /// Replace the agent's system instructions
        #[arg(long)]
        system_prompt: Option<String>,
        /// Replace the short purpose shown in the agent list
        #[arg(long)]
        description: Option<String>,
        /// Replace the model reference (`provider/model`)
        #[arg(long)]
        model: Option<String>,
        /// Replace the primary/subagent role
        #[arg(long, value_enum)]
        mode: Option<AgentProfileMode>,
        /// Disable a named tool for this agent; may be repeated
        #[arg(long = "disable-tool")]
        disabled_tools: Vec<String>,
        /// Enable a named tool for this agent; may be repeated
        #[arg(long = "enable-tool")]
        enabled_tools: Vec<String>,
        /// Update the workspace profile instead of the user profile
        #[arg(long)]
        local: bool,
    },
    /// Remove a user-configured agent profile
    Delete {
        id: String,
        /// Delete the workspace profile instead of the user profile
        #[arg(long)]
        local: bool,
    },
}

#[derive(clap::ValueEnum, Debug, Clone, Copy)]
pub enum AgentProfileMode {
    Primary,
    Subagent,
}

#[derive(Subcommand, Debug, Clone)]
pub enum ExtensionCommands {
    /// Validate a local extension bundle without activating it
    Validate { path: PathBuf },
    /// Trust an Ed25519 publisher key for this extension store
    TrustKey {
        key_id: String,
        public_key: String,
        /// Store this trust decision in the selected workspace
        #[arg(long)]
        local: bool,
    },
    /// Install a local bundle, or a Git revision pinned by --commit
    Install {
        source: String,
        /// Require and install this full Git commit ID (40 or 64 hexadecimal characters)
        #[arg(long)]
        commit: Option<String>,
        /// Store this extension in the selected workspace
        #[arg(long)]
        local: bool,
    },
    /// Validate a new full Git commit without changing the installed bundle
    Check {
        id: String,
        /// Candidate full Git commit ID (40 or 64 hexadecimal characters)
        #[arg(long)]
        commit: String,
        /// Inspect the extension installed in the selected workspace store
        #[arg(long)]
        local: bool,
    },
    /// Replace an installed Git bundle with a new full pinned commit
    Update {
        id: String,
        /// New full Git commit ID (40 or 64 hexadecimal characters)
        #[arg(long)]
        commit: String,
        /// Update the extension installed in the selected workspace store
        #[arg(long)]
        local: bool,
    },
    /// List valid bundles in the per-user extension store
    List {
        /// Show extensions installed in the selected workspace
        #[arg(long)]
        local: bool,
    },
    /// Review an installed extension and its command-tool capabilities
    Show {
        id: String,
        /// Inspect the extension installed in the selected workspace store
        #[arg(long)]
        local: bool,
    },
    /// Save or revoke one command tool's exact executable permission
    Grant {
        id: String,
        tool: String,
        /// Resolve the bundle from the selected workspace extension store
        #[arg(long)]
        local: bool,
    },
    Revoke {
        id: String,
        tool: String,
        /// Resolve the bundle from the selected workspace extension store
        #[arg(long)]
        local: bool,
    },
    /// Remove a bundle from the per-user extension store
    Remove {
        id: String,
        /// Remove this extension from the selected workspace store
        #[arg(long)]
        local: bool,
    },
    /// Enable an installed bundle for the next workspace config reload
    Enable {
        id: String,
        /// Enable only this resource category instead of the complete bundle
        #[arg(long, value_enum)]
        resource: Option<ExtensionResourceKindArg>,
        /// Enable this bundle from the selected workspace store
        #[arg(long)]
        local: bool,
    },
    /// Disable an installed bundle for the next workspace config reload
    Disable {
        id: String,
        /// Disable only this resource category instead of the complete bundle
        #[arg(long, value_enum)]
        resource: Option<ExtensionResourceKindArg>,
        /// Disable this bundle from the selected workspace store
        #[arg(long)]
        local: bool,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum VoiceCommands {
    /// Register manually installed local speech model files
    Setup(Box<VoiceSetupArgs>),
    /// List curated local model downloads with size and license information
    Models {},
    /// Show configured local speech model paths
    Status {
        /// Display a machine-readable status object
        #[arg(long, value_enum, default_value_t = VoiceStatusFormat::Table)]
        format: VoiceStatusFormat,
        /// Load configured models and run bounded hardware-free smoke checks
        #[arg(long)]
        verify: bool,
    },
}

#[derive(clap::ValueEnum, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum VoiceStatusFormat {
    #[default]
    Table,
    Json,
}

#[derive(clap::Args, Debug, Clone)]
pub struct VoiceSetupArgs {
    /// Download a curated local model after reviewing its size and license
    #[arg(long, value_enum, value_delimiter = ',')]
    pub download: Vec<VoiceDownloadModelArg>,
    /// Confirm the displayed model license notices without an interactive prompt
    #[arg(long, requires = "download")]
    pub yes: bool,
    #[arg(long, requires_all = ["stt_decoder", "stt_tokens"])]
    pub stt_encoder: Option<PathBuf>,
    #[arg(long, requires = "stt_encoder")]
    pub stt_decoder: Option<PathBuf>,
    #[arg(long, requires = "stt_encoder")]
    pub stt_tokens: Option<PathBuf>,
    #[arg(long, default_value = "en")]
    pub language: String,
    #[arg(long, requires = "tts_tokens")]
    pub tts_model: Option<PathBuf>,
    #[arg(long, requires = "tts_model")]
    pub tts_tokens: Option<PathBuf>,
    #[arg(long, requires = "tts_model")]
    pub tts_lexicon: Option<PathBuf>,
    #[arg(long, requires = "tts_model")]
    pub tts_dict_dir: Option<PathBuf>,
    #[arg(long, requires = "tts_model")]
    pub tts_speaker_id: Option<i32>,
    #[arg(long)]
    pub vad_model: Option<PathBuf>,
}

#[derive(clap::ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoiceDownloadModelArg {
    WhisperTinyEn,
    SileroVad,
    LjspeechMedium,
}

#[derive(clap::ValueEnum, Debug, Clone, Copy)]
pub enum ExtensionResourceKindArg {
    Agents,
    Skills,
    Commands,
    CommandTools,
    Hooks,
}

impl ExtensionResourceKindArg {
    #[must_use]
    pub const fn engine_kind(self) -> crate::extensions::ExtensionResourceKind {
        match self {
            Self::Agents => crate::extensions::ExtensionResourceKind::Agents,
            Self::Skills => crate::extensions::ExtensionResourceKind::Skills,
            Self::Commands => crate::extensions::ExtensionResourceKind::Commands,
            Self::CommandTools => crate::extensions::ExtensionResourceKind::CommandTools,
            Self::Hooks => crate::extensions::ExtensionResourceKind::Hooks,
        }
    }
}

#[derive(Subcommand, Debug, Clone)]
pub enum WorkspaceCommands {
    /// Stop workers and fence this workspace until access is restored
    Revoke {},
    /// Re-enable a workspace after its daemon service ACL is restored
    Restore {},
}

#[derive(Subcommand, Debug, Clone)]
pub enum CredentialCommands {
    /// Show the active provider credential backend
    Status {},
    /// Select config-file or operating-system keyring storage
    Backend { backend: CredentialBackend },
    /// Move provider secrets from config files into the selected keyring
    Migrate {},
    /// Sign in to or disconnect from a ChatGPT Plan account
    Chatgpt {
        #[command(subcommand)]
        command: ChatgptAuthCommands,
    },
    /// Allow or deny scheduled use of a ChatGPT plan connection
    ChatgptBackgroundUsage {
        #[arg(value_enum)]
        action: ChatgptBackgroundUsageAction,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum ChatgptAuthCommands {
    /// Sign in using the system browser
    Connect {},
    /// List model slugs available to the connected account
    Models {},
    /// Show the saved ChatGPT account and granted plan scope
    Status {},
    /// Remove the saved ChatGPT account from this user profile
    Disconnect {},
}

#[derive(clap::ValueEnum, Debug, Clone, Copy)]
pub enum ChatgptBackgroundUsageAction {
    Allow,
    Deny,
}

#[derive(clap::ValueEnum, Debug, Clone, Copy)]
pub enum CredentialBackend {
    Config,
    Keyring,
}

impl Cli {
    /// The front end this invocation selects.
    ///
    /// No command at all opens the terminal interface, because that is what a
    /// program called `picogent` with no arguments should do. `picogent tui`
    /// says the same thing out loud.
    ///
    /// # Examples
    ///
    /// ```
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// use clap::Parser;
    /// use picogent_engine::cli::Cli;
    /// use picogent_engine::runtime::FrontEnd;
    /// use neurust::permission::Mode;
    ///
    /// assert!(matches!(Cli::parse_from(["picogent"]).front_end(), FrontEnd::Terminal));
    /// assert!(matches!(Cli::parse_from(["picogent", "tui"]).front_end(), FrontEnd::Terminal));
    ///
    /// // A headless run denies by default: nobody is there to answer a
    /// // permission prompt.
    /// assert!(matches!(
    ///     Cli::parse_from(["picogent", "run"]).front_end(),
    ///     FrontEnd::Headless(Mode::DenyAll)
    /// ));
    /// assert!(matches!(
    ///     Cli::parse_from(["picogent", "run", "--auto"]).front_end(),
    ///     FrontEnd::Headless(Mode::AutoAccept)
    /// ));
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn front_end(&self) -> FrontEnd {
        match &self.command {
            None | Some(Commands::Tui {}) => FrontEnd::Terminal,
            Some(Commands::Init { .. } | Commands::Context { .. }) => FrontEnd::Terminal,
            Some(Commands::Run { auto, yolo, .. }) => {
                FrontEnd::Headless(permission_mode(*auto, *yolo))
            }
            Some(Commands::Review { .. }) => FrontEnd::Headless(Mode::AutoAccept),
            // Every other command is headless and runs no tools, so it denies
            // by default: a command with nobody to answer it must not block.
            Some(_) => FrontEnd::Headless(Mode::DenyAll),
        }
    }

    /// The workspace to act on.
    ///
    /// # Errors
    ///
    /// Returns a message naming the problem if the directory does not exist or
    /// cannot be read.
    pub fn cwd(&self) -> Result<PathBuf, String> {
        let current = std::env::current_dir()
            .map_err(|err| format!("cannot read the working directory: {err}"))?;
        let chosen = current.join(&self.directory);
        if !chosen.is_dir() {
            return Err(format!("{} is not a directory", chosen.display()));
        }
        Ok(chosen)
    }
}

/// `--yolo` skips permission handling, `--auto` auto-accepts, and plain
/// headless runs deny by default: there is nobody there to answer a prompt.
fn permission_mode(auto: bool, yolo: bool) -> Mode {
    if yolo {
        Mode::Bypass
    } else if auto {
        Mode::AutoAccept
    } else {
        Mode::DenyAll
    }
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum AgentFormat {
    /// Preserve existing behavior: inspect one agent as JSON, lists as a table.
    #[default]
    Auto,
    Table,
    Json,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum ModelSource {
    #[default]
    Catalog,
    Local,
    Chatgpt,
}

#[derive(Subcommand, Debug, Clone)]
pub enum ProviderCommands {
    /// List merged provider profiles without revealing credentials
    List {
        /// Output format: table | json
        #[arg(long, value_enum, default_value_t = DoctorFormat::Table)]
        format: DoctorFormat,
    },
    /// Show redacted provider configuration and endpoint health
    Health {
        /// Output format: table | json
        #[arg(long, value_enum, default_value_t = DoctorFormat::Table)]
        format: DoctorFormat,
    },
    /// Add or replace a provider profile
    Add {
        /// Provider id (letters, numbers, `-`, and `_`)
        id: String,
        /// API dialect
        #[arg(long, value_enum)]
        api: ProviderApi,
        /// Provider base URL
        #[arg(long)]
        base_url: String,
        /// Display name
        #[arg(long)]
        name: Option<String>,
        /// Default model id for this provider
        #[arg(long)]
        model: Option<String>,
        /// Read the API key from this environment variable
        #[arg(long)]
        api_key_env: Option<String>,
        /// Read an Authorization header value from this environment variable
        #[arg(long)]
        authorization_env: Option<String>,
        /// Nonsecret header assignment, repeated as NAME=VALUE
        #[arg(long = "header", value_name = "NAME=VALUE")]
        headers: Vec<String>,
        /// Save in workspace-local config instead of user config
        #[arg(long)]
        local: bool,
        /// Save the profile disabled
        #[arg(long)]
        disabled: bool,
    },
    /// Prompt for and save one provider credential without echoing it
    Login {
        /// Existing provider id
        id: String,
        /// Save in workspace-local credential scope instead of user scope
        #[arg(long)]
        local: bool,
        /// Save an Authorization header instead of an API key
        #[arg(long)]
        authorization: bool,
    },
    /// Remove a provider profile from one config scope
    Remove {
        id: String,
        /// Remove from workspace-local config instead of user config
        #[arg(long)]
        local: bool,
    },
}

#[derive(clap::ValueEnum, Debug, Clone, Copy)]
pub enum ProviderApi {
    Openai,
    OpenaiCompatible,
    Anthropic,
    Google,
    Responses,
}

impl ProviderApi {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Openai => "openai",
            Self::OpenaiCompatible => "openai-compatible",
            Self::Anthropic => "anthropic",
            Self::Google => "google",
            Self::Responses => "responses",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum DoctorFormat {
    #[default]
    Table,
    Json,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum CompletionShell {
    Bash,
    Elvish,
    Fish,
    #[value(name = "powershell", alias = "pwsh")]
    PowerShell,
    Zsh,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum ExportFormat {
    Json,
    Markdown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum ShareFormat {
    Html,
    Json,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_init_is_an_interactive_command() {
        let cli = Cli::try_parse_from(["picogent", "init"]).unwrap();
        assert!(matches!(cli.command, Some(Commands::Init { .. })));
        assert_eq!(cli.front_end(), FrontEnd::Terminal);
    }

    #[test]
    fn project_context_commands_parse_without_starting_a_ui() {
        let init = Cli::try_parse_from(["picogent", "init", "--manifest", "--json"]).unwrap();
        assert!(matches!(
            init.command,
            Some(Commands::Init { manifest: true, dry_run: false, json: true })
        ));

        let context = Cli::try_parse_from(["picogent", "context", "manifest", "--json"]).unwrap();
        assert!(matches!(
            context.command,
            Some(Commands::Context { command: ContextCommands::Manifest { json: true } })
        ));
        assert_eq!(context.front_end(), FrontEnd::Terminal);
    }

    #[test]
    fn credential_backend_and_migration_commands_parse() {
        let backend =
            Cli::try_parse_from(["picogent", "credentials", "backend", "keyring"]).unwrap();
        assert!(matches!(
            backend.command,
            Some(Commands::Credentials {
                command: CredentialCommands::Backend { backend: CredentialBackend::Keyring }
            })
        ));

        let migration = Cli::try_parse_from(["picogent", "credentials", "migrate"]).unwrap();
        assert!(matches!(
            migration.command,
            Some(Commands::Credentials { command: CredentialCommands::Migrate {} })
        ));

        let allow =
            Cli::try_parse_from(["picogent", "credentials", "chatgpt-background-usage", "allow"])
                .unwrap();
        assert!(matches!(
            allow.command,
            Some(Commands::Credentials {
                command: CredentialCommands::ChatgptBackgroundUsage {
                    action: ChatgptBackgroundUsageAction::Allow
                }
            })
        ));

        for (action, expected) in [
            ("connect", ChatgptAuthCommands::Connect {}),
            ("models", ChatgptAuthCommands::Models {}),
            ("status", ChatgptAuthCommands::Status {}),
            ("disconnect", ChatgptAuthCommands::Disconnect {}),
        ] {
            let parsed =
                Cli::try_parse_from(["picogent", "credentials", "chatgpt", action]).unwrap();
            assert!(matches!(
                parsed.command,
                Some(Commands::Credentials { command: CredentialCommands::Chatgpt { command } })
                    if std::mem::discriminant(&command) == std::mem::discriminant(&expected)
            ));
        }
    }

    #[test]
    fn system_daemon_command_is_explicit() {
        let cli = Cli::try_parse_from(["picogent", "system-serve"]).unwrap();
        assert!(matches!(cli.command, Some(Commands::SystemServe {})));
    }

    #[test]
    fn voice_setup_accepts_complete_stt_and_optional_tts_paths() {
        assert!(Cli::try_parse_from(["picogent", "voice", "setup"]).is_ok());
        let cli = Cli::try_parse_from([
            "picogent",
            "voice",
            "setup",
            "--stt-encoder",
            "encoder.onnx",
            "--stt-decoder",
            "decoder.onnx",
            "--stt-tokens",
            "tokens.txt",
            "--tts-model",
            "voice.onnx",
            "--tts-tokens",
            "tts-tokens.txt",
            "--tts-dict-dir",
            "espeak-ng-data",
            "--tts-speaker-id",
            "0",
            "--vad-model",
            "vad.onnx",
        ])
        .unwrap();
        assert!(matches!(cli.command,
            Some(Commands::Voice { command: VoiceCommands::Setup(setup) })
                if setup.stt_encoder == Some(PathBuf::from("encoder.onnx"))
                    && setup.stt_decoder == Some(PathBuf::from("decoder.onnx"))
                    && setup.stt_tokens == Some(PathBuf::from("tokens.txt"))
                    && setup.tts_model == Some(PathBuf::from("voice.onnx"))
                    && setup.tts_tokens == Some(PathBuf::from("tts-tokens.txt"))
                    && setup.tts_dict_dir == Some(PathBuf::from("espeak-ng-data"))
                    && setup.tts_speaker_id == Some(0)
                    && setup.vad_model == Some(PathBuf::from("vad.onnx"))
        ));
        assert!(
            Cli::try_parse_from(["picogent", "voice", "setup", "--stt-encoder", "encoder.onnx"])
                .is_err()
        );
        assert!(
            Cli::try_parse_from(["picogent", "voice", "setup", "--vad-model", "vad.onnx"]).is_ok()
        );
        assert!(
            Cli::try_parse_from([
                "picogent",
                "voice",
                "setup",
                "--tts-model",
                "voice.onnx",
                "--tts-tokens",
                "tokens.txt"
            ])
            .is_ok()
        );
    }

    #[test]
    fn voice_model_setup_accepts_curated_downloads_and_explicit_acknowledgement() {
        let cli = Cli::try_parse_from([
            "picogent",
            "voice",
            "setup",
            "--download",
            "whisper-tiny-en,silero-vad,ljspeech-medium",
            "--yes",
        ])
        .unwrap();
        assert!(matches!(cli.command,
            Some(Commands::Voice { command: VoiceCommands::Setup(setup) })
                if setup.download == vec![VoiceDownloadModelArg::WhisperTinyEn, VoiceDownloadModelArg::SileroVad, VoiceDownloadModelArg::LjspeechMedium]
                    && setup.yes
        ));
        assert!(Cli::try_parse_from(["picogent", "voice", "models"]).is_ok());
    }

    #[test]
    fn voice_status_defaults_to_readable_output_and_accepts_json() {
        assert!(matches!(
            Cli::try_parse_from(["picogent", "voice", "status"]).unwrap().command,
            Some(Commands::Voice {
                command: VoiceCommands::Status { format: VoiceStatusFormat::Table, .. }
            })
        ));
        assert!(matches!(
            Cli::try_parse_from(["picogent", "voice", "status", "--format", "json"])
                .unwrap()
                .command,
            Some(Commands::Voice {
                command: VoiceCommands::Status { format: VoiceStatusFormat::Json, .. }
            })
        ));
    }

    #[test]
    fn mcp_server_enable_and_disable_commands_parse_with_scope() {
        assert!(matches!(
            Cli::try_parse_from(["picogent", "mcp", "enable", "docs", "--local"])
                .unwrap()
                .command,
            Some(Commands::Mcp {
                command: McpCommands::Enable { server, local: true }
            }) if server == "docs"
        ));
        assert!(matches!(
            Cli::try_parse_from(["picogent", "mcp", "disable", "docs"])
                .unwrap()
                .command,
            Some(Commands::Mcp {
                command: McpCommands::Disable { server, local: false }
            }) if server == "docs"
        ));
    }

    #[test]
    fn mcp_oauth_commands_parse() {
        for (verb, expected) in [("connect", 0), ("status", 1), ("disconnect", 2)] {
            let parsed = Cli::try_parse_from(["picogent", "mcp", "auth", verb, "docs"]).unwrap();
            let Some(Commands::Mcp { command: McpCommands::Auth { command } }) = parsed.command
            else {
                panic!("expected MCP auth command");
            };
            let (actual, server) = match command {
                McpAuthCommands::Connect { server } => (0, server),
                McpAuthCommands::Status { server } => (1, server),
                McpAuthCommands::Disconnect { server } => (2, server),
            };
            assert_eq!(actual, expected);
            assert_eq!(server, "docs");
        }
    }

    #[test]
    fn mcp_status_and_reconnect_commands_parse_with_output_format() {
        assert!(matches!(
            Cli::try_parse_from(["picogent", "mcp", "status", "--format", "json"]).unwrap().command,
            Some(Commands::Mcp { command: McpCommands::Status { format: DoctorFormat::Json } })
        ));
        assert!(matches!(
            Cli::try_parse_from([
                "picogent",
                "mcp",
                "reconnect",
                "docs",
                "--format",
                "table"
            ])
            .unwrap()
            .command,
            Some(Commands::Mcp {
                command: McpCommands::Reconnect { server, format: DoctorFormat::Table }
            }) if server == "docs"
        ));
    }

    #[test]
    fn mcp_stdio_setup_and_removal_commands_parse() {
        assert!(matches!(
            Cli::try_parse_from([
                "picogent",
                "mcp",
                "add-stdio",
                "docs",
                "--command",
                "/usr/bin/node",
                "--cwd",
                "tools/docs",
                "--arg",
                "server.js",
                "--local",
            ])
            .unwrap()
            .command,
            Some(Commands::Mcp {
                command: McpCommands::AddStdio { name, command, cwd, args, local: true }
            }) if name == "docs" && command == "/usr/bin/node" && cwd.as_deref() == Some("tools/docs") && args == ["server.js"]
        ));
        assert!(matches!(
            Cli::try_parse_from(["picogent", "mcp", "remove", "docs"])
                .unwrap()
                .command,
            Some(Commands::Mcp {
                command: McpCommands::Remove { server, local: false }
            }) if server == "docs"
        ));
        assert!(matches!(
            Cli::try_parse_from([
                "picogent",
                "mcp",
                "add-http",
                "docs",
                "--url",
                "https://mcp.example.test/v1",
                "--local",
            ])
            .unwrap()
            .command,
            Some(Commands::Mcp {
                command: McpCommands::AddHttp {
                    name,
                    url,
                    client_metadata_url,
                    local: true
                }
            }) if name == "docs" && url == "https://mcp.example.test/v1" && client_metadata_url.is_none()
        ));
        assert!(matches!(
            Cli::try_parse_from([
                "picogent",
                "mcp",
                "add-http",
                "docs",
                "--url",
                "https://mcp.example.test/v1",
                "--client-metadata-url",
                "https://client.example.test/.well-known/oauth-client",
            ])
            .unwrap()
            .command,
            Some(Commands::Mcp {
                command: McpCommands::AddHttp { client_metadata_url: Some(url), local: false, .. }
            }) if url == "https://client.example.test/.well-known/oauth-client"
        ));
    }

    #[test]
    fn mcp_egress_commands_parse_repeated_destinations() {
        assert!(matches!(
            Cli::try_parse_from([
                "picogent",
                "mcp",
                "egress",
                "set",
                "docs",
                "fetch",
                "--destination",
                "docs.example:443",
                "--destination",
                "cdn.example:8443",
                "--local",
            ])
            .unwrap()
            .command,
            Some(Commands::Mcp {
                command: McpCommands::Egress {
                    command: McpEgressCommands::Set { server, tool, destinations, local: true }
                }
            }) if server == "docs" && tool == "fetch" && destinations.len() == 2
        ));
        assert!(matches!(
            Cli::try_parse_from(["picogent", "mcp", "egress", "clear", "docs", "fetch"])
                .unwrap()
                .command,
            Some(Commands::Mcp {
                command: McpCommands::Egress { command: McpEgressCommands::Clear { .. } }
            })
        ));
    }

    #[test]
    fn session_search_command_accepts_query_limit_and_json_format() {
        let cli = Cli::try_parse_from([
            "picogent", "search", "needle", "--limit", "12", "--format", "json",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Some(Commands::Search { query, limit: 12, format: Format::Json }) if query == "needle"
        ));
    }

    #[test]
    fn doctor_command_defaults_to_table_and_accepts_json() {
        assert!(matches!(
            Cli::try_parse_from(["picogent", "doctor"]).unwrap().command,
            Some(Commands::Doctor { format: DoctorFormat::Table })
        ));
        assert!(matches!(
            Cli::try_parse_from(["picogent", "doctor", "--format", "json"]).unwrap().command,
            Some(Commands::Doctor { format: DoctorFormat::Json })
        ));
        assert!(Cli::try_parse_from(["picogent", "doctor", "--format", "silent"]).is_err());
    }

    #[test]
    fn transcript_export_defaults_to_markdown_and_accepts_json() {
        let markdown = Cli::try_parse_from(["picogent", "export", "ses_1"]).unwrap();
        assert!(matches!(
            markdown.command,
            Some(Commands::Export { format: ExportFormat::Markdown, .. })
        ));
        let json =
            Cli::try_parse_from(["picogent", "export", "ses_1", "--format", "json"]).unwrap();
        assert!(matches!(json.command, Some(Commands::Export { format: ExportFormat::Json, .. })));
        let file = Cli::try_parse_from([
            "picogent",
            "export",
            "ses_1",
            "--format",
            "json",
            "--output",
            "session.json",
        ])
        .unwrap();
        assert!(matches!(
            file.command,
            Some(Commands::Export { output: Some(path), .. })
                if path.as_path() == std::path::Path::new("session.json")
        ));
    }

    #[test]
    fn session_share_defaults_to_html_and_accepts_explicit_json_and_no_redaction() {
        let html = Cli::try_parse_from(["picogent", "share", "ses_1"]).unwrap();
        assert!(matches!(
            html.command,
            Some(Commands::Share { format: ShareFormat::Html, no_redact: false, .. })
        ));
        let json =
            Cli::try_parse_from(["picogent", "share", "ses_1", "--format", "json", "--no-redact"])
                .unwrap();
        assert!(matches!(
            json.command,
            Some(Commands::Share { format: ShareFormat::Json, no_redact: true, .. })
        ));
    }

    #[test]
    fn extension_bundle_validation_command_parses() {
        let cli =
            Cli::try_parse_from(["picogent", "extensions", "validate", "./review-kit"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Commands::Extensions {
                command: ExtensionCommands::Validate { path }
            }) if path == std::path::Path::new("./review-kit")
        ));
    }

    #[test]
    fn extension_trust_key_command_parses() {
        let cli = Cli::try_parse_from([
            "picogent",
            "extensions",
            "trust-key",
            "publisher/key",
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
            "--local",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Some(Commands::Extensions { command: ExtensionCommands::TrustKey { local: true, .. } })
        ));
    }

    #[test]
    fn extension_install_list_and_remove_commands_parse() {
        assert!(matches!(
            Cli::try_parse_from(["picogent", "extensions", "install", "./review-kit"])
                .unwrap()
                .command,
            Some(Commands::Extensions { command: ExtensionCommands::Install { .. } })
        ));
        assert!(matches!(
            Cli::try_parse_from(["picogent", "extensions", "install", "./review-kit", "--local"])
                .unwrap()
                .command,
            Some(Commands::Extensions { command: ExtensionCommands::Install { local: true, .. } })
        ));
        assert!(matches!(
            Cli::try_parse_from([
                "picogent",
                "extensions",
                "install",
                "https://example.com/review-kit.git",
                "--commit",
                "0123456789012345678901234567890123456789",
            ])
            .unwrap()
            .command,
            Some(Commands::Extensions {
                command: ExtensionCommands::Install {
                    commit: Some(commit), ..
                }
            }) if commit == "0123456789012345678901234567890123456789"
        ));
        assert!(matches!(
            Cli::try_parse_from(["picogent", "extensions", "list"]).unwrap().command,
            Some(Commands::Extensions { command: ExtensionCommands::List { .. } })
        ));
        assert!(matches!(
            Cli::try_parse_from(["picogent", "extensions", "show", "review-kit", "--local"])
                .unwrap()
                .command,
            Some(Commands::Extensions {
                command: ExtensionCommands::Show { id, local: true }
            }) if id == "review-kit"
        ));
        assert!(matches!(
            Cli::try_parse_from(["picogent", "extensions", "grant", "review-kit", "notify"])
                .unwrap()
                .command,
            Some(Commands::Extensions {
                command: ExtensionCommands::Grant { id, tool, local: false }
            }) if id == "review-kit" && tool == "notify"
        ));
        assert!(matches!(
            Cli::try_parse_from([
                "picogent",
                "extensions",
                "revoke",
                "review-kit",
                "notify",
                "--local",
            ])
            .unwrap()
            .command,
            Some(Commands::Extensions {
                command: ExtensionCommands::Revoke { id, tool, local: true }
            }) if id == "review-kit" && tool == "notify"
        ));
        assert!(matches!(
            Cli::try_parse_from(["picogent", "extensions", "remove", "review-kit"])
                .unwrap()
                .command,
            Some(Commands::Extensions { command: ExtensionCommands::Remove { .. } })
        ));
        assert!(matches!(
            Cli::try_parse_from(["picogent", "extensions", "enable", "review-kit"])
                .unwrap()
                .command,
            Some(Commands::Extensions { command: ExtensionCommands::Enable { .. } })
        ));
        assert!(matches!(
            Cli::try_parse_from(["picogent", "extensions", "disable", "review-kit"])
                .unwrap()
                .command,
            Some(Commands::Extensions { command: ExtensionCommands::Disable { .. } })
        ));
        assert!(matches!(
            Cli::try_parse_from([
                "picogent",
                "extensions",
                "enable",
                "review-kit",
                "--resource",
                "command-tools",
                "--local",
            ])
            .unwrap()
            .command,
            Some(Commands::Extensions {
                command: ExtensionCommands::Enable {
                    resource: Some(ExtensionResourceKindArg::CommandTools),
                    local: true,
                    ..
                }
            })
        ));
        assert!(matches!(
            Cli::try_parse_from([
                "picogent",
                "extensions",
                "disable",
                "review-kit",
                "--resource",
                "hooks",
            ])
            .unwrap()
            .command,
            Some(Commands::Extensions {
                command: ExtensionCommands::Disable {
                    resource: Some(ExtensionResourceKindArg::Hooks),
                    ..
                }
            })
        ));
        let check_commit = "a".repeat(40);
        assert!(matches!(
            Cli::try_parse_from([
                "picogent",
                "extensions",
                "check",
                "review-kit",
                "--commit",
                &check_commit,
            ])
            .unwrap()
            .command,
            Some(Commands::Extensions { command: ExtensionCommands::Check { .. } })
        ));
        let update_commit = "b".repeat(40);
        assert!(matches!(
            Cli::try_parse_from([
                "picogent",
                "extensions",
                "update",
                "review-kit",
                "--commit",
                &update_commit,
            ])
            .unwrap()
            .command,
            Some(Commands::Extensions { command: ExtensionCommands::Update { .. } })
        ));
        assert!(matches!(
            Cli::try_parse_from(["picogent", "config", "--reload"]).unwrap().command,
            Some(Commands::Config { reload: true, .. })
        ));
    }

    #[test]
    fn agent_create_parses_without_changing_list_and_inspect_forms() {
        assert!(matches!(
            Cli::try_parse_from([
                "picogent",
                "agent",
                "create",
                "reviewer",
                "--system-prompt",
                "Review changes for correctness.",
                "--description",
                "Code reviewer",
                "--model",
                "local/qwen-coder",
                "--subagent",
                "--local",
                "--disable-tool",
                "shell",
            ])
            .unwrap()
            .command,
            Some(Commands::Agent {
                command: Some(AgentCommands::Create { id, subagent: true, local: true, .. }),
                ..
            }) if id == "reviewer"
        ));
        assert!(matches!(
            Cli::try_parse_from(["picogent", "agent", "reviewer"]).unwrap().command,
            Some(Commands::Agent { command: None, id: Some(id), list: false, .. }) if id == "reviewer"
        ));
        assert!(matches!(
            Cli::try_parse_from(["picogent", "agent", "--list"]).unwrap().command,
            Some(Commands::Agent { command: None, id: None, list: true, .. })
        ));
        assert!(matches!(
            Cli::try_parse_from(["picogent", "agent", "--format", "json"]).unwrap().command,
            Some(Commands::Agent { format: AgentFormat::Json, .. })
        ));
        assert!(matches!(
            Cli::try_parse_from([
                "picogent",
                "agent",
                "update",
                "reviewer",
                "--mode",
                "primary",
                "--enable-tool",
                "read",
            ])
            .unwrap()
            .command,
            Some(Commands::Agent {
                command: Some(AgentCommands::Update { id, mode: Some(AgentProfileMode::Primary), .. }),
                ..
            }) if id == "reviewer"
        ));
        assert!(matches!(
            Cli::try_parse_from(["picogent", "agent", "delete", "reviewer", "--local"])
                .unwrap()
                .command,
            Some(Commands::Agent {
                command: Some(AgentCommands::Delete { id, local: true }),
                ..
            }) if id == "reviewer"
        ));
    }

    #[test]
    fn model_discovery_parses_source_refresh_provider_and_format() {
        assert!(matches!(
            Cli::try_parse_from([
                "picogent",
                "models",
                "tools",
                "--source",
                "local",
                "--provider",
                "ollama",
                "--format",
                "json",
            ])
            .unwrap()
            .command,
            Some(Commands::Models {
                query,
                refresh: false,
                source: ModelSource::Local,
                provider: Some(provider),
                format: DoctorFormat::Json,
            }) if query == vec!["tools"] && provider == "ollama"
        ));
    }

    #[test]
    fn provider_commands_parse_nonsecret_profile_options() {
        assert!(matches!(
            Cli::try_parse_from([
                "picogent",
                "provider",
                "add",
                "example",
                "--api",
                "openai-compatible",
                "--base-url",
                "http://localhost:1234/v1",
                "--api-key-env",
                "EXAMPLE_KEY",
                "--header",
                "X-Tenant=alpha",
                "--local",
            ])
            .unwrap()
            .command,
            Some(Commands::Provider {
                command: ProviderCommands::Add {
                    id,
                    api: ProviderApi::OpenaiCompatible,
                    local: true,
                    headers,
                    api_key_env: Some(env),
                    ..
                }
            }) if id == "example" && env == "EXAMPLE_KEY" && headers == vec!["X-Tenant=alpha"]
        ));
    }

    #[test]
    fn provider_health_command_parses_json_output() {
        assert!(matches!(
            Cli::try_parse_from(["picogent", "provider", "health", "--format", "json"])
                .unwrap()
                .command,
            Some(Commands::Provider {
                command: ProviderCommands::Health { format: DoctorFormat::Json }
            })
        ));
    }

    #[test]
    fn provider_login_parses_scope_and_authorization_mode() {
        assert!(matches!(
            Cli::try_parse_from([
                "picogent",
                "provider",
                "login",
                "openai",
                "--local",
                "--authorization",
            ])
            .unwrap()
            .command,
            Some(Commands::Provider {
                command: ProviderCommands::Login {
                    id,
                    local: true,
                    authorization: true,
                }
            }) if id == "openai"
        ));
    }

    #[test]
    fn completion_command_parses_supported_shells() {
        assert!(matches!(
            Cli::try_parse_from(["picogent", "completion", "powershell"]).unwrap().command,
            Some(Commands::Completion { shell: CompletionShell::PowerShell })
        ));
        assert!(Cli::try_parse_from(["picogent", "completion", "cmd"]).is_err());
    }

    #[test]
    fn review_command_parses_scope_and_output_options() {
        assert!(matches!(
            Cli::try_parse_from([
                "picogent",
                "review",
                "src",
                "--session",
                "ses_1",
                "--model",
                "openai/gpt-5",
                "--format",
                "json",
            ])
            .unwrap()
            .command,
            Some(Commands::Review { target, session: Some(session), model: Some(model), format: Format::Json })
                if target == vec!["src"] && session == "ses_1" && model == "openai/gpt-5"
        ));
    }

    #[test]
    fn worktree_command_parses_reference_path_and_detach() {
        assert!(matches!(
            Cli::try_parse_from([
                "picogent",
                "worktree",
                "feature/demo",
                "--path",
                "../demo-worktree",
                "--detach",
            ])
            .unwrap()
            .command,
            Some(Commands::Worktree { reference, path: Some(path), detach: true })
                if reference == "feature/demo" && path == std::path::Path::new("../demo-worktree")
        ));
    }

    #[test]
    fn pin_command_parses_pin_and_unpin_forms() {
        assert!(matches!(
            Cli::try_parse_from(["picogent", "pin", "ses_1"]).unwrap().command,
            Some(Commands::Pin { id, unpin: false }) if id == "ses_1"
        ));
        assert!(matches!(
            Cli::try_parse_from(["picogent", "pin", "ses_1", "--unpin"])
                .unwrap()
                .command,
            Some(Commands::Pin { id, unpin: true }) if id == "ses_1"
        ));
    }

    #[test]
    fn sessions_command_parses_pinned_filter() {
        assert!(matches!(
            Cli::try_parse_from(["picogent", "sessions", "--pinned"]).unwrap().command,
            Some(Commands::Sessions { pinned: true, .. })
        ));
    }
}
