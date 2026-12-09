//! Process-wide wiring, shared by every front end.
//!
//! One config, one store handle, one event bus, one tool registry, one set of
//! discovered skills and commands. The terminal interface and the headless
//! commands are two views of this, not two wirings of it.
//!
//! Commands must not open their own database: two handles mean two databases,
//! and saved permissions or sessions written through one are invisible to the
//! other.

use crate::config_model::ConfigWalk;
use crate::settings::Settings;
#[cfg(all(
    not(target_os = "linux"),
    not(target_os = "freebsd"),
    not(target_os = "openbsd"),
    not(windows)
))]
use crate::worker_sandbox::{ToolExecutionRoute, execution_route};
#[cfg(all(
    not(target_os = "linux"),
    not(target_os = "freebsd"),
    not(target_os = "openbsd"),
    not(windows)
))]
use futures_util::future::BoxFuture;
use neurust::bus::Bus;
use neurust::catalog::Catalog;
use neurust::command::Command;
use neurust::config::Config;
#[cfg(all(
    not(target_os = "linux"),
    not(target_os = "freebsd"),
    not(target_os = "openbsd"),
    not(windows)
))]
use neurust::error::Error;
use neurust::mcp::McpRegistry;
use neurust::permission::{Mode, Permissions};
use neurust::provider::registry::Registry;
use neurust::registry::{ReloadReport, ToolEdit};
use neurust::session::{Recovery, SessionManager, discover_commands, discover_skills};
use neurust::skill::Skill;
use neurust::tool::ToolRegistry;
#[cfg(all(
    not(target_os = "linux"),
    not(target_os = "freebsd"),
    not(target_os = "openbsd"),
    not(windows)
))]
use neurust::tool::{Tool, ToolContext, ToolExecutionCapabilities, ToolExecutor, ToolOutput};
use neurust_store::Store;
use neurust_tools::search::consent::ConsentGate;
#[cfg(all(
    not(target_os = "linux"),
    not(target_os = "freebsd"),
    not(target_os = "openbsd"),
    not(windows)
))]
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Mutex;

/// Stable workspace identity across Windows' normal and verbatim path forms.
///
/// The daemon canonicalizes workspace paths before opening a runtime. On
/// Windows that may add the `\\?\` prefix, while a TUI runtime created from
/// `current_dir()` usually has the ordinary drive path. Project IDs must be
/// identical for both representations, even though runtime filesystem access
/// can keep using the canonical path.
fn project_path_key(path: &Path) -> Result<String, String> {
    let canonical = std::fs::canonicalize(path)
        .map_err(|error| format!("cannot resolve workspace {}: {error}", path.display()))?;
    let value = canonical.to_string_lossy();
    #[cfg(windows)]
    let value = {
        if let Some(unc) = value.strip_prefix("\\\\?\\UNC\\") {
            format!("\\\\{unc}")
        } else if let Some(drive) = value.strip_prefix("\\\\?\\")
            && drive.as_bytes().get(1) == Some(&b':')
        {
            drive.to_owned()
        } else {
            value.into_owned()
        }
    };
    #[cfg(not(windows))]
    let value = value.into_owned();
    Ok(value)
}

/// Which front end is driving, and what it can answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrontEnd {
    /// The terminal interface.
    ///
    /// A person is there, so it answers permission prompts and the questions a
    /// tool asks. A request nobody can answer parks the turn for ever, which is
    /// why this is a property of the front end rather than of the session.
    Terminal,
    /// A headless command, under a permission mode.
    Headless(Mode),
}

impl FrontEnd {
    /// The permission mode this front end runs under.
    #[must_use]
    pub fn mode(self) -> Mode {
        match self {
            FrontEnd::Terminal => Mode::Prompt,
            FrontEnd::Headless(mode) => mode,
        }
    }

    /// Whether somebody is there to answer a question.
    fn answerable(self) -> bool {
        matches!(self, FrontEnd::Terminal)
    }
}

/// Everything a front end needs, and nothing it does not.
///
/// One config, one store, one event bus, one tool registry, one set of
/// discovered skills and commands. The terminal interface and the headless
/// commands are two views of this, not two wirings of it — which is how the two
/// came to disagree about the tool set before they shared one.
///
/// # Examples
///
/// The runtime opens the database Picogent uses, so this example is compiled
/// but not run: a test must not touch the reader's own sessions.
///
/// ```no_run
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// use picogent::runtime::{FrontEnd, Runtime};
///
/// let tokio = tokio::runtime::Runtime::new()?;
/// let runtime = tokio.block_on(Runtime::new(
///     std::path::PathBuf::from("/w"),
///     FrontEnd::Headless(neurust::permission::Mode::DenyAll),
/// ))?;
///
/// assert!(!runtime.skills().is_empty() || runtime.skills().is_empty());
/// # Ok(())
/// # }
/// ```
pub struct Runtime {
    /// The workspace this runtime acts on.
    pub cwd: PathBuf,
    /// Who this process is.
    ///
    /// The engine does not know its own name; this says it. Carried rather
    /// than read from a global so that two hosts in one process have two
    /// identities.
    pub identity: Arc<neurust::Identity>,
    /// The configuration, resolved once.
    pub config: Config,
    /// Ordered config layers and the mutable operational key/value tree.
    pub config_walk: std::sync::Mutex<ConfigWalk>,
    /// Authenticated user-session helper used by system mode for OS keyring
    /// access. Per-user daemons leave this unset and use the local keyring.
    credential_broker: std::sync::RwLock<Option<Arc<crate::credential_broker::BrokerClient>>>,
    credential_broker_required: bool,
    /// The database handle.
    ///
    /// One handle for the process. Two would mean two databases, and anything
    /// written through one would be invisible to the other.
    pub store: Arc<Store>,
    /// The event bus every session publishes through.
    pub bus: Bus,
    /// The project this workspace belongs to.
    pub project: String,
    /// The tool registry every session reads.
    ///
    /// Edits land here and sessions hold the same handle, so a reload is seen
    /// without rebuilding anything a running step is holding.
    pub tools: Arc<ToolRegistry>,
    /// Mutable allowlist snapshot used to hide tools denied by the administrator
    /// from model discovery. Dispatch independently enforces the same ceiling.
    system_allowed_tools: Arc<std::sync::RwLock<Option<Vec<String>>>>,
    /// The session manager every front end drives.
    pub manager: SessionManager,
    /// The permissions the manager answers through.
    pub permissions: Arc<Permissions>,
    /// The live MCP connections.
    ///
    /// Behind a mutex rather than a plain field because a reload swaps it — and
    /// the connections it drops must stay alive until then, because the tools
    /// they exposed still need them to run.
    pub mcp: Arc<Mutex<Arc<McpRegistry>>>,
    /// The verified worker host also owns persistent sandboxed MCP services.
    #[cfg(target_os = "linux")]
    mcp_executor: Arc<crate::worker_executor::LinuxSandboxExecutor>,
    /// Skills discovered for this workspace.
    ///
    /// Behind a mutex for the same reason as `mcp`: `/reload` replaces the whole
    /// list, and the picker reads it from a synchronous key handler. The lock is
    /// held only to clone a `Vec` out, never across an await, so the picker
    /// always sees one coherent list rather than a set changing under it.
    pub skills: Arc<std::sync::Mutex<Vec<Skill>>>,
    /// User-defined commands, and what `/commands` lists.
    ///
    /// Same shape and same reason as `skills`: re-read on `/reload`, because a
    /// user who just wrote a command file should not have to restart to use it.
    pub commands: Arc<std::sync::Mutex<Vec<Command>>>,
    /// Interface preferences, resolved from the configuration once.
    pub settings: Settings,
    /// Settings values that were present but not understood.
    ///
    /// Surfaced rather than swallowed: a `"sidebar": "narrow"` that silently
    /// became `"auto"` would leave the user hunting for a setting that reads as
    /// set and does nothing.
    pub settings_problems: Vec<String>,
}

