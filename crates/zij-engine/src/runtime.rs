//! Runtime wiring for daemon-owned workspaces and UI clients.
//!
//! [`Runtime`] is the agent runtime created and held by the daemon for each
//! workspace. It owns the store handle, event bus, tool registry, sessions,
//! permissions, and discovered agent assets. Frontend workspace state lives in
//! `zij-client` and communicates with the daemon through IPC.

#[cfg(all(
    not(target_os = "linux"),
    not(target_os = "freebsd"),
    not(target_os = "openbsd"),
    not(windows)
))]
use crate::worker_sandbox::{ToolExecutionRoute, execution_route};
use futures_util::future::BoxFuture;
use neurust::bus::Bus;
use neurust::bus::Event as BusEvent;
use neurust::catalog::Catalog;
use neurust::command::Command;
use neurust::config::Config;
use neurust::error::Error;
use neurust::mcp::McpRegistry;
use neurust::permission::{Mode, Permissions};
use neurust::registry::{ReloadReport, ToolEdit};
use neurust::session::{
    Recovery, SessionManager, discover_commands_with_roots, discover_skills_with_roots,
};
use neurust::skill::Skill;
use neurust::tool::{
    Tool, ToolContext, ToolExecutionCapabilities, ToolExecutor, ToolOutput, ToolRegistry,
};
use neurust_providers::provider::registry::Registry;
use neurust_store::Store;
use serde_json::Value;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::Mutex;
use zij_config::config_model::ConfigWalk;
use zij_tools::search::consent::ConsentGate;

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