/// Configuration and workspace metadata used by the terminal client.
///
/// This deliberately has no session manager, store, permission service, tool
/// registry, provider registry, or MCP connection. Those belong to the daemon;
/// the UI talks to it through [`crate::daemon`] RPCs.
pub struct UiRuntime {
    pub cwd: PathBuf,
    pub identity: Arc<neurust::Identity>,
    pub config_walk: std::sync::Mutex<ConfigWalk>,
    settings: std::sync::RwLock<Settings>,
    pub settings_problems: Vec<String>,
    skills: std::sync::RwLock<Vec<Skill>>,
    commands: std::sync::RwLock<Vec<Command>>,
}

impl UiRuntime {
    /// Builds a UI-only workspace view from the daemon's redacted config.
    ///
    /// # Errors
    ///
    /// Returns an error if the daemon cannot provide configuration or local
    /// workspace metadata cannot be read.
    pub async fn new(cwd: PathBuf) -> Result<Self, String> {
        let identity = Arc::new(crate::identity::identity());
        let snapshot = crate::daemon::workspace_config_snapshot(&cwd).await?;
        let mut config_walk = ConfigWalk::load_client(&identity, &cwd)?;
        config_walk.merge_daemon_system_layer(&snapshot, &identity)?;
        config_walk.redact_for_presentation()?;
        let config = config_walk.structured.clone();
        let (settings, settings_problems) = Settings::from_config(&config);
        let skills = discover_skills(&cwd, &cwd, &identity);
        let commands = discover_commands(&cwd, &cwd, &identity);
        Ok(Self {
            cwd,
            identity,
            config_walk: std::sync::Mutex::new(config_walk),
            settings: std::sync::RwLock::new(settings),
            settings_problems,
            skills: std::sync::RwLock::new(skills),
            commands: std::sync::RwLock::new(commands),
        })
    }

    #[must_use]
    pub fn skills(&self) -> Vec<Skill> {
        self.skills.read().unwrap_or_else(|error| error.into_inner()).clone()
    }

    #[must_use]
    pub fn commands(&self) -> Vec<Command> {
        self.commands.read().unwrap_or_else(|error| error.into_inner()).clone()
    }

    #[must_use]
    pub fn settings(&self) -> Settings {
        self.settings.read().unwrap_or_else(|error| error.into_inner()).clone()
    }

    /// Returns the latest configuration snapshot received from the daemon.
    ///
    /// # Errors
    ///
    /// Returns an error if the UI config snapshot lock is unavailable.
    pub fn config(&self) -> Result<Config, String> {
        self.config_walk
            .lock()
            .map(|walk| walk.structured.clone())
            .map_err(|_| "workspace config is unavailable".to_string())
    }

    /// Refreshes the client view after the daemon reloads workspace state.
    ///
    /// # Errors
    ///
    /// Returns an error if the daemon snapshot or local metadata cannot be read.
    pub async fn refresh(&self) -> Result<Settings, String> {
        let snapshot = crate::daemon::workspace_config_snapshot(&self.cwd).await?;
        let mut walk = ConfigWalk::load_client(&self.identity, &self.cwd)?;
        walk.merge_daemon_system_layer(&snapshot, &self.identity)?;
        walk.redact_for_presentation()?;
        let config = walk.structured.clone();
        let settings = Settings::from_config(&config).0;
        let skills = discover_skills(&self.cwd, &self.cwd, &self.identity);
        let commands = discover_commands(&self.cwd, &self.cwd, &self.identity);
        *self.config_walk.lock().map_err(|_| "workspace config is unavailable".to_string())? = walk;
        *self.skills.write().map_err(|_| "workspace skills are unavailable".to_string())? = skills;
        *self.commands.write().map_err(|_| "workspace commands are unavailable".to_string())? =
            commands;
        *self.settings.write().map_err(|_| "UI settings are unavailable".to_string())? =
            settings.clone();
        Ok(settings)
    }
}

impl Runtime {
    /// Loads configuration, opens the on-disk database, and connects to any
    /// configured MCP servers.
    ///
    /// Configuration errors are fatal rather than silently defaulted: running
    /// with a different ruleset than the user wrote is worse than not starting.
    /// A server that will not start is *not* fatal — but it is reported, so a
    /// capability the model can see is never one that quietly does nothing.
    ///
    /// # Errors
    ///
    /// Returns a message naming the problem if the configuration cannot be
    /// read, the database cannot be opened, or the workspace cannot be
    /// resolved to a project.
    pub async fn new(cwd: PathBuf, front_end: FrontEnd) -> Result<Self, String> {
        let identity = Arc::new(crate::identity::identity());
        let config =
            Config::load_with_system_dir(&identity, &cwd, &crate::paths::system_config_dir())?;
        let store =
            Arc::new(Store::open(&identity.paths().database).map_err(|err| err.to_string())?);
        Self::with_config(cwd, config, store, front_end, identity, None, None, true).await
    }

    /// Builds a runtime over an existing store, so tests can inject one.
    ///
    /// # Errors
    ///
    /// Returns a message naming the problem if the configuration cannot be read
    /// or the workspace cannot be resolved to a project.
    pub async fn with_store(
        cwd: PathBuf,
        store: Store,
        front_end: FrontEnd,
    ) -> Result<Self, String> {
        let identity = Arc::new(crate::identity::identity());
        let config =
            Config::load_with_system_dir(&identity, &cwd, &crate::paths::system_config_dir())?;
        Self::with_config(cwd, config, Arc::new(store), front_end, identity, None, None, true).await
    }

    /// Builds a workspace runtime over the daemon's shared per-user store.
    ///
    /// A daemon uses one store actor for every opened workspace, while each
    /// runtime gets its own event bus unless the daemon supplies a shared one.
    /// The shared-bus constructor should be used when several policies can run
    /// sessions in one workspace.
    ///
    /// # Errors
    ///
    /// Returns a message naming the problem if the configuration cannot be read
    /// or the workspace cannot be resolved to a project.
    pub async fn with_shared_store(
        cwd: PathBuf,
        store: Arc<Store>,
        front_end: FrontEnd,
    ) -> Result<Self, String> {
        let identity = Arc::new(crate::identity::identity());
        let config =
            Config::load_with_system_dir(&identity, &cwd, &crate::paths::system_config_dir())?;
        Self::with_config(cwd, config, store, front_end, identity, None, None, true).await
    }

    /// Builds a daemon workspace runtime using the daemon's workspace event bus.
    ///
    /// Runtimes may have different front-end policies, but events for a
    /// workspace must share one live bus so an attached client can observe a
    /// turn regardless of the policy runtime that started it.
    pub async fn with_shared_store_and_bus(
        cwd: PathBuf,
        store: Arc<Store>,
        bus: Bus,
        front_end: FrontEnd,
    ) -> Result<Self, String> {
        Self::with_shared_store_and_bus_with_identity(
            cwd,
            store,
            bus,
            front_end,
            Arc::new(crate::identity::identity()),
            None,
        )
        .await
    }

    /// Builds a daemon workspace runtime under the authenticated user's identity.
    pub async fn with_shared_store_and_bus_with_identity(
        cwd: PathBuf,
        store: Arc<Store>,
        bus: Bus,
        front_end: FrontEnd,
        identity: Arc<neurust::Identity>,
        tool_access: Option<neurust::permission::ToolAccessPolicy>,
    ) -> Result<Self, String> {
        let config =
            Config::load_with_system_dir(&identity, &cwd, &crate::paths::system_config_dir())?;
        Self::with_config(cwd, config, store, front_end, identity, Some(bus), tool_access, true)
            .await
    }