/// The daemon-owned agent runtime for one workspace.
///
/// The daemon builds one runtime per workspace and keeps it alive independently
/// of attached UIs. It owns the session manager, permissions, tools, skills,
/// commands, provider registry, and store handle. Client processes should use
/// [`UiRuntime`] and daemon IPC instead of constructing this runtime.
///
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
    credential_broker: Arc<std::sync::RwLock<Option<Arc<crate::credential_broker::BrokerClient>>>>,
    credential_broker_required: bool,
    /// Whether this runtime belongs to the shared system service. Mutating
    /// worker calls go through the authenticated user-session executor.
    system_daemon: bool,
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
    /// Command-tool names loaded from this workspace's host extension config.
    command_tool_names: std::sync::Mutex<Vec<&'static str>>,
    /// Auto-discovered LSP tools currently available on this host.
    lsp_tool_names: std::sync::Mutex<Vec<&'static str>>,
    /// Enabled extension hooks. These receive only sanitized event metadata.
    lifecycle_hooks: std::sync::RwLock<Vec<zij_config::extensions::HookBinding>>,
    lifecycle_hook_listener_started: AtomicBool,
    lifecycle_hook_listener: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    background_tasks: std::sync::Mutex<tokio::task::JoinSet<()>>,
    workspace_stopping: tokio::sync::RwLock<bool>,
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
        let identity = Arc::new(zij_config::identity::identity());
        let config =
            Config::load_with_system_dir(&identity, &cwd, &zij_config::paths::system_config_dir())?;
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
        let identity = Arc::new(zij_config::identity::identity());
        let config =
            Config::load_with_system_dir(&identity, &cwd, &zij_config::paths::system_config_dir())?;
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
        let identity = Arc::new(zij_config::identity::identity());
        let config =
            Config::load_with_system_dir(&identity, &cwd, &zij_config::paths::system_config_dir())?;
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
            Arc::new(zij_config::identity::identity()),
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
            Config::load_with_system_dir(&identity, &cwd, &zij_config::paths::system_config_dir())?;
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
        snapshot: zij_config::config_model::ConfigSnapshot,
        credential_broker: Option<Arc<crate::credential_broker::BrokerClient>>,
    ) -> Result<Self, String> {
        let config_walk =
            zij_config::config_model::ConfigWalk::from_client_snapshot(snapshot, &identity, &cwd)?;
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
            Arc::new(zij_config::identity::identity()),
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
        let config_walk = ConfigWalk::from_config_with_extensions(&config, &identity, &cwd)?;
        let config = config_walk.structured.clone();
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
        system_daemon: bool,
    ) -> Result<Self, String> {
        crate::agent_profiles::install_defaults(&mut config, &identity);
        let broker_state = Arc::new(std::sync::RwLock::new(credential_broker.clone()));
        let discovery_roots = config.dirs.clone();
        for server in config.mcp.values_mut() {
            if let Some(maximum) = config_walk.effective_security_policy.max_memory_bytes {
                let configured =
                    server.memory_bytes.unwrap_or(neurust::config::DEFAULT_MCP_MEMORY_BYTES);
                server.memory_bytes = Some(configured.min(maximum));
            }
            if let Some(maximum) = config_walk.effective_security_policy.max_process_count {
                let configured =
                    server.process_count.unwrap_or(neurust::config::DEFAULT_MCP_PROCESS_COUNT);
                server.process_count = Some(configured.min(maximum));
            }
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
            Arc::new(zij_tools::from_config_with_consent(&config, Some(consent), &identity));
        tools.register(ToolEdit::Add(Arc::new(zij_tools::tool::todo::TodoTool::new(Arc::clone(
            &store,
        )))));
        tools.register(ToolEdit::Add(Arc::new(zij_tools::tool::context_bundle::ContextBundleTool)));
        let command_tools = zij_tools::command_tools::load(&config)?;
        let command_tool_names: Vec<&'static str> = command_tools
            .iter()
            .map(|tool| {
                tools.register(ToolEdit::add(tool));
                tool.name()
            })
            .collect();
        let lsp_tools = zij_tools::tool::lsp::discover()?;
        let lsp_tool_names = lsp_tools
            .iter()
            .map(|tool| {
                tools.register(ToolEdit::add(tool));
                tool.name()
            })
            .collect();
        let lifecycle_hooks =
            zij_config::extensions::load_hook_bindings(&config.dirs, &identity.paths().data_dir)?;
        validate_hook_bindings(&lifecycle_hooks, &command_tool_names)?;
        #[cfg(any(target_os = "linux", windows))]
        tools.register(ToolEdit::Add(Arc::new(zij_tools::tool::browser::BrowserTool)));
        let system_allowed_tools = Arc::new(std::sync::RwLock::new(
            config_walk.effective_security_policy.allowed_tools.clone(),
        ));
        // The Linux executor owns the verified container route. Other hosts
        // keep the configuration parsed but must not advertise it.
        #[cfg(not(target_os = "linux"))]
        tools.register(ToolEdit::Remove("sandbox"));
        #[cfg(not(target_os = "linux"))]
        tracing::warn!(
            target: "zij::sandbox",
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

        let mcp_registry = if connect_mcp && !system_daemon {
            #[cfg(target_os = "linux")]
            {
                let executor = Arc::clone(&sandbox_executor);
                let workspace = cwd.clone();
                let system_ceiling = config_walk.effective_security_policy.clone();
                let oauth_config_dir = identity.paths().config_dir.clone();
                let oauth_backend = config_walk.credential_backend;
                let system_daemon = credential_broker_required;
                McpRegistry::connect_all_with_transport_factory(
                    &config.mcp,
                    &identity,
                    move |server_name, config, timeout| {
                        mcp_transport_factory(
                            server_name,
                            config,
                            timeout,
                            McpTransportContext {
                                executor: Arc::clone(&executor),
                                workspace: workspace.clone(),
                                bootstrap_allowed: false,
                                system_ceiling: system_ceiling.clone(),
                                oauth_config_dir: oauth_config_dir.clone(),
                                oauth_backend,
                                system_daemon,
                            },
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
            if connect_mcp && system_daemon && config.mcp.values().any(|s| s.is_enabled()) {
                tracing::warn!(
                    target: "zij::daemon",
                    "enabled MCP servers are unavailable in system-daemon mode until persistent user-owned MCP workers are supported"
                );
            }
            McpRegistry::new()
        };
        let mcp = Arc::new(Mutex::new(Arc::new(mcp_registry)));
        let skills = Arc::new(std::sync::Mutex::new(discover_skills_with_roots(
            &cwd,
            &cwd,
            &identity,
            &discovery_roots,
        )));
        let commands = Arc::new(std::sync::Mutex::new(discover_commands_with_roots(
            &cwd,
            &cwd,
            &identity,
            &discovery_roots,
        )));
        {
            let registry = mcp.lock().await.clone();
            let skills = skills.lock().unwrap_or_else(|err| err.into_inner()).clone();
            register_mcp_tools(&tools, &registry, &skills);
        }

        let permissions = Arc::new(
            Permissions::new_with_tool_access(
                &config,
                &project,
                &cwd.to_string_lossy(),
                front_end.mode(),
                bus.clone(),
                storage.state().clone(),
                tool_access,
            )
            .with_rule_effect_policy(Arc::new(crate::shell_policy::ShellCommandPolicy)),
        );
        permissions
            .set_system_tool_ceiling(config_walk.effective_security_policy.neurust_ceiling());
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
        )
        .with_host_prompt_instructions(zij_config::prompt_policy::ZIJ_PROMPT_INSTRUCTIONS)
        .with_prompt_layers(zij_config::prompt_layers::from_config(&config)?);
        #[cfg(any(unix, windows))]
        let manager = {
            let workspace_fs =
                zij_tools::tool::open_read_only_workspace_fs(&cwd).map_err(|error| {
                    format!("cannot open the project instruction capability: {error}")
                })?;
            manager.with_instruction_workspace_fs(workspace_fs)
        };
        #[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd", windows))]
        let workspace_executor: Arc<dyn ToolExecutor> = if system_daemon {
            Arc::new(SystemDaemonToolExecutor {
                inner: sandbox_executor.clone(),
                broker: Arc::clone(&broker_state),
            })
        } else {
            sandbox_executor.clone()
        };
        #[cfg(target_os = "linux")]
        let manager = manager
            .with_tool_executor(Arc::clone(&workspace_executor))
            .with_repo_state_provider(sandbox_executor.clone());
        #[cfg(target_os = "freebsd")]
        let manager = manager
            .with_tool_executor(Arc::clone(&workspace_executor))
            .with_repo_state_provider(Arc::new(neurust::vcs::UnavailableRepoStateProvider));
        #[cfg(target_os = "openbsd")]
        let manager = manager
            .with_tool_executor(Arc::clone(&workspace_executor))
            .with_repo_state_provider(Arc::new(neurust::vcs::UnavailableRepoStateProvider));
        #[cfg(windows)]
        let manager = manager
            .with_tool_executor(Arc::clone(&workspace_executor))
            .with_repo_state_provider(Arc::new(neurust::vcs::UnavailableRepoStateProvider));
        #[cfg(all(
            not(target_os = "linux"),
            not(target_os = "freebsd"),
            not(target_os = "openbsd"),
            not(windows)
        ))]
        let manager = manager
            .with_tool_executor(if system_daemon {
                Arc::new(SystemDaemonToolExecutor {
                    inner: Arc::new(UnsupportedSandboxExecutor),
                    broker: Arc::clone(&broker_state),
                })
            } else {
                Arc::new(UnsupportedSandboxExecutor)
            })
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
            credential_broker: broker_state,
            credential_broker_required,
            system_daemon,
            store,
            bus,
            project,
            tools,
            command_tool_names: std::sync::Mutex::new(command_tool_names),
            lsp_tool_names: std::sync::Mutex::new(lsp_tool_names),
            lifecycle_hooks: std::sync::RwLock::new(lifecycle_hooks),
            lifecycle_hook_listener_started: AtomicBool::new(false),
            lifecycle_hook_listener: std::sync::Mutex::new(None),
            background_tasks: std::sync::Mutex::new(tokio::task::JoinSet::new()),
            workspace_stopping: tokio::sync::RwLock::new(false),
            system_allowed_tools,
            manager,
            permissions,
            mcp,
            #[cfg(target_os = "linux")]
            mcp_executor: sandbox_executor,
            skills,
            commands,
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

    /// Starts the daemon-owned observer for enabled extension lifecycle hooks.
    /// Hook calls use the session's ordinary permission and worker paths and
    /// never delay the event producer.
    pub(crate) fn start_lifecycle_hook_listener(self: &Arc<Self>) {
        if self.lifecycle_hook_listener_started.swap(true, Ordering::AcqRel) {
            return;
        }
        let mut events = self.bus.subscribe();
        let runtime = Arc::downgrade(self);
        let listener = tokio::spawn(async move {
            loop {
                let event = match events.recv().await {
                    Ok(event) => event,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::warn!(target: "zij::extensions", skipped, "lifecycle hook observer lagged; events were skipped");
                        continue;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                };
                let Some(runtime) = runtime.upgrade() else { break };
                runtime.dispatch_lifecycle_hooks(&event);
            }
        });
        *self.lifecycle_hook_listener.lock().unwrap_or_else(|error| error.into_inner()) =
            Some(listener);
    }

    fn dispatch_lifecycle_hooks(self: &Arc<Self>, event: &BusEvent) {
        let Some((hook_event, session_id, metadata)) = sanitized_hook_event(event) else {
            return;
        };
        let hooks =
            self.lifecycle_hooks.read().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        let hook_tools =
            hooks.iter().map(|hook| hook.tool.as_str()).collect::<std::collections::HashSet<_>>();
        if metadata
            .get("tool_name")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|tool_name| hook_tools.contains(tool_name))
        {
            return;
        }
        for hook in hooks.into_iter().filter(|hook| hook.event == hook_event) {
            let runtime = Arc::clone(self);
            let session_id = session_id.to_owned();
            let metadata = metadata.clone();
            let tool = hook.tool.clone();
            let skipped_session_id = session_id.clone();
            if !self.spawn_background_task(move || async move {
                if let Err(error) =
                    runtime.manager.preflight_tool(&session_id, &tool, metadata).await
                {
                    tracing::warn!(
                        target: "zij::extensions",
                        session = %session_id,
                        tool = %tool,
                        %error,
                        "lifecycle hook did not complete"
                    );
                }
            }) {
                tracing::warn!(
                    target: "zij::extensions",
                    session = %skipped_session_id,
                    tool = %hook.tool,
                    "lifecycle hook was skipped because the workspace task limit was reached"
                );
            }
        }
    }

    fn spawn_background_task<F, Task>(&self, build_task: F) -> bool
    where
        F: FnOnce() -> Task,
        Task: Future<Output = ()> + Send + 'static,
    {
        const MAX_BACKGROUND_TASKS: usize = 128;
        let mut tasks = self.background_tasks.lock().unwrap_or_else(|error| error.into_inner());
        while let Some(result) = tasks.try_join_next() {
            if let Err(error) = result {
                tracing::warn!(target: "zij::daemon", %error, "workspace background task failed");
            }
        }
        if tasks.len() >= MAX_BACKGROUND_TASKS {
            return false;
        }
        tasks.spawn(build_task());
        true
    }

    /// Stops workspace-owned observers and auxiliary cleanup tasks before the
    /// runtime is revoked or the daemon releases its execution resources.
    pub(crate) async fn shutdown_background_tasks(&self) {
        {
            let mut lifecycle = self.workspace_stopping.write().await;
            *lifecycle = true;
        }
        let listener = {
            self.lifecycle_hook_listener.lock().unwrap_or_else(|error| error.into_inner()).take()
        };
        if let Some(listener) = listener {
            listener.abort();
            if let Err(error) = listener.await
                && !error.is_cancelled()
            {
                tracing::warn!(target: "zij::extensions", %error, "lifecycle hook observer failed during shutdown");
            }
        }

        let mut tasks = {
            let mut stored =
                self.background_tasks.lock().unwrap_or_else(|error| error.into_inner());
            std::mem::take(&mut *stored)
        };
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while !tasks.is_empty() {
            match tokio::time::timeout_at(deadline, tasks.join_next()).await {
                Ok(Some(Ok(()))) => {}
                Ok(Some(Err(error))) => {
                    tracing::warn!(target: "zij::daemon", %error, "workspace background task failed during shutdown");
                }
                Ok(None) => break,
                Err(_) => {
                    tracing::warn!(target: "zij::daemon", "workspace background tasks exceeded their shutdown deadline; aborting remaining tasks");
                    tasks.abort_all();
                    while tasks.join_next().await.is_some() {}
                    break;
                }
            }
        }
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

    /// Resolve the exact permission rule target for one active extension command tool.
    pub fn command_tool_permission_target(&self, name: &str) -> Result<(String, String), String> {
        let is_command_tool = self
            .command_tool_names
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(&name);
        if !is_command_tool {
            return Err(format!("command tool `{name}` is not active in this workspace"));
        }
        let tool = self
            .tools
            .get(name)
            .ok_or_else(|| format!("active command tool `{name}` is unavailable"))?;
        let context = ToolContext {
            session_id: String::new(),
            message_id: String::new(),
            call_id: String::new(),
            agent: neurust::agent::Agent::fallback(),
            cwd: self.cwd.clone(),
            workspace_root: self.cwd.clone(),
            workspace_fs: None,
            bus: self.bus.clone(),
            permissions: None,
            subagent: None,
            interaction: None,
            interrupt: None,
            shell: None,
            identity: Arc::clone(&self.identity),
        };
        let action = tool.permission_action();
        if action != name {
            return Err(format!("command tool `{name}` has an unexpected permission action"));
        }
        let resources = tool.permission_resources(&context, &serde_json::Value::Null);
        if resources.len() != 1 {
            return Err(format!("command tool `{name}` does not declare one exact executable"));
        }
        let executable = PathBuf::from(&resources[0]);
        if !executable.is_absolute() {
            return Err(format!("command tool `{name}` executable is not an absolute path"));
        }
        let canonical = executable
            .canonicalize()
            .map_err(|error| format!("cannot resolve command tool `{name}` executable: {error}"))?;
        if !canonical.is_file() || canonical.to_string_lossy() != resources[0] {
            return Err(format!("command tool `{name}` executable changed since config load"));
        }
        let resource = resources
            .into_iter()
            .next()
            .ok_or_else(|| format!("command tool `{name}` no longer declares an executable"))?;
        Ok((action.to_owned(), resource))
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
        operation: zij_protocol::checkpoints::Operation,
    ) -> Result<serde_json::Value, String> {
        if self.system_daemon {
            let broker = self
                .credential_broker
                .read()
                .map_err(|_| "user execution broker state is unavailable".to_owned())?
                .clone()
                .ok_or_else(|| {
                    "the per-user execution helper is unavailable; checkpoint operations fail closed"
                        .to_owned()
                })?;
            let workspace = self
                .cwd
                .canonicalize()
                .map_err(|error| format!("cannot resolve checkpoint workspace: {error}"))?;
            return broker.checkpoint(&workspace, operation).await;
        }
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

    /// Reports persistent language-server workers owned by this runtime.
    pub async fn lsp_health(&self, session_id: Option<&str>) -> Vec<serde_json::Value> {
        #[cfg(target_os = "linux")]
        {
            return self
                .mcp_executor
                .lsp_health(Some(&self.cwd), session_id)
                .await
                .into_iter()
                .filter_map(|health| serde_json::to_value(health).ok())
                .collect();
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = session_id;
            vec![serde_json::json!({
                "workspace": self.cwd,
                "state": "unavailable",
                "reason": "persistent LSP workers require the verified Linux sandbox backend"
            })]
        }
    }

    /// Stop any container calls still owned by this workspace runtime.
    pub(crate) async fn shutdown_sandbox_services(&self) -> Result<(), String> {
        #[cfg(target_os = "linux")]
        {
            self.mcp_executor.reset_lsp_workers().await?;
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
        let lifecycle = self.workspace_stopping.read().await;
        if *lifecycle {
            return Err("workspace runtime is shutting down".to_owned());
        }
        let loaded = Config::load_with_system_dir(
            &self.identity,
            &self.cwd,
            &zij_config::paths::system_config_dir(),
        )
        .map_err(|err| err.to_string())?;
        let config_walk =
            ConfigWalk::from_config_with_extensions(&loaded, &self.identity, &self.cwd)?;
        let config = config_walk.structured.clone();
        let skills = discover_skills_with_roots(&self.cwd, &self.cwd, &self.identity, &config.dirs);
        self.apply_reload_with_walk(&config, skills, config_walk).await
    }

    /// Activates a client-provided effective config snapshot for future turns.
    pub(crate) async fn reload_with_client_snapshot(
        &self,
        snapshot: zij_config::config_model::ConfigSnapshot,
        credential_broker: Option<Arc<crate::credential_broker::BrokerClient>>,
    ) -> Result<ReloadReport, String> {
        let lifecycle = self.workspace_stopping.read().await;
        if *lifecycle {
            return Err("workspace runtime is shutting down".to_owned());
        }
        let config_walk = zij_config::config_model::ConfigWalk::from_client_snapshot(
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
            discover_skills_with_roots(&self.cwd, &self.cwd, &self.identity, &config.dirs),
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

    async fn apply_reload_with_walk(
        &self,
        config: &Config,
        skills: Vec<Skill>,
        config_walk: ConfigWalk,
    ) -> Result<ReloadReport, String> {
        let mut config = config.clone();
        crate::agent_profiles::install_defaults(&mut config, &self.identity);
        let prompt_layers = zij_config::prompt_layers::from_config(&config)?;
        for server in config.mcp.values_mut() {
            if let Some(maximum) = config_walk.effective_security_policy.max_memory_bytes {
                let configured =
                    server.memory_bytes.unwrap_or(neurust::config::DEFAULT_MCP_MEMORY_BYTES);
                server.memory_bytes = Some(configured.min(maximum));
            }
            if let Some(maximum) = config_walk.effective_security_policy.max_process_count {
                let configured =
                    server.process_count.unwrap_or(neurust::config::DEFAULT_MCP_PROCESS_COUNT);
                server.process_count = Some(configured.min(maximum));
            }
        }
        let replacement_command_tools = zij_tools::command_tools::load(&config)?;
        let replacement_lsp_tools = zij_tools::tool::lsp::discover()?;
        let lifecycle_hooks = zij_config::extensions::load_hook_bindings(
            &config.dirs,
            &self.identity.paths().data_dir,
        )?;
        let replacement_command_names =
            replacement_command_tools.iter().map(|tool| tool.name()).collect::<Vec<_>>();
        validate_hook_bindings(&lifecycle_hooks, &replacement_command_names)?;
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
        let reconnected = if !self.system_daemon {
            let executor = Arc::clone(&self.mcp_executor);
            let workspace = self.cwd.clone();
            let system_ceiling = config_walk.effective_security_policy.clone();
            let oauth_config_dir = self.identity.paths().config_dir.clone();
            let oauth_backend = config_walk.credential_backend;
            let system_daemon = self.credential_broker_required;
            McpRegistry::connect_all_with_transport_factory(
                &config.mcp,
                &self.identity,
                move |server_name, config, timeout| {
                    mcp_transport_factory(
                        server_name,
                        config,
                        timeout,
                        McpTransportContext {
                            executor: Arc::clone(&executor),
                            workspace: workspace.clone(),
                            bootstrap_allowed: true,
                            system_ceiling: system_ceiling.clone(),
                            oauth_config_dir: oauth_config_dir.clone(),
                            oauth_backend,
                            system_daemon,
                        },
                    )
                },
            )
            .await
        } else {
            McpRegistry::new()
        };
        #[cfg(not(target_os = "linux"))]
        let reconnected = if !self.system_daemon {
            McpRegistry::connect_all_with_transport_factory(
                &config.mcp,
                &self.identity,
                unavailable_mcp_transport_factory,
            )
            .await
        } else {
            McpRegistry::new()
        };
        let mut failed = reconnected
            .failures()
            .iter()
            .map(|failure| (failure.server.clone(), failure.reason.clone()))
            .collect::<Vec<_>>();
        if self.system_daemon {
            failed.extend(
                config
                    .mcp
                    .iter()
                    .filter(|(_, server)| server.is_enabled())
                    .map(|(name, _)| {
                        (
                            name.clone(),
                            "system daemon cannot launch workspace-capable MCP servers until persistent user-owned MCP workers are supported".into(),
                        )
                    }),
            );
        }
        let mut report =
            ReloadReport { reconnected: reconnected.server_names(), failed, ..Default::default() };
        let replacement_tools = reconnected.tools().to_vec();
        #[cfg(target_os = "linux")]
        self.mcp_executor.reset_lsp_workers().await?;
        self.tools.register(ToolEdit::Apply(Arc::new(move |set| {
            replace_mcp_tools(set, &replacement_tools);
        })));
        let old_command_tool_names = std::mem::take(
            &mut *self.command_tool_names.lock().unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for name in old_command_tool_names {
            self.tools.register(ToolEdit::Remove(name));
        }
        let mut command_tool_names = Vec::with_capacity(replacement_command_tools.len());
        for tool in replacement_command_tools {
            command_tool_names.push(tool.name());
            self.tools.register(ToolEdit::add(&tool));
        }
        *self.command_tool_names.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
            command_tool_names;
        let old_lsp_tool_names = std::mem::take(
            &mut *self.lsp_tool_names.lock().unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for name in old_lsp_tool_names {
            self.tools.register(ToolEdit::Remove(name));
        }
        let mut lsp_tool_names = Vec::with_capacity(replacement_lsp_tools.len());
        for tool in replacement_lsp_tools {
            lsp_tool_names.push(tool.name());
            self.tools.register(ToolEdit::add(&tool));
        }
        *self.lsp_tool_names.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
            lsp_tool_names;
        *self.lifecycle_hooks.write().unwrap_or_else(std::sync::PoisonError::into_inner) =
            lifecycle_hooks;
        *self.skills.lock().unwrap_or_else(|err| err.into_inner()) = skills;
        *self.commands.lock().unwrap_or_else(|err| err.into_inner()) =
            discover_commands_with_roots(&self.cwd, &self.cwd, &self.identity, &config.dirs);
        let skills = self.skills.lock().unwrap_or_else(|err| err.into_inner()).clone();
        register_skill_tool(&self.tools, &skills);

        *self.system_allowed_tools.write().unwrap_or_else(std::sync::PoisonError::into_inner) =
            config_walk.effective_security_policy.allowed_tools.clone();

        // The previous connections are replaced, not kept: their tools have been
        // removed from the registry and would otherwise be unreachable ghosts
        // still holding child processes open.
        let stale = {
            let mut slot = self.mcp.lock().await;
            std::mem::replace(&mut *slot, Arc::new(reconnected))
        };
        let stale_cleanup = Arc::clone(&stale);
        if !self.spawn_background_task(move || async move { stale_cleanup.shutdown().await }) {
            tracing::warn!(target: "zij::daemon", "MCP cleanup task limit reached; waiting for stale connections to stop");
            stale.shutdown().await;
        }

        let after = neurust::registry::tool_names(&self.tools.scope());
        report.removed = before.iter().filter(|name| !after.contains(name)).cloned().collect();
        report.tools = after;
        self.permissions
            .set_system_tool_ceiling(config_walk.effective_security_policy.neurust_ceiling());
        if !self.manager.reload_prompt_layers(prompt_layers) {
            return Err("prompt overlay validation failed during reload".into());
        }
        *self.config_walk.lock().map_err(|_| "workspace config is unavailable".to_string())? =
            config_walk;
        self.manager.reload_configuration(Arc::new(config), providers);
        Ok(report)
    }

    /// Reconnects one already-enabled MCP server from the active config snapshot.
    pub async fn reconnect_mcp_server(
        &self,
        server_name: &str,
    ) -> Result<serde_json::Value, String> {
        if self.system_daemon {
            return Err(
                "system daemon cannot launch workspace-capable MCP servers until persistent user-owned MCP workers are supported".into(),
            );
        }
        let config_walk = self
            .config_walk
            .lock()
            .map_err(|_| "workspace config is unavailable".to_string())?
            .clone();
        let config = config_walk.structured.clone();
        let Some(mut server_config) = config.mcp.get(server_name).cloned() else {
            return Err(format!("MCP server `{server_name}` is not configured"));
        };
        if !server_config.is_enabled() {
            return Err(format!("MCP server `{server_name}` is disabled"));
        }
        if let Some(maximum) = config_walk.effective_security_policy.max_memory_bytes {
            let configured =
                server_config.memory_bytes.unwrap_or(neurust::config::DEFAULT_MCP_MEMORY_BYTES);
            server_config.memory_bytes = Some(configured.min(maximum));
        }
        if let Some(maximum) = config_walk.effective_security_policy.max_process_count {
            let configured =
                server_config.process_count.unwrap_or(neurust::config::DEFAULT_MCP_PROCESS_COUNT);
            server_config.process_count = Some(configured.min(maximum));
        }
        let server_configs =
            std::collections::HashMap::from([(server_name.to_owned(), server_config)]);

        #[cfg(target_os = "linux")]
        let replacement = {
            let executor = Arc::clone(&self.mcp_executor);
            let workspace = self.cwd.clone();
            let system_ceiling = config_walk.effective_security_policy.clone();
            let oauth_config_dir = self.identity.paths().config_dir.clone();
            let oauth_backend = config_walk.credential_backend;
            let system_daemon = self.credential_broker_required;
            McpRegistry::connect_all_with_transport_factory(
                &server_configs,
                &self.identity,
                move |registered_name, config, timeout| {
                    mcp_transport_factory(
                        registered_name,
                        config,
                        timeout,
                        McpTransportContext {
                            executor: Arc::clone(&executor),
                            workspace: workspace.clone(),
                            bootstrap_allowed: true,
                            system_ceiling: system_ceiling.clone(),
                            oauth_config_dir: oauth_config_dir.clone(),
                            oauth_backend,
                            system_daemon,
                        },
                    )
                },
            )
            .await
        };
        #[cfg(not(target_os = "linux"))]
        let replacement = McpRegistry::connect_all_with_transport_factory(
            &server_configs,
            &self.identity,
            unavailable_mcp_transport_factory,
        )
        .await;

        let failure = replacement.failures().first().map(|failure| failure.reason.clone());
        let connected = replacement.server_names().iter().any(|name| name == server_name);
        let prefix = format!("mcp__{server_name}__");
        let replacement_tools = replacement
            .tools()
            .iter()
            .filter(|tool| tool.name().starts_with(&prefix))
            .cloned()
            .collect::<Vec<_>>();
        let tool_names = replacement_tools.iter().map(|tool| tool.name()).collect::<Vec<_>>();

        let mut slot = self.mcp.lock().await;
        let mut updated = (**slot).clone();
        let stale = updated.replace_server(server_name, replacement);
        *slot = Arc::new(updated);
        drop(slot);

        let server_name = server_name.to_owned();
        let tool_server_name = server_name.clone();
        self.tools.register(ToolEdit::Apply(Arc::new(move |set| {
            replace_mcp_server_tools(set, &tool_server_name, &replacement_tools);
        })));
        stale.shutdown().await;

        Ok(serde_json::json!({
            "server": server_name,
            "status": if connected { "connected" } else { "failed" },
            "tools": tool_names,
            "failure": failure,
        }))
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
                self.manager
                    .services_snapshot()
                    .providers_snapshot()
                    .default_model(&self.config)
                    .map(|model| model.to_string_ref())
            })
            .unwrap_or_else(|| {
                "none configured (set `model` or export a provider API key)".to_string()
            })
    }
}

fn validate_hook_bindings(
    hooks: &[zij_config::extensions::HookBinding],
    command_tools: &[&'static str],
) -> Result<(), String> {
    for hook in hooks {
        if !command_tools.iter().any(|name| *name == hook.tool) {
            return Err(format!(
                "lifecycle hook `{}` references unavailable command tool `{}`",
                hook.event.as_str(),
                hook.tool
            ));
        }
    }
    Ok(())
}

fn sanitized_hook_event(
    event: &BusEvent,
) -> Option<(zij_config::extensions::HookEvent, String, serde_json::Value)> {
    use neurust::bus::kind;
    use zij_config::extensions::HookEvent;

    let session_id = event.session_id.as_ref()?.clone();
    let mut metadata = serde_json::json!({
        "session_id": session_id.clone(),
    });
    let hook_event = match event.kind.as_str() {
        kind::SESSION_CREATED => HookEvent::SessionStarted,
        kind::SESSION_INBOX_ENQUEUED
            if event.data.get("type").and_then(serde_json::Value::as_str) == Some("prompt") =>
        {
            HookEvent::PromptSubmitted
        }
        kind::MESSAGE_PART_UPDATED
            if event.data.get("kind").and_then(serde_json::Value::as_str) == Some("tool") =>
        {
            let status = event.data.get("tool_status").and_then(serde_json::Value::as_str)?;
            if !matches!(status, "completed" | "error") {
                return None;
            }
            let tool_name = event.data.get("tool_name").and_then(serde_json::Value::as_str)?;
            metadata["tool_name"] = serde_json::Value::String(tool_name.to_owned());
            metadata["outcome"] = serde_json::Value::String(status.to_owned());
            HookEvent::ToolCompleted
        }
        kind::SESSION_EXECUTION_SUCCEEDED
        | kind::SESSION_EXECUTION_FAILED
        | kind::SESSION_EXECUTION_INTERRUPTED => {
            metadata["outcome"] = serde_json::Value::String(
                match event.kind.as_str() {
                    kind::SESSION_EXECUTION_SUCCEEDED => "succeeded",
                    kind::SESSION_EXECUTION_FAILED => "failed",
                    _ => "interrupted",
                }
                .to_owned(),
            );
            HookEvent::TurnCompleted
        }
        _ => return None,
    };
    metadata["event"] = serde_json::Value::String(hook_event.as_str().to_owned());
    Some((hook_event, session_id, metadata))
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

fn replace_mcp_server_tools(
    set: &mut neurust::registry::ToolSet,
    server: &str,
    replacement: &[Arc<dyn neurust::tool::Tool>],
) {
    let prefix = format!("mcp__{server}__");
    for name in set.names() {
        if name.starts_with(&prefix) {
            set.remove(name);
        }
    }
    for tool in replacement {
        set.add(Arc::clone(tool));
    }
}

#[cfg(any(target_os = "linux", test))]
fn mcp_bootstrap_policy(
    destination: &neurust::tool::NetworkDestination,
    system_ceiling: &zij_config::security_policy::SystemSecurityPolicy,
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
struct McpTransportContext {
    executor: Arc<crate::worker_executor::LinuxSandboxExecutor>,
    workspace: PathBuf,
    bootstrap_allowed: bool,
    system_ceiling: zij_config::security_policy::SystemSecurityPolicy,
    oauth_config_dir: PathBuf,
    oauth_backend: zij_config::credential_store::Backend,
    system_daemon: bool,
}

#[cfg(target_os = "linux")]
fn mcp_transport_factory(
    server_name: String,
    config: neurust::config::McpServerConfig,
    timeout: std::time::Duration,
    context: McpTransportContext,
) -> Result<neurust::mcp::transport::TransportFuture, String> {
    let McpTransportContext {
        executor,
        workspace,
        bootstrap_allowed,
        system_ceiling,
        oauth_config_dir,
        oauth_backend,
        system_daemon,
    } = context;
    if config.oauth_enabled && config.server_url.is_none() {
        return Err("MCP OAuth is supported only for remote HTTP servers".to_owned());
    }
    if config.oauth_enabled && system_daemon {
        return Err("remote MCP OAuth is disabled in shared system-daemon mode".to_owned());
    }
    if let Some(url) = config.server_url.as_deref() {
        if !bootstrap_allowed {
            return Err(
                "remote MCP bootstrap waits for an explicit workspace config reload".to_owned()
            );
        }
        let authorization_provider = if config.oauth_enabled {
            Some(Arc::new(crate::mcp_oauth::McpOAuthAuthorizationProvider::new(
                oauth_config_dir,
                oauth_backend,
                server_name,
                workspace.clone(),
                url.to_owned(),
            )) as Arc<dyn neurust::mcp::transport::HttpAuthorizationProvider>)
        } else {
            None
        };
        let destination = neurust::mcp::transport::http_destination(url)?;
        let policy = mcp_bootstrap_policy(&destination, &system_ceiling)?;
        return Ok(Box::pin(async move {
            let bootstrap =
                crate::egress_broker::admit(&policy, "mcp-bootstrap", &destination).await?;
            neurust::mcp::transport::transport_for_http_with_egress_and_authorization(
                &config,
                timeout,
                bootstrap.addresses,
                Arc::new(ZijAgentMcpEgressAuthorizer),
                authorization_provider,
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

    fn context(bootstrap_allowed: bool, system_daemon: bool) -> McpTransportContext {
        McpTransportContext {
            executor: Arc::new(crate::worker_executor::LinuxSandboxExecutor::new()),
            workspace: PathBuf::from("/workspace"),
            bootstrap_allowed,
            system_ceiling: zij_config::security_policy::SystemSecurityPolicy::default(),
            oauth_config_dir: PathBuf::new(),
            oauth_backend: zij_config::credential_store::Backend::Config,
            system_daemon,
        }
    }

    #[test]
    fn remote_mcp_bootstrap_requires_explicit_workspace_reload() {
        let config = neurust::config::McpServerConfig {
            server_url: Some("https://mcp.example.test/mcp".into()),
            ..Default::default()
        };
        let denied = mcp_transport_factory(
            "docs".to_owned(),
            config.clone(),
            std::time::Duration::from_secs(5),
            context(false, false),
        );
        assert!(denied.err().unwrap().contains("explicit workspace config reload"));

        let admitted = mcp_transport_factory(
            "docs".to_owned(),
            config,
            std::time::Duration::from_secs(5),
            context(true, false),
        );
        assert!(admitted.is_ok(), "reload-authorized bootstrap must create a transport future");
    }

    #[test]
    fn oauth_is_restricted_to_per_user_remote_http_servers() {
        let oauth_config = neurust::config::McpServerConfig {
            server_url: Some("https://mcp.example.test/mcp".into()),
            oauth_enabled: true,
            ..Default::default()
        };
        let system_daemon = mcp_transport_factory(
            "docs".to_owned(),
            oauth_config.clone(),
            std::time::Duration::from_secs(5),
            context(true, true),
        );
        let system_daemon = match system_daemon {
            Ok(_) => panic!("shared system daemon must reject MCP OAuth"),
            Err(error) => error,
        };
        assert!(system_daemon.contains("disabled in shared system-daemon mode"));

        let mut stdio_config = oauth_config;
        stdio_config.server_url = None;
        stdio_config.command = Some(vec!["mcp-server".to_owned()]);
        let stdio = mcp_transport_factory(
            "docs".to_owned(),
            stdio_config,
            std::time::Duration::from_secs(5),
            context(true, false),
        );
        let stdio = match stdio {
            Ok(_) => panic!("stdio MCP must reject OAuth"),
            Err(error) => error,
        };
        assert!(stdio.contains("only for remote HTTP servers"));
    }
}

#[cfg(not(target_os = "linux"))]
fn unavailable_mcp_transport_factory(
    _server_name: String,
    _config: neurust::config::McpServerConfig,
    _timeout: std::time::Duration,
) -> Result<neurust::mcp::transport::TransportFuture, String> {
    Err("MCP servers are unavailable because this platform has no verified MCP worker transport"
        .to_owned())
}

#[cfg(target_os = "linux")]
struct ZijAgentMcpEgressAuthorizer;

#[cfg(target_os = "linux")]
impl neurust::mcp::transport::HttpEgressAuthorizer for ZijAgentMcpEgressAuthorizer {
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

struct SystemDaemonToolExecutor {
    inner: Arc<dyn ToolExecutor>,
    broker: Arc<std::sync::RwLock<Option<Arc<crate::credential_broker::BrokerClient>>>>,
}

impl ToolExecutor for SystemDaemonToolExecutor {
    fn execute<'a>(
        &'a self,
        tool: Arc<dyn Tool>,
        context: &'a ToolContext,
        input: Value,
        capabilities: ToolExecutionCapabilities,
    ) -> BoxFuture<'a, neurust::Result<ToolOutput>> {
        Box::pin(async move {
            if !workspace_mutation_requested(tool.as_ref(), &input) {
                return self.inner.execute(tool, context, input, capabilities).await;
            }
            if tool.name() == "lsp" && input.get("apply").and_then(Value::as_bool) == Some(true) {
                return Err(Error::tool(
                    tool.name(),
                    "system-daemon LSP edits are unavailable until checkpoint creation and guarded edit application run together under the user's OS identity",
                ));
            }
            if tool.worker_spec().is_none() {
                return Err(Error::tool(
                    tool.name(),
                    "system-daemon workspace mutation requires a verified user-owned worker; this tool has no worker contract",
                ));
            }
            let execution_id = format!("exec_{}", neurust::id::ascending());
            let mut request = capabilities
                .worker_request(
                    tool.as_ref(),
                    input,
                    neurust::tool::WorkerCallIdentity {
                        execution_id: execution_id.clone(),
                        fence_generation: 1,
                        session_id: context.session_id.clone(),
                        policy_generation: capabilities.policy_generation,
                        call_id: context.call_id.clone(),
                    },
                )
                .map_err(|error| Error::tool(tool.name(), error))?;
            if request.capabilities.workspace != neurust::tool::worker::WorkspaceAccess::None {
                request.capabilities.workspace_origin =
                    Some(context.workspace_root.canonicalize().map_err(|error| {
                        Error::tool(tool.name(), format!("cannot resolve workspace: {error}"))
                    })?);
            }
            let broker = self
                .broker
                .read()
                .map_err(|_| Error::tool(tool.name(), "user execution broker state is unavailable"))?
                .clone()
                .ok_or_else(|| {
                    Error::tool(
                        tool.name(),
                        "the per-user execution helper is unavailable; start the user's systemd service or select the per-user daemon",
                    )
                })?;
            let expected_execution_id = request.execution_id.clone();
            let expected_fence_generation = request.fence_generation;
            let expected_call_id = request.call_id.clone();
            let response = broker
                .execute_worker(tool.name(), request)
                .await
                .map_err(|error| Error::tool(tool.name(), error))?;
            if response.execution_id != expected_execution_id
                || response.fence_generation != expected_fence_generation
                || response.call_id != expected_call_id
            {
                return Err(Error::tool(
                    tool.name(),
                    "user execution helper returned a mismatched worker response",
                ));
            }
            match response.outcome {
                neurust::tool::worker::WorkerOutcome::Completed { output } => Ok(output),
                neurust::tool::worker::WorkerOutcome::Failed { kind, message } => {
                    Err(Error::tool(tool.name(), format!("{kind:?}: {message}")))
                }
            }
        })
    }

    fn close_session<'a>(&'a self, session_id: &'a str) -> BoxFuture<'a, neurust::Result<()>> {
        self.inner.close_session(session_id)
    }

    fn shutdown<'a>(&'a self) -> BoxFuture<'a, neurust::Result<()>> {
        self.inner.shutdown()
    }
}

fn workspace_mutation_requested(tool: &dyn Tool, input: &Value) -> bool {
    // Reading a completed background shell job is daemon-owned bookkeeping.
    // The command that created it must already have gone through the user
    // executor, and this read does not touch the workspace.
    if tool.name() == "shell"
        && input.get("id").and_then(Value::as_str).is_some_and(|id| !id.trim().is_empty())
        && input.get("command").and_then(Value::as_str).is_none()
        && input.get("executable").is_none()
    {
        return false;
    }
    if tool.may_write_workspace(input) {
        return true;
    }
    if tool.worker_spec().is_some_and(|spec| {
        matches!(
            spec.workspace,
            neurust::tool::worker::WorkspaceAccess::ReadWrite
                | neurust::tool::worker::WorkspaceAccess::TargetWrite
        )
    }) {
        return true;
    }
    tool.container_run_request(input)
        .is_some_and(|request| request.is_ok_and(|request| request.read_write_workspace))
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
        tools.register(ToolEdit::Add(Arc::new(zij_tools::tool::skill::SkillTool::new(
            skills.to_vec(),
        ))));
    }
}

async fn resolve_credentials(
    config: Config,
    backend: zij_config::credential_store::Backend,
    config_walk: &ConfigWalk,
    workspace: &std::path::Path,
    broker: Option<&crate::credential_broker::BrokerClient>,
    broker_required: bool,
) -> Result<Config, String> {
    if backend == zij_config::credential_store::Backend::Config {
        return Ok(config);
    }
    if let Some(broker) = broker {
        crate::credential_broker_resolution::resolve_provider_secrets_with_broker(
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
        zij_config::credential_store::resolve_provider_secrets(
            config,
            backend,
            config_walk,
            workspace,
        )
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
    let uses_chatgpt_plan = config_walk.uses_chatgpt_plan_auth("openai");
    if uses_chatgpt_plan && broker_required {
        return Err(
            "ChatGPT Plan auth cannot run behind the shared system daemon; use a per-user daemon"
                .into(),
        );
    }
    let profile_config_dir = identity.paths().config_dir.clone();
    let has_chatgpt_profile = if uses_chatgpt_plan {
        let profile = crate::chatgpt_auth::load(&profile_config_dir, backend)?
            .ok_or_else(|| "ChatGPT Plan is selected but no account is connected".to_string())?;
        if !profile.can_use_chatgpt_plan() {
            return Err("ChatGPT Plan is selected but direct plan use was not granted".into());
        }
        true
    } else {
        false
    };
    let available_config = resolve_credentials(
        config.clone(),
        backend,
        config_walk,
        workspace,
        broker.as_deref(),
        broker_required,
    )
    .await?;

    let resolver: Option<neurust::provider::CredentialResolver> = (backend
        == zij_config::credential_store::Backend::Keyring
        || uses_chatgpt_plan)
        .then(|| {
            let source_config = config.clone();
            let source_walk = config_walk.clone();
            let source_workspace = workspace.to_path_buf();
            let source_broker = broker.clone();
            let source_profile_config_dir = profile_config_dir.clone();
            Arc::new(
                move |provider_id: String| -> futures_util::future::BoxFuture<
                    'static,
                    neurust::error::Result<neurust::provider::ProviderCredentials>,
                > {
                    let config = source_config.clone();
                    let config_walk = source_walk.clone();
                    let workspace = source_workspace.clone();
                    let broker = source_broker.clone();
                    let profile_config_dir = source_profile_config_dir.clone();
                    Box::pin(async move {
                        if provider_id == "openai" && uses_chatgpt_plan {
                            let profile = crate::chatgpt_oauth::load_usable_profile(
                                &profile_config_dir,
                                backend,
                            )
                            .await
                            .map_err(|error| {
                                neurust::Error::provider(provider_id.clone(), error)
                            })?;
                            return Ok(neurust::provider::ProviderCredentials {
                                api_key: None,
                                headers: Default::default(),
                                oauth_access_token: Some(profile.access_token),
                                request_profile:
                                    neurust::provider::ProviderRequestProfile::ChatGptPlan,
                            });
                        }
                        let mut config = config;
                        config.provider.retain(|id, _| id == &provider_id);
                        let resolved = resolve_credentials(
                            config,
                            backend,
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
                            ..Default::default()
                        })
                    })
                },
            ) as neurust::provider::CredentialResolver
        });

    let mut registry_config = available_config.clone();
    if uses_chatgpt_plan {
        configure_chatgpt_plan_provider(&mut registry_config)?;
    }
    let additional_available =
        if has_chatgpt_profile { vec!["openai".to_owned()] } else { Vec::new() };
    Ok(Arc::new(Registry::build_with_credential_resolver_and_available_providers(
        &registry_config,
        Catalog::bundled(),
        identity,
        resolver,
        &additional_available,
    )))
}

fn configure_chatgpt_plan_provider(config: &mut Config) -> Result<(), String> {
    if config.is_provider_disabled("openai")
        || config.provider.get("openai").is_some_and(|provider| provider.disabled)
    {
        return Err("ChatGPT Plan auth is selected, but the OpenAI provider is disabled".into());
    }
    let provider = config.provider.entry("openai".to_owned()).or_default();
    provider.api = Some("responses".to_owned());
    provider.base_url = Some("https://api.openai.com/v1".to_owned());
    provider.api_key = None;
    provider.headers.clear();
    Ok(())
}

#[cfg(test)]
mod chatgpt_provider_tests {
    use super::{Catalog, Registry, configure_chatgpt_plan_provider};
    use neurust::config::{Config, ModelOverride, ProviderConfig};

    #[test]
    fn chatgpt_auth_forces_fixed_responses_transport_and_drops_api_secrets() {
        let mut config = Config::default();
        config.provider.insert(
            "openai".into(),
            ProviderConfig {
                api: Some("openai".into()),
                api_key: Some("do-not-use-this-api-key".into()),
                base_url: Some("https://custom.invalid/v1".into()),
                headers: [("Authorization".into(), "custom-secret".into())].into(),
                models: [("gpt-test".into(), ModelOverride::default())].into(),
                ..Default::default()
            },
        );
        configure_chatgpt_plan_provider(&mut config).unwrap();
        let provider = config.provider("openai").unwrap();
        assert_eq!(provider.api.as_deref(), Some("responses"));
        assert_eq!(provider.base_url.as_deref(), Some("https://api.openai.com/v1"));
        assert!(provider.api_key.is_none());
        assert!(provider.headers.is_empty());
        assert!(provider.models.contains_key("gpt-test"));
        let registry = Registry::build_with_credential_resolver_and_available_providers(
            &config,
            Catalog::bundled(),
            &zij_config::identity::identity(),
            None,
            &["openai".to_owned()],
        );
        let client = registry.client("openai").unwrap();
        assert_eq!(client.dialect, neurust::provider::Dialect::Responses);
        assert_eq!(client.base_url, "https://api.openai.com/v1");
    }

    #[test]
    fn disabled_openai_provider_cannot_be_reenabled_by_chatgpt_auth() {
        let mut config = Config::default();
        config
            .provider
            .insert("openai".into(), ProviderConfig { disabled: true, ..Default::default() });
        assert!(configure_chatgpt_plan_provider(&mut config).unwrap_err().contains("disabled"));
    }
}

#[cfg(test)]
mod lifecycle_hook_tests {
    use super::{BusEvent, sanitized_hook_event};
    use neurust::bus::kind;
    use serde_json::json;
    use zij_config::extensions::HookEvent;

    fn event(kind: &str, data: serde_json::Value) -> BusEvent {
        BusEvent {
            id: "event-1".to_owned(),
            created: 1,
            kind: kind.to_owned(),
            session_id: Some("session-1".to_owned()),
            data,
            seq: None,
            durable: false,
        }
    }

    #[test]
    fn tool_hook_metadata_excludes_arguments_outputs_and_errors() {
        let event = event(
            kind::MESSAGE_PART_UPDATED,
            json!({
                "kind": "tool",
                "tool_name": "shell",
                "tool_input": "secret argument",
                "tool_output": "private output",
                "tool_error": "private error",
                "tool_status": "completed"
            }),
        );

        let (hook_event, session, metadata) = sanitized_hook_event(&event).unwrap();

        assert_eq!(hook_event, HookEvent::ToolCompleted);
        assert_eq!(session, "session-1");
        assert_eq!(metadata["tool_name"], "shell");
        assert_eq!(metadata["outcome"], "completed");
        assert!(metadata.get("tool_input").is_none());
        assert!(metadata.get("tool_output").is_none());
        assert!(metadata.get("tool_error").is_none());
    }

    #[test]
    fn prompt_and_turn_hooks_receive_only_metadata() {
        let prompt = event(
            kind::SESSION_INBOX_ENQUEUED,
            json!({"type": "prompt", "prompt": "do not expose this"}),
        );
        let (hook_event, _, metadata) = sanitized_hook_event(&prompt).unwrap();
        assert_eq!(hook_event, HookEvent::PromptSubmitted);
        assert_eq!(metadata["event"], "prompt_submitted");
        assert!(metadata.get("prompt").is_none());

        let turn = event(kind::SESSION_EXECUTION_FAILED, json!({"error": "private"}));
        let (hook_event, _, metadata) = sanitized_hook_event(&turn).unwrap();
        assert_eq!(hook_event, HookEvent::TurnCompleted);
        assert_eq!(metadata["outcome"], "failed");
        assert!(metadata.get("error").is_none());
    }
}

#[cfg(test)]
mod system_tool_filter_tests {
    use super::{
        apply_system_tool_filter, replace_mcp_server_tools, replace_mcp_tools,
        workspace_mutation_requested,
    };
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
        let registry = zij_tools::toolbox::builtin();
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
    fn one_server_reconnect_keeps_other_mcp_tools_and_builtins() {
        let registry = zij_tools::toolbox::builtin();
        let mut set = registry.scope();
        set.add(Arc::new(NamedTool("mcp__alpha__old")));
        set.add(Arc::new(NamedTool("mcp__beta__keep")));
        let replacement: Vec<Arc<dyn Tool>> = vec![Arc::new(NamedTool("mcp__alpha__new"))];

        replace_mcp_server_tools(&mut set, "alpha", &replacement);

        let names = set.names();
        assert!(names.contains(&"read"));
        assert!(!names.contains(&"mcp__alpha__old"));
        assert!(names.contains(&"mcp__alpha__new"));
        assert!(names.contains(&"mcp__beta__keep"));
    }

    #[test]
    fn administrator_allowlist_filters_tools_from_discovery() {
        let registry = zij_tools::toolbox::builtin();
        let mut tools = registry.scope();
        let allowed = vec!["read".to_owned()];

        apply_system_tool_filter(&mut tools, Some(&allowed));

        let names = tools.names();
        assert!(names.contains(&"read"));
        assert!(!names.contains(&"shell"));
    }

    #[test]
    fn absent_administrator_allowlist_keeps_existing_tools() {
        let registry = zij_tools::toolbox::builtin();
        let mut tools = registry.scope();
        let before = tools.names();

        apply_system_tool_filter(&mut tools, None);

        assert_eq!(tools.names(), before);
    }

    struct WorkerContractTool {
        access: neurust::tool::worker::WorkspaceAccess,
        name: &'static str,
    }

    impl Tool for WorkerContractTool {
        fn name(&self) -> &'static str {
            self.name
        }

        fn description(&self) -> &'static str {
            "worker contract fixture"
        }

        fn schema(&self) -> Value {
            json!({"type": "object"})
        }

        fn worker_spec(&self) -> Option<neurust::tool::worker::WorkerSpec> {
            Some(neurust::tool::worker::WorkerSpec::new(
                "test.worker",
                Value::Null,
                self.access,
                neurust::tool::worker::DefaultResourceLimits {
                    memory_bytes: 1,
                    process_count: 1,
                    output_bytes: 1,
                },
                1,
                1,
            ))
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
    fn system_daemon_routes_write_worker_contracts_through_the_user_executor() {
        use neurust::tool::worker::WorkspaceAccess;

        assert!(workspace_mutation_requested(
            &WorkerContractTool { access: WorkspaceAccess::ReadWrite, name: "worker_contract" },
            &Value::Null,
        ));
        assert!(workspace_mutation_requested(
            &WorkerContractTool { access: WorkspaceAccess::TargetWrite, name: "worker_contract" },
            &Value::Null,
        ));
        assert!(!workspace_mutation_requested(
            &WorkerContractTool { access: WorkspaceAccess::ReadOnly, name: "worker_contract" },
            &Value::Null,
        ));
    }

    #[test]
    fn daemon_local_shell_job_reads_are_not_workspace_mutations() {
        let input = json!({"id": "job_123", "limit": 1024});
        assert!(!workspace_mutation_requested(
            &WorkerContractTool {
                access: neurust::tool::worker::WorkspaceAccess::ReadWrite,
                name: "shell",
            },
            &input,
        ));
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
                enabled: Some(true),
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
mod mcp_integration_fixture_tests {
    use neurust::config::McpServerConfig;
    use neurust::mcp::McpRegistry;
    use neurust::mcp::transport::{StdioTransport, Transport, TransportFuture};
    use neurust::tool::NetworkDestination;
    use serde_json::{Value, json};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, DuplexStream};

    const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

    fn single_transport_factory(
        transport: Box<dyn Transport>,
    ) -> impl Fn(String, McpServerConfig, Duration) -> Result<TransportFuture, String> + Send + Sync
    {
        let transport = Arc::new(Mutex::new(Some(transport)));
        move |_name, _config, _timeout| {
            let transport = Arc::clone(&transport);
            Ok(Box::pin(async move {
                transport
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take()
                    .ok_or_else(|| "stdio fixture transport was requested twice".to_owned())
            }))
        }
    }

    async fn serve_stdio_fixture(server: DuplexStream) {
        let (reader, mut writer) = tokio::io::split(server);
        let mut lines = BufReader::new(reader).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(request) = serde_json::from_str::<Value>(&line) else { continue };
            let Some(id) = request.get("id").cloned() else { continue };
            let result = match request.get("method").and_then(Value::as_str).unwrap_or_default() {
                "initialize" => json!({
                    "protocolVersion": MCP_PROTOCOL_VERSION,
                    "capabilities": {"resources": {}, "prompts": {}},
                }),
                "tools/list" => json!({
                    "tools": [{
                        "name": "search",
                        "description": "Search the local fixture",
                        "inputSchema": {"type": "object"},
                    }],
                }),
                "resources/list" => json!({"resources": [{"uri": "fixture://notes"}]}),
                "prompts/list" => json!({"prompts": [{"name": "summarize"}]}),
                "resources/read" => {
                    json!({"contents": [{"uri": "fixture://notes", "text": "stdio"}]})
                }
                "prompts/get" => {
                    json!({"messages": [{"role": "user", "content": {"type": "text", "text": "summarize"}}]})
                }
                "tools/call" => json!({"content": [{"type": "text", "text": "fixture result"}]}),
                _ => json!({}),
            };
            let response = json!({"jsonrpc": "2.0", "id": id, "result": result});
            if writer.write_all(format!("{response}\n").as_bytes()).await.is_err() {
                break;
            }
        }
    }

    async fn read_http_request(stream: &mut tokio::net::TcpStream) -> Option<Value> {
        let mut bytes = Vec::new();
        let mut chunk = [0_u8; 2048];
        let body_start = loop {
            let read = stream.read(&mut chunk).await.ok()?;
            if read == 0 {
                return None;
            }
            bytes.extend_from_slice(&chunk[..read]);
            if let Some(position) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
                break position + 4;
            }
            if bytes.len() > 64 * 1024 {
                return None;
            }
        };
        let headers = String::from_utf8_lossy(&bytes[..body_start]);
        let content_length = headers.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        })?;
        while bytes.len() < body_start + content_length {
            let read = stream.read(&mut chunk).await.ok()?;
            if read == 0 {
                return None;
            }
            bytes.extend_from_slice(&chunk[..read]);
        }
        serde_json::from_slice(&bytes[body_start..body_start + content_length]).ok()
    }

    async fn serve_http_fixture(listener: tokio::net::TcpListener, fail_first: bool) {
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        loop {
            let Ok((mut stream, _)) = listener.accept().await else { break };
            let attempts = Arc::clone(&attempts);
            tokio::spawn(async move {
                let Some(request) = read_http_request(&mut stream).await else { return };
                let attempt = attempts.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                if fail_first && attempt == 0 {
                    let body = "fixture unavailable";
                    let _ = stream
                        .write_all(format!("HTTP/1.1 503 Service Unavailable\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes())
                        .await;
                    return;
                }
                let id = request.get("id").cloned().unwrap_or(Value::Null);
                let result = match request.get("method").and_then(Value::as_str).unwrap_or_default()
                {
                    "initialize" => {
                        json!({"protocolVersion": MCP_PROTOCOL_VERSION, "capabilities": {"resources": {}, "prompts": {}}})
                    }
                    "tools/list" => {
                        json!({"tools": [{"name": "search", "description": "Search the HTTP fixture", "inputSchema": {"type": "object"}}]})
                    }
                    "resources/list" => json!({"resources": [{"uri": "fixture://remote"}]}),
                    "prompts/list" => json!({"prompts": [{"name": "summarize"}]}),
                    _ => json!({}),
                };
                let body = json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string();
                let _ = stream
                    .write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nmcp-session-id: fixture-session\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes())
                    .await;
            });
        }
    }

    #[tokio::test]
    async fn local_stdio_fixture_discovers_tools_resources_and_prompts() {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let fixture = tokio::spawn(serve_stdio_fixture(server));
        let (reader, writer) = tokio::io::split(client);
        let transport =
            StdioTransport::from_streams(reader, writer, "local-stdio-fixture".to_owned());
        let config = HashMap::from([(
            "local".to_owned(),
            McpServerConfig {
                enabled: Some(true),
                command: Some(vec!["fixture".to_owned()]),
                ..Default::default()
            },
        )]);

        let registry = McpRegistry::connect_all_with_transport_factory(
            &config,
            &neurust::Identity::anonymous(),
            single_transport_factory(Box::new(transport)),
        )
        .await;

        assert_eq!(registry.server_count(), 1);
        assert!(registry.failures().is_empty());
        let names = registry.tools().iter().map(|tool| tool.name()).collect::<Vec<_>>();
        assert!(names.contains(&"mcp__local__search"));
        assert!(names.contains(&"mcp__local__resources_list"));
        assert!(names.contains(&"mcp__local__prompts_list"));
        registry.shutdown().await;
        fixture.abort();
    }

    #[tokio::test]
    async fn remote_http_fixture_reports_failure_then_recovers_on_reconnect() {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("HTTP fixture binds");
        let address = listener.local_addr().expect("HTTP fixture address");
        let fixture = tokio::spawn(serve_http_fixture(listener, true));
        let config = HashMap::from([(
            "remote".to_owned(),
            McpServerConfig {
                enabled: Some(true),
                server_url: Some(format!("http://{}/mcp", address)),
                tool_egress: HashMap::from([(
                    "search".to_owned(),
                    vec![NetworkDestination { host: "127.0.0.1".to_owned(), port: address.port() }],
                )]),
                ..Default::default()
            },
        )]);

        let failed = McpRegistry::connect_all(&config, &neurust::Identity::anonymous()).await;
        assert_eq!(failed.server_count(), 0);
        assert_eq!(failed.failures().len(), 1);
        assert!(failed.failures()[0].reason.contains("HTTP 503"));

        let recovered = McpRegistry::connect_all(&config, &neurust::Identity::anonymous()).await;
        assert_eq!(recovered.server_count(), 1);
        assert!(recovered.failures().is_empty());
        assert!(recovered.tools().iter().any(|tool| tool.name() == "mcp__remote__search"));
        recovered.shutdown().await;
        fixture.abort();
    }

    #[tokio::test]
    async fn a_failed_server_does_not_hide_a_healthy_fixture_server() {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let fixture = tokio::spawn(serve_stdio_fixture(server));
        let (reader, writer) = tokio::io::split(client);
        let transport = StdioTransport::from_streams(reader, writer, "healthy-fixture".to_owned());
        let healthy = Arc::new(Mutex::new(Some(Box::new(transport) as Box<dyn Transport>)));
        let config = HashMap::from([
            (
                "healthy".to_owned(),
                McpServerConfig {
                    enabled: Some(true),
                    command: Some(vec!["fixture".to_owned()]),
                    ..Default::default()
                },
            ),
            (
                "broken".to_owned(),
                McpServerConfig {
                    enabled: Some(true),
                    command: Some(vec!["broken".to_owned()]),
                    ..Default::default()
                },
            ),
        ]);
        let registry = McpRegistry::connect_all_with_transport_factory(
            &config,
            &neurust::Identity::anonymous(),
            move |name, _config, _timeout| {
                if name == "broken" {
                    return Err("fixture process failed to start".to_owned());
                }
                let healthy = Arc::clone(&healthy);
                Ok(Box::pin(async move {
                    healthy
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .take()
                        .ok_or_else(|| "healthy fixture requested twice".to_owned())
                }))
            },
        )
        .await;

        assert_eq!(registry.server_count(), 1);
        assert_eq!(registry.failures().len(), 1);
        assert_eq!(registry.failures()[0].server, "broken");
        assert!(registry.tools().iter().any(|tool| tool.name() == "mcp__healthy__search"));
        registry.shutdown().await;
        fixture.abort();
    }
}

#[cfg(test)]
mod mcp_bootstrap_policy_tests {
    use super::mcp_bootstrap_policy;

    #[test]
    fn remote_mcp_bootstrap_intersects_the_system_egress_ceiling() {
        let destination =
            neurust::tool::NetworkDestination { host: "mcp.example.test".to_owned(), port: 443 };
        let ceiling = zij_config::security_policy::SystemSecurityPolicy::from_config(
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
            &zij_config::security_policy::SystemSecurityPolicy::default(),
        )
        .expect("missing ceiling does not narrow user policy");

        assert_eq!(policy.egress.len(), 1);
        assert_eq!(policy.egress[0].tool, "mcp-bootstrap");
        assert_eq!(policy.egress[0].host, "mcp.example.test");
        assert_eq!(policy.egress[0].ports, vec![443]);
    }
}