    /// Builds a daemon workspace runtime from a validated client-owned config
    /// snapshot while loading administrator security policy in the daemon.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn with_shared_store_and_bus_with_client_snapshot(
        cwd: PathBuf,
        store: Arc<Store>,
        bus: Bus,
        front_end: FrontEnd,
        identity: Arc<neurust::Identity>,
        tool_access: Option<neurust::permission::ToolAccessPolicy>,
        snapshot: crate::config_model::ConfigSnapshot,
        credential_broker: Option<Arc<crate::credential_broker::BrokerClient>>,
    ) -> Result<Self, String> {
        let config_walk =
            crate::config_model::ConfigWalk::from_client_snapshot(snapshot, &identity, &cwd)?;
        let config = config_walk.structured.clone();
        Self::with_config_and_walk(
            cwd,
            config,
            config_walk,
            store,
            front_end,
            identity,
            Some(bus),
            tool_access,
            true,
            credential_broker,
            true,
        )
        .await
    }

    /// Builds a workspace runtime with a tool/resource allowlist for unattended work.
    pub async fn with_shared_store_and_bus_with_tool_access(
        cwd: PathBuf,
        store: Arc<Store>,
        bus: Bus,
        front_end: FrontEnd,
        tool_access: Option<neurust::permission::ToolAccessPolicy>,
    ) -> Result<Self, String> {
        Self::with_shared_store_and_bus_with_identity(
            cwd,
            store,
            bus,
            front_end,
            Arc::new(crate::identity::identity()),
            tool_access,
        )
        .await
    }

    /// The wiring, given everything it needs.
    // Keep the construction dependencies explicit at this internal seam; a
    // builder object would only move these same workspace choices elsewhere.
    #[allow(clippy::too_many_arguments)]
    async fn with_config(
        cwd: PathBuf,
        config: Config,
        store: Arc<Store>,
        front_end: FrontEnd,
        identity: Arc<neurust::Identity>,
        bus: Option<Bus>,
        tool_access: Option<neurust::permission::ToolAccessPolicy>,
        connect_mcp: bool,
    ) -> Result<Self, String> {
        let config_walk = ConfigWalk::from_config(&config, &identity, &cwd)?;
        Self::with_config_and_walk(
            cwd,
            config,
            config_walk,
            store,
            front_end,
            identity,
            bus,
            tool_access,
            connect_mcp,
            None,
            false,
        )
        .await
    }

    // `config_walk` is split out because reload already has a validated walk.
    #[allow(clippy::too_many_arguments)]
    async fn with_config_and_walk(
        cwd: PathBuf,
        mut config: Config,
        config_walk: ConfigWalk,
        store: Arc<Store>,
        front_end: FrontEnd,
        identity: Arc<neurust::Identity>,
        bus: Option<Bus>,
        tool_access: Option<neurust::permission::ToolAccessPolicy>,
        connect_mcp: bool,
        credential_broker: Option<Arc<crate::credential_broker::BrokerClient>>,
        credential_broker_required: bool,
    ) -> Result<Self, String> {
        crate::agent_profiles::install_defaults(&mut config, &identity);
        for server in config.mcp.values_mut() {
            if let Some(maximum) = config_walk.system_security_policy.max_memory_bytes {
                let configured =
                    server.memory_bytes.unwrap_or(neurust::config::DEFAULT_MCP_MEMORY_BYTES);
                server.memory_bytes = Some(configured.min(maximum));
            }
            if let Some(maximum) = config_walk.system_security_policy.max_process_count {
                let configured =
                    server.process_count.unwrap_or(neurust::config::DEFAULT_MCP_PROCESS_COUNT);
                server.process_count = Some(configured.min(maximum));
            }
        }
        let (settings, settings_problems) = Settings::from_config(&config);
        for problem in &settings_problems {
            tracing::warn!(target: "picogent::settings", "{problem}");
        }

        // The engine's handle over the store: four ports, one database.
        let storage = neurust_store::ports::storage(&store);
        // One log behind the bus, so a durable fact is recorded before it is
        // broadcast.
        let bus = bus.unwrap_or_else(|| Bus::with_log(4096, storage.log().clone()));
        let project_path = project_path_key(&cwd)?;
        let project = store.ensure_project(&project_path).map_err(|err| err.to_string())?;

        let consent =
            Arc::new(ConsentGate::new(Some(storage.state().clone()), config.websearch.consent));
        // Built from the configuration, so `websearch`, `sandbox`, `shell`,
        // `tools` and `formatter` are the user's settings rather than the
        // defaults. The terminal interface used to build the default set and
        // ignore all five.
        let tools =
            Arc::new(neurust_tools::from_config_with_consent(&config, Some(consent), &identity));
        let system_allowed_tools = Arc::new(std::sync::RwLock::new(
            config_walk.system_security_policy.allowed_tools.clone(),
        ));
        // The Linux executor owns the verified container route. Other hosts
        // keep the configuration parsed but must not advertise it.
        #[cfg(not(target_os = "linux"))]
        tools.register(ToolEdit::Remove("sandbox"));
        #[cfg(not(target_os = "linux"))]
        tracing::warn!(
            target: "picogent::sandbox",
            "container-backed sandbox tool is unavailable without the verified Linux runtime route"
        );

        #[cfg(target_os = "linux")]
        let sandbox_executor = Arc::new(crate::worker_executor::LinuxSandboxExecutor::new());
        #[cfg(target_os = "freebsd")]
        let sandbox_executor = Arc::new(crate::freebsd_worker::CapsicumExecutor);
        #[cfg(target_os = "openbsd")]
        let sandbox_executor = Arc::new(crate::openbsd_worker::OpenBsdExecutor);
        #[cfg(windows)]
        let sandbox_executor = Arc::new(crate::windows_executor::WindowsSandboxExecutor::new());

        let mcp_registry = if connect_mcp {
            #[cfg(target_os = "linux")]
            {
                let executor = Arc::clone(&sandbox_executor);
                let workspace = cwd.clone();
                let system_ceiling = config_walk.system_security_policy.clone();
                McpRegistry::connect_all_with_transport_factory(
                    &config.mcp,
                    &identity,
                    move |config, timeout| {
                        mcp_transport_factory(
                            config,
                            timeout,
                            Arc::clone(&executor),
                            workspace.clone(),
                            false,
                            system_ceiling.clone(),
                        )
                    },
                )
                .await
            }
            #[cfg(not(target_os = "linux"))]
            McpRegistry::connect_all_with_transport_factory(
                &config.mcp,
                &identity,
                unavailable_mcp_transport_factory,
            )
            .await
        } else {
            McpRegistry::new()
        };
        let mcp = Arc::new(Mutex::new(Arc::new(mcp_registry)));
        let skills = Arc::new(std::sync::Mutex::new(discover_skills(&cwd, &cwd, &identity)));
        let commands = Arc::new(std::sync::Mutex::new(discover_commands(&cwd, &cwd, &identity)));
        {
            let registry = mcp.lock().await.clone();
            let skills = skills.lock().unwrap_or_else(|err| err.into_inner()).clone();
            register_mcp_tools(&tools, &registry, &skills);
        }

        let permissions = Arc::new(Permissions::new_with_tool_access(
            &config,
            &project,
            &cwd.to_string_lossy(),
            front_end.mode(),
            bus.clone(),
            storage.state().clone(),
            tool_access,
        ));
        permissions.set_system_tool_ceiling(config_walk.system_security_policy.neurust_ceiling());
        let filter_state = Arc::clone(&system_allowed_tools);
        tools.register(ToolEdit::Apply(Arc::new(move |set| {
            let allowed =
                filter_state.read().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
            apply_system_tool_filter(set, allowed.as_deref());
        })));

        let providers = provider_registry(
            &config,
            &config_walk,
            &cwd,
            &identity,
            credential_broker.clone(),
            credential_broker_required,
        )
        .await?;
        let manager = SessionManager::new(
            Arc::new(config.clone()),
            Arc::clone(&storage),
            bus.clone(),
            providers,
            Arc::clone(&tools),
            Arc::clone(&permissions),
            cwd.clone(),
            cwd.clone(),
            Arc::clone(&identity),
        );
        #[cfg(any(unix, windows))]
        let manager = {
            let workspace_fs =
                neurust_tools::tool::open_read_only_workspace_fs(&cwd).map_err(|error| {
                    format!("cannot open the project instruction capability: {error}")
                })?;
            manager.with_instruction_workspace_fs(workspace_fs)
        };
        #[cfg(target_os = "linux")]
        let manager = manager
            .with_tool_executor(sandbox_executor.clone())
            .with_repo_state_provider(sandbox_executor.clone());
        #[cfg(target_os = "freebsd")]
        let manager = manager
            .with_tool_executor(sandbox_executor)
            .with_repo_state_provider(Arc::new(neurust::vcs::UnavailableRepoStateProvider));
        #[cfg(target_os = "openbsd")]
        let manager = manager
            .with_tool_executor(sandbox_executor)
            .with_repo_state_provider(Arc::new(neurust::vcs::UnavailableRepoStateProvider));
        #[cfg(windows)]
        let manager = manager
            .with_tool_executor(sandbox_executor)
            .with_repo_state_provider(Arc::new(neurust::vcs::UnavailableRepoStateProvider));
        #[cfg(all(
            not(target_os = "linux"),
            not(target_os = "freebsd"),
            not(target_os = "openbsd"),
            not(windows)
        ))]
        let manager = manager
            .with_tool_executor(Arc::new(UnsupportedSandboxExecutor))
            .with_repo_state_provider(Arc::new(neurust::vcs::UnavailableRepoStateProvider));
        // The channel starts unanswerable and every front end has to say it can
        // take questions, because the failure for forgetting is a headless run
        // parked on a prompt nobody will ever read.
        if front_end.answerable() {
            manager.interaction.set_answerable(true);
        }

        Ok(Runtime {
            cwd,
            identity,
            config,
            config_walk: std::sync::Mutex::new(config_walk),
            credential_broker: std::sync::RwLock::new(credential_broker),
            credential_broker_required,
            store,
            bus,
            project,
            tools,
            system_allowed_tools,
            manager,
            permissions,
            mcp,
            #[cfg(target_os = "linux")]
            mcp_executor: sandbox_executor,
            skills,
            commands,
            settings,
            settings_problems,
        })
    }

    /// The id of the project this workspace belongs to.
    ///
    /// # Errors
    ///
    /// Returns a message naming the problem if the project cannot be resolved.
    pub fn project_id(&self) -> Result<String, String> {
        Ok(self.project.clone())
    }

    /// A snapshot of the skills discovered for this workspace.
    #[must_use]
    pub fn skills(&self) -> Vec<Skill> {
        self.skills.lock().unwrap_or_else(|err| err.into_inner()).clone()
    }

    /// A snapshot of the user-defined commands for this workspace.
    #[must_use]
    pub fn commands(&self) -> Vec<Command> {
        self.commands.lock().unwrap_or_else(|err| err.into_inner()).clone()
    }

    /// Recent sessions of this project, newest first.
    #[must_use]
    pub fn sessions(&self, limit: usize) -> Vec<neurust_store::Session> {
        self.store.sessions(&self.project, limit).unwrap_or_default()
    }

    /// Reopens sessions whose execution was cut off by a crash or shutdown.
    ///
    /// Run once per process before anything can start a turn. Recovery is
    /// honest about its limits: it resolves the indeterminate state and reopens
    /// the session, but it does not replay the interrupted model call, because
    /// that request was never recorded.
    ///
    /// # Errors
    ///
    /// Returns a message naming the problem if the store could not be read.
    pub async fn recover(&self) -> Result<Vec<Recovery>, String> {
        self.manager.recover_project(&self.project).await.map_err(|err| err.to_string())
    }

    /// Execute one checkpoint operation in the verified worker sandbox.
    pub async fn checkpoint(
        &self,
        operation: crate::checkpoints::Operation,
    ) -> Result<serde_json::Value, String> {
        #[cfg(target_os = "linux")]
        {
            self.mcp_executor.run_checkpoint(&self.cwd, operation).await
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = operation;
            Err("checkpoint operations require the verified Linux worker sandbox".to_owned())
        }
    }

    /// Stop any container calls still owned by this workspace runtime.
    pub(crate) async fn shutdown_sandbox_services(&self) -> Result<(), String> {
        #[cfg(target_os = "linux")]
        {
            self.mcp_executor.shutdown_containers().await
        }
        #[cfg(not(target_os = "linux"))]
        {
            Ok(())
        }
    }

    /// Re-reads config and reconnects MCP servers, applying the result as
    /// registry edits.
    ///
    /// Without this, an MCP server that failed to start stays broken for the
    /// whole process, and editing config means restarting. The registry is
    /// append-only, so a reload *adds* edits rather than rebuilding anything a
    /// running step might be holding.
    ///
    /// Returns what changed, because a caller that cannot see the effect of a
    /// reload cannot tell it from one that did nothing.
    ///
    /// # Errors
    ///
    /// Returns a message naming the problem if the configuration cannot be read.
    pub async fn reload(&self) -> Result<ReloadReport, String> {
        let config = Config::load_with_system_dir(
            &self.identity,
            &self.cwd,
            &crate::paths::system_config_dir(),
        )
        .map_err(|err| err.to_string())?;
        self.apply_reload(&config, discover_skills(&self.cwd, &self.cwd, &self.identity)).await
    }

    /// Activates a client-provided effective config snapshot for future turns.
    pub(crate) async fn reload_with_client_snapshot(
        &self,
        snapshot: crate::config_model::ConfigSnapshot,
        credential_broker: Option<Arc<crate::credential_broker::BrokerClient>>,
    ) -> Result<ReloadReport, String> {
        let config_walk = crate::config_model::ConfigWalk::from_client_snapshot(
            snapshot,
            &self.identity,
            &self.cwd,
        )?;
        *self
            .credential_broker
            .write()
            .map_err(|_| "credential broker state is unavailable".to_string())? = credential_broker;
        let config = config_walk.structured.clone();
        self.apply_reload_with_walk(
            &config,
            discover_skills(&self.cwd, &self.cwd, &self.identity),
            config_walk,
        )
        .await
    }

    pub(crate) fn set_credential_broker(
        &self,
        broker: Option<Arc<crate::credential_broker::BrokerClient>>,
    ) -> Result<(), String> {
        *self
            .credential_broker
            .write()
            .map_err(|_| "credential broker state is unavailable".to_string())? = broker;
        Ok(())
    }

    /// The reload itself, with discovery passed in rather than done here, so a
    /// test can drive it without a config on disk.
    async fn apply_reload(
        &self,
        config: &Config,
        skills: Vec<Skill>,
    ) -> Result<ReloadReport, String> {
        let config_walk = ConfigWalk::from_config(config, &self.identity, &self.cwd)?;
        self.apply_reload_with_walk(config, skills, config_walk).await
    }

    async fn apply_reload_with_walk(
        &self,
        config: &Config,
        skills: Vec<Skill>,
        config_walk: ConfigWalk,
    ) -> Result<ReloadReport, String> {
        let mut config = config.clone();
        crate::agent_profiles::install_defaults(&mut config, &self.identity);
        for server in config.mcp.values_mut() {
            if let Some(maximum) = config_walk.system_security_policy.max_memory_bytes {
                let configured =
                    server.memory_bytes.unwrap_or(neurust::config::DEFAULT_MCP_MEMORY_BYTES);
                server.memory_bytes = Some(configured.min(maximum));
            }
            if let Some(maximum) = config_walk.system_security_policy.max_process_count {
                let configured =
                    server.process_count.unwrap_or(neurust::config::DEFAULT_MCP_PROCESS_COUNT);
                server.process_count = Some(configured.min(maximum));
            }
        }
        let broker = self
            .credential_broker
            .read()
            .map_err(|_| "credential broker state is unavailable".to_string())?
            .clone();
        let providers = provider_registry(
            &config,
            &config_walk,
            &self.cwd,
            &self.identity,
            broker.clone(),
            self.credential_broker_required,
        )
        .await?;
        let before = neurust::registry::tool_names(&self.tools.scope());

        #[cfg(target_os = "linux")]
        let reconnected = {
            let executor = Arc::clone(&self.mcp_executor);
            let workspace = self.cwd.clone();
            let system_ceiling = config_walk.system_security_policy.clone();
            McpRegistry::connect_all_with_transport_factory(
                &config.mcp,
                &self.identity,
                move |config, timeout| {
                    mcp_transport_factory(
                        config,
                        timeout,
                        Arc::clone(&executor),
                        workspace.clone(),
                        true,
                        system_ceiling.clone(),
                    )
                },
            )
            .await
        };
        #[cfg(not(target_os = "linux"))]
        let reconnected = McpRegistry::connect_all_with_transport_factory(
            &config.mcp,
            &self.identity,
            unavailable_mcp_transport_factory,
        )
        .await;
        let mut report = ReloadReport {
            reconnected: reconnected.server_names(),
            failed: reconnected
                .failures()
                .iter()
                .map(|failure| (failure.server.clone(), failure.reason.clone()))
                .collect(),
            ..Default::default()
        };
        let replacement_tools = reconnected.tools().to_vec();
        self.tools.register(ToolEdit::Apply(Arc::new(move |set| {
            replace_mcp_tools(set, &replacement_tools);
        })));
        *self.skills.lock().unwrap_or_else(|err| err.into_inner()) = skills;
        *self.commands.lock().unwrap_or_else(|err| err.into_inner()) =
            discover_commands(&self.cwd, &self.cwd, &self.identity);
        let skills = self.skills.lock().unwrap_or_else(|err| err.into_inner()).clone();
        register_skill_tool(&self.tools, &skills);

        *self.system_allowed_tools.write().unwrap_or_else(std::sync::PoisonError::into_inner) =
            config_walk.system_security_policy.allowed_tools.clone();

        // The previous connections are replaced, not kept: their tools have been
        // removed from the registry and would otherwise be unreachable ghosts
        // still holding child processes open.
        let stale = {
            let mut slot = self.mcp.lock().await;
            std::mem::replace(&mut *slot, Arc::new(reconnected))
        };
        tokio::spawn(async move { stale.shutdown().await });

        let after = neurust::registry::tool_names(&self.tools.scope());
        report.removed = before.iter().filter(|name| !after.contains(name)).cloned().collect();
        report.tools = after;
        self.permissions
            .set_system_tool_ceiling(config_walk.system_security_policy.neurust_ceiling());
        *self.config_walk.lock().map_err(|_| "workspace config is unavailable".to_string())? =
            config_walk;
        self.manager.reload_configuration(Arc::new(config), providers);
        Ok(report)
    }

    /// Servers that could not be reached, as one line each.
    #[must_use]
    pub async fn mcp_failures(&self) -> Vec<String> {
        let registry = self.mcp.lock().await.clone();
        registry.failures().iter().map(|failure| failure.to_string()).collect()
    }

    /// The model a run will use, for display purposes.
    ///
    /// The explicit choice first, then the configured default, then whatever the
    /// configured providers imply. Nothing configured at all is said plainly,
    /// because a run that cannot name its model is a run the user has to guess
    /// about.
    #[must_use]
    pub fn describe_model(&self, model: Option<&str>) -> String {
        model
            .map(str::to_string)
            .or_else(|| self.config.model.clone())
            .or_else(|| {
                neurust::provider::registry::default_model_from_registry(
                    &self.config,
                    &self.manager.services_snapshot().providers_snapshot(),
                )
                .map(|model| model.to_string_ref())
            })
            .unwrap_or_else(|| {
                "none configured (set `model` or export a provider API key)".to_string()
            })
    }
}

fn apply_system_tool_filter(set: &mut neurust::registry::ToolSet, allowed: Option<&[String]>) {
    let Some(allowed) = allowed else { return };
    for name in set.names() {
        if !allowed.iter().any(|allowed| allowed == name) {
            set.remove(name);
        }
    }
}

fn replace_mcp_tools(
    set: &mut neurust::registry::ToolSet,
    replacement: &[Arc<dyn neurust::tool::Tool>],
) {
    set.remove_mcp();
    for tool in replacement {
        set.add(Arc::clone(tool));
    }
}

#[cfg(any(target_os = "linux", test))]
fn mcp_bootstrap_policy(
    destination: &neurust::tool::NetworkDestination,
    system_ceiling: &crate::security_policy::SystemSecurityPolicy,
) -> Result<neurust::permission::ToolAccessPolicy, String> {
    let admitted_destinations =
        system_ceiling.intersect_egress("mcp-bootstrap", std::slice::from_ref(destination));
    if admitted_destinations.is_empty() {
        return Err(format!(
            "system egress policy denies remote MCP bootstrap to {}:{}",
            destination.host, destination.port
        ));
    }
    Ok(neurust::permission::ToolAccessPolicy {
        egress: admitted_destinations
            .into_iter()
            .map(|destination| neurust::permission::EgressGrant {
                tool: "mcp-bootstrap".to_owned(),
                host: destination.host,
                ports: vec![destination.port],
            })
            .collect(),
        ..Default::default()
    })
}

#[cfg(target_os = "linux")]
fn mcp_transport_factory(
    config: neurust::config::McpServerConfig,
    timeout: std::time::Duration,
    executor: Arc<crate::worker_executor::LinuxSandboxExecutor>,
    workspace: PathBuf,
    bootstrap_allowed: bool,
    system_ceiling: crate::security_policy::SystemSecurityPolicy,
) -> Result<neurust::mcp::transport::TransportFuture, String> {
    if let Some(url) = config.server_url.as_deref() {
        if !bootstrap_allowed {
            return Err(
                "remote MCP bootstrap waits for an explicit workspace config reload".to_owned()
            );
        }
        let destination = neurust::mcp::transport::http_destination(url)?;
        let policy = mcp_bootstrap_policy(&destination, &system_ceiling)?;
        return Ok(Box::pin(async move {
            let bootstrap =
                crate::egress_broker::admit(&policy, "mcp-bootstrap", &destination).await?;
            neurust::mcp::transport::transport_for_http_with_egress(
                &config,
                timeout,
                bootstrap.addresses,
                Arc::new(PicogentMcpEgressAuthorizer),
            )?
            .await
        }));
    }
    if config.command.is_some() {
        return Ok(Box::pin(async move {
            executor.start_mcp_transport(config, &workspace, timeout).await
        }));
    }
    neurust::mcp::transport::transport_for(&config, timeout)
}

#[cfg(all(test, target_os = "linux"))]
mod remote_mcp_bootstrap_tests {
    use super::*;

    #[test]
    fn remote_mcp_bootstrap_requires_explicit_workspace_reload() {
        let config = neurust::config::McpServerConfig {
            server_url: Some("https://mcp.example.test/mcp".into()),
            ..Default::default()
        };
        let denied = mcp_transport_factory(
            config.clone(),
            std::time::Duration::from_secs(5),
            Arc::new(crate::worker_executor::LinuxSandboxExecutor::new()),
            PathBuf::from("/workspace"),
            false,
            crate::security_policy::SystemSecurityPolicy::default(),
        );
        assert!(denied.err().unwrap().contains("explicit workspace config reload"));

        let admitted = mcp_transport_factory(
            config,
            std::time::Duration::from_secs(5),
            Arc::new(crate::worker_executor::LinuxSandboxExecutor::new()),
            PathBuf::from("/workspace"),
            true,
            crate::security_policy::SystemSecurityPolicy::default(),
        );
        assert!(admitted.is_ok(), "reload-authorized bootstrap must create a transport future");
    }
}

#[cfg(not(target_os = "linux"))]
fn unavailable_mcp_transport_factory(
    _config: neurust::config::McpServerConfig,
    _timeout: std::time::Duration,
) -> Result<neurust::mcp::transport::TransportFuture, String> {
    Err("MCP servers are unavailable because this platform has no verified MCP worker transport"
        .to_owned())
}

#[cfg(target_os = "linux")]
struct PicogentMcpEgressAuthorizer;

#[cfg(target_os = "linux")]
impl neurust::mcp::transport::HttpEgressAuthorizer for PicogentMcpEgressAuthorizer {
    fn authorize<'a>(
        &'a self,
        context: &'a neurust::mcp::transport::CallContext,
        destination: &'a neurust::tool::NetworkDestination,
    ) -> futures_util::future::BoxFuture<'a, Result<Vec<std::net::SocketAddr>, String>> {
        Box::pin(async move {
            let admitted =
                crate::egress_broker::admit(&context.egress_policy, &context.tool, destination)
                    .await?;
            Ok(admitted.addresses)
        })
    }
}

#[cfg(all(
    not(target_os = "linux"),
    not(target_os = "freebsd"),
    not(target_os = "openbsd"),
    not(windows)
))]
struct UnsupportedSandboxExecutor;

#[cfg(all(
    not(target_os = "linux"),
    not(target_os = "freebsd"),
    not(target_os = "openbsd"),
    not(windows)
))]
impl ToolExecutor for UnsupportedSandboxExecutor {
    fn execute<'a>(
        &'a self,
        tool: Arc<dyn Tool>,
        context: &'a ToolContext,
        input: Value,
        _capabilities: ToolExecutionCapabilities,
    ) -> BoxFuture<'a, neurust::Result<ToolOutput>> {
        Box::pin(async move {
            match execution_route(tool.as_ref(), &input) {
                ToolExecutionRoute::DaemonService => {
                    return tool.execute_with_capabilities(context, input, _capabilities).await;
                }
                ToolExecutionRoute::Worker | ToolExecutionRoute::Reject => {}
                ToolExecutionRoute::ContainerService => {
                    return Err(Error::tool(
                        tool.name(),
                        "the verified container runtime service is unavailable on this platform",
                    ));
                }
            }
            Err(Error::tool(tool.name(), "verified worker sandbox is unavailable on this platform"))
        })
    }
}

/// Registers every tool a connected MCP server offers, and the `skill` tool if
/// this workspace has any skills.
///
/// Not a constructor argument: tools arrive after startup, and a later reload
/// must be able to add and remove them without a new registry.
fn register_mcp_tools(tools: &ToolRegistry, mcp: &McpRegistry, skills: &[Skill]) {
    for tool in mcp.tools() {
        tools.register(ToolEdit::add(tool));
    }
    register_skill_tool(tools, skills);
}

/// Registers the `skill` tool, if this workspace has any skills.
///
/// An edit rather than a built-in, because the set is per-workspace and changes
/// under `/reload`. `ToolEdit::Add` replaces a tool of the same name in place,
/// so re-registering refreshes the list rather than stacking copies that shadow
/// each other.
///
/// Removed first either way: a workspace whose skills were all deleted must stop
/// advertising the tool, and adding nothing over a stale `skill` entry would
/// leave the previous list callable.
fn register_skill_tool(tools: &ToolRegistry, skills: &[Skill]) {
    tools.register(ToolEdit::Remove("skill"));
    if !skills.is_empty() {
        tools.register(ToolEdit::Add(Arc::new(neurust_tools::tool::skill::SkillTool::new(
            skills.to_vec(),
        ))));
    }
}

async fn resolve_credentials(
    config: Config,
    backend: crate::credential_store::Backend,
    config_walk: &ConfigWalk,
    workspace: &std::path::Path,
    broker: Option<&crate::credential_broker::BrokerClient>,
    broker_required: bool,
) -> Result<Config, String> {
    if backend == crate::credential_store::Backend::Config {
        return Ok(config);
    }
    if let Some(broker) = broker {
        crate::credential_store::resolve_provider_secrets_with_broker(
            config,
            backend,
            config_walk,
            workspace,
            broker,
        )
        .await
    } else if broker_required {
        Err("per-user credential broker is unavailable; OS keyring access is denied".into())
    } else {
        crate::credential_store::resolve_provider_secrets(config, backend, config_walk, workspace)
    }
}

async fn provider_registry(
    config: &Config,
    config_walk: &ConfigWalk,
    workspace: &Path,
    identity: &neurust::Identity,
    broker: Option<Arc<crate::credential_broker::BrokerClient>>,
    broker_required: bool,
) -> Result<Arc<Registry>, String> {
    let backend = config_walk.credential_backend;
    let available_config = resolve_credentials(
        config.clone(),
        backend,
        config_walk,
        workspace,
        broker.as_deref(),
        broker_required,
    )
    .await?;

    let resolver: Option<neurust::provider::CredentialResolver> =
        (backend == crate::credential_store::Backend::Keyring).then(|| {
            let source_config = config.clone();
            let source_walk = config_walk.clone();
            let source_workspace = workspace.to_path_buf();
            let source_broker = broker.clone();
            Arc::new(
                move |provider_id: String| -> futures_util::future::BoxFuture<
                    'static,
                    neurust::error::Result<neurust::provider::ProviderCredentials>,
                > {
                    let config = source_config.clone();
                    let config_walk = source_walk.clone();
                    let workspace = source_workspace.clone();
                    let broker = source_broker.clone();
                    Box::pin(async move {
                        let mut config = config;
                        config.provider.retain(|id, _| id == &provider_id);
                        let resolved = resolve_credentials(
                            config,
                            crate::credential_store::Backend::Keyring,
                            &config_walk,
                            &workspace,
                            broker.as_deref(),
                            broker_required,
                        )
                        .await
                        .map_err(|error| neurust::Error::provider(provider_id.clone(), error))?;
                        let provider = resolved.provider(&provider_id).ok_or_else(|| {
                            neurust::Error::provider(
                                provider_id.clone(),
                                "provider credential configuration disappeared",
                            )
                        })?;
                        Ok(neurust::provider::ProviderCredentials {
                            api_key: provider.key(),
                            headers: provider.headers(),
                        })
                    })
                },
            ) as neurust::provider::CredentialResolver
        });

    Ok(Arc::new(Registry::build_with_credential_resolver(
        &available_config,
        Catalog::bundled(),
        identity,
        resolver,
    )))
}

#[cfg(test)]
mod system_tool_filter_tests {
    use super::{apply_system_tool_filter, replace_mcp_tools};
    use futures_util::future::BoxFuture;
    use neurust::tool::{Tool, ToolContext, ToolOutput};
    use serde_json::{Value, json};
    use std::sync::Arc;

    struct NamedTool(&'static str);

    impl Tool for NamedTool {
        fn name(&self) -> &'static str {
            self.0
        }

        fn description(&self) -> &'static str {
            "registry test tool"
        }

        fn schema(&self) -> Value {
            json!({"type": "object"})
        }

        fn execute<'a>(
            &'a self,
            _context: &'a ToolContext,
            _input: Value,
        ) -> BoxFuture<'a, neurust::error::Result<ToolOutput>> {
            Box::pin(async { Ok(ToolOutput::default()) })
        }
    }

    #[test]
    fn mcp_tool_replacement_keeps_builtin_tools_and_replaces_the_old_set() {
        let registry = neurust_tools::toolbox::builtin();
        let mut set = registry.scope();
        set.add(Arc::new(NamedTool("mcp__old__search")));
        let replacement: Vec<Arc<dyn Tool>> = vec![Arc::new(NamedTool("mcp__new__search"))];

        replace_mcp_tools(&mut set, &replacement);

        let names = set.names();
        assert!(names.contains(&"read"));
        assert!(!names.contains(&"mcp__old__search"));
        assert!(names.contains(&"mcp__new__search"));
    }

    #[test]
    fn administrator_allowlist_filters_tools_from_discovery() {
        let registry = neurust_tools::toolbox::builtin();
        let mut tools = registry.scope();
        let allowed = vec!["read".to_owned()];

        apply_system_tool_filter(&mut tools, Some(&allowed));

        let names = tools.names();
        assert!(names.contains(&"read"));
        assert!(!names.contains(&"shell"));
    }

    #[test]
    fn absent_administrator_allowlist_keeps_existing_tools() {
        let registry = neurust_tools::toolbox::builtin();
        let mut tools = registry.scope();
        let before = tools.names();

        apply_system_tool_filter(&mut tools, None);

        assert_eq!(tools.names(), before);
    }
}

#[cfg(all(test, not(target_os = "linux")))]
mod unavailable_mcp_transport_tests {
    use super::unavailable_mcp_transport_factory;
    use neurust::config::McpServerConfig;
    use neurust::mcp::McpRegistry;
    use std::collections::HashMap;

    #[tokio::test]
    async fn configured_servers_are_reported_without_starting_processes() {
        let config = HashMap::from([(
            "fixture".to_owned(),
            McpServerConfig {
                command: Some(vec!["must-not-run".to_owned()]),
                ..Default::default()
            },
        )]);
        let registry = McpRegistry::connect_all_with_transport_factory(
            &config,
            &neurust::Identity::anonymous(),
            unavailable_mcp_transport_factory,
        )
        .await;

        assert_eq!(registry.server_count(), 0);
        assert!(registry.tools().is_empty());
        assert_eq!(registry.failures().len(), 1);
        assert!(registry.failures()[0].reason.contains("no verified MCP worker transport"));
    }
}

#[cfg(test)]
mod mcp_bootstrap_policy_tests {
    use super::mcp_bootstrap_policy;

    #[test]
    fn remote_mcp_bootstrap_intersects_the_system_egress_ceiling() {
        let destination =
            neurust::tool::NetworkDestination { host: "mcp.example.test".to_owned(), port: 443 };
        let ceiling = crate::security_policy::SystemSecurityPolicy::from_config(
            &toml::from_str("[security.egress]\n").expect("valid TOML"),
        )
        .expect("valid empty egress ceiling");

        let result = mcp_bootstrap_policy(&destination, &ceiling);

        assert!(result.err().unwrap().contains("system egress policy denies"));
    }

    #[test]
    fn remote_mcp_bootstrap_is_allowed_when_no_system_egress_ceiling_exists() {
        let destination =
            neurust::tool::NetworkDestination { host: "mcp.example.test".to_owned(), port: 443 };

        let policy = mcp_bootstrap_policy(
            &destination,
            &crate::security_policy::SystemSecurityPolicy::default(),
        )
        .expect("missing ceiling does not narrow user policy");

        assert_eq!(policy.egress.len(), 1);
        assert_eq!(policy.egress[0].tool, "mcp-bootstrap");
        assert_eq!(policy.egress[0].host, "mcp.example.test");
        assert_eq!(policy.egress[0].ports, vec![443]);
    }
}
