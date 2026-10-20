//! Wiring shared by the TUI: one config, one store, one bus, one manager.

use picogent_engine::bus::Bus;
use picogent_engine::catalog::Catalog;
use picogent_engine::config::Config;
use picogent_engine::mcp::McpRegistry;
use picogent_engine::permission::{Mode, Permissions};
use picogent_engine::provider::registry::Registry;
use picogent_engine::registry::ToolEdit;
use picogent_engine::session::{SessionManager, discover_commands, discover_skills};
use picogent_engine::tool::ToolRegistry as Tools;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::Mutex;

pub struct Runtime {
    pub cwd: PathBuf,
    pub store: Arc<picogent_store::Store>,
    pub bus: Bus,
    pub manager: SessionManager,
    pub permissions: Arc<Permissions>,
    /// Resolved interface preferences, kept rather than re-read.
    ///
    /// The config used to be loaded, used to wire the store and MCP servers,
    /// and then dropped — which is why every `tui.*` field was dead. Holding
    /// the resolved form means the event loop can enable or disable the mouse
    /// before it enters the terminal, which is the only moment the choice
    /// matters.
    pub settings: crate::settings::Settings,
    /// Settings values that were present but not understood.
    ///
    /// Surfaced rather than swallowed: a `"sidebar": "narrow"` that silently
    /// became `"auto"` would leave the user hunting for a setting that reads as
    /// set and does nothing.
    pub settings_problems: Vec<String>,
    /// The live MCP connections.
    ///
    /// Behind a mutex rather than a plain field because a reload swaps it —
    /// and the connections it drops must stay alive until then, because the
    /// tools they exposed still need them to run.
    pub mcp: Arc<Mutex<Arc<McpRegistry>>>,
    /// The tool registry every session reads. Edits land here; sessions hold
    /// the same handle, so they see them without being rebuilt.
    pub tools: Arc<Tools>,
    /// Skills discovered for this workspace, and what `/skills` lists.
    ///
    /// Behind a mutex for the same reason as `mcp`: `/reload` replaces the whole
    /// list, and the picker reads it from a synchronous key handler. The lock is
    /// held only to clone a `Vec` out, never across an await, so the picker always
    /// sees one coherent list rather than a set changing under it.
    pub skills: Arc<std::sync::Mutex<Vec<picogent_engine::skill::Skill>>>,
    /// User-defined commands, and what `/commands` lists.
    ///
    /// Same shape and same reason as `skills`: re-read on `/reload`, because a
    /// user who just wrote a command file should not have to restart to use it.
    pub commands: Arc<std::sync::Mutex<Vec<picogent_engine::command::Command>>>,
}

impl Runtime {
    pub async fn new(cwd: PathBuf) -> Result<Self, String> {
        let store = picogent_store::Store::open(picogent_engine::paths::database())
            .map_err(|err| err.to_string())?;
        Self::with_store(cwd, store).await
    }

    /// Builds a runtime over an existing store, so tests can inject one.
    pub async fn with_store(cwd: PathBuf, store: picogent_store::Store) -> Result<Self, String> {
        let config = Config::load(&cwd)?;
        let (settings, settings_problems) = crate::settings::Settings::from_config(&config);
        for problem in &settings_problems {
            tracing::warn!(target: "picogent::tui", "{problem}");
        }
        let store = Arc::new(store);
        let bus = Bus::with_store(4096, Arc::clone(&store));
        let project =
            store.ensure_project(&cwd.to_string_lossy()).map_err(|err| err.to_string())?;
        // The TUI answers permission prompts, so it starts in prompt mode.
        let permissions = Arc::new(Permissions::new(
            &config,
            &project,
            &cwd.to_string_lossy(),
            Mode::Prompt,
            bus.clone(),
            Arc::clone(&store),
        ));

        let mcp = Arc::new(Mutex::new(Arc::new(McpRegistry::connect_all(&config.mcp).await)));
        let tools = register_mcp_tools(&mcp.lock().await.clone());
        let skills = Arc::new(std::sync::Mutex::new(discover_skills(&cwd, &cwd)));
        register_skill_tool(&tools, &skills);
        let commands = Arc::new(std::sync::Mutex::new(discover_commands(&cwd, &cwd)));

        let manager = SessionManager::new(
            Arc::new(config.clone()),
            Arc::clone(&store),
            bus.clone(),
            Arc::new(Registry::build(&config, Catalog::bundled())),
            Arc::clone(&tools),
            Arc::clone(&permissions),
            cwd.clone(),
            cwd.clone(),
        );
        // The TUI is the front end that can answer a `question`, so it opts in.
        // The channel starts unanswerable and every front end has to say it can
        // take questions, because the failure for forgetting is a headless run
        // parked on a prompt nobody will ever read.
        manager.interaction.set_answerable(true);
        Ok(Runtime {
            cwd,
            store,
            bus,
            manager,
            permissions,
            settings,
            settings_problems,
            mcp,
            tools,
            skills,
            commands,
        })
    }

    pub fn project_id(&self) -> Result<String, String> {
        self.store.ensure_project(&self.cwd.to_string_lossy()).map_err(|err| err.to_string())
    }

    /// A snapshot of the skills discovered for this workspace.
    ///
    /// Cloned rather than borrowed because the caller outlives the lock: the
    /// picker holds its list across frames, and holding a `MutexGuard` in `App`
    /// would make a `/reload` deadlock the event loop from the drawing side.
    #[must_use]
    pub fn skills(&self) -> Vec<picogent_engine::skill::Skill> {
        self.skills.lock().unwrap_or_else(|err| err.into_inner()).clone()
    }

    /// A snapshot of the user-defined commands for this workspace.
    #[must_use]
    pub fn commands(&self) -> Vec<picogent_engine::command::Command> {
        self.commands.lock().unwrap_or_else(|err| err.into_inner()).clone()
    }

    /// Recent sessions, newest first.
    #[must_use]
    pub fn sessions(&self, limit: usize) -> Vec<picogent_store::Session> {
        let Ok(project) = self.project_id() else { return Vec::new() };
        self.store.sessions(&project, limit).unwrap_or_default()
    }

    /// Reopens sessions whose execution a previous process left mid-turn.
    ///
    /// Called once at startup. The caller decides how to surface each outcome —
    /// recovery's limits (it does not replay the interrupted model call) belong
    /// where the user can see them.
    pub async fn recover(&self) -> Result<Vec<picogent_engine::session::Recovery>, String> {
        self.manager.recover().await.map_err(|err| err.to_string())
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
    pub async fn reload(&self) -> Result<picogent_engine::registry::ReloadReport, String> {
        let config = Config::load(&self.cwd).map_err(|err| err.to_string())?;
        Ok(self
            .apply_reload(&config, picogent_engine::session::discover_skills(&self.cwd, &self.cwd))
            .await)
    }

    /// The reload itself, with discovery passed in rather than done here, so a
    /// test can drive it without a config on disk.
    async fn apply_reload(
        &self,
        config: &Config,
        skills: Vec<picogent_engine::skill::Skill>,
    ) -> picogent_engine::registry::ReloadReport {
        let before = picogent_engine::registry::tool_names(&self.tools.scope());

        // Remove first, or a reload is a union of everything ever configured and
        // never a subtraction. Skills go with the MCP tools so a `SKILL.md` that
        // was deleted stops being offered — overwriting the tool would leave the
        // previous list in place whenever the new discovery found nothing.
        self.tools.register(ToolEdit::Apply(Arc::new(picogent_engine::registry::remove_mcp_tools)));
        *self.skills.lock().unwrap_or_else(|err| err.into_inner()) = skills;
        *self.commands.lock().unwrap_or_else(|err| err.into_inner()) =
            discover_commands(&self.cwd, &self.cwd);
        register_skill_tool(&self.tools, &self.skills);

        let reconnected = McpRegistry::connect_all(&config.mcp).await;
        let mut report = picogent_engine::registry::ReloadReport {
            reconnected: reconnected.server_names(),
            failed: reconnected
                .failures()
                .iter()
                .map(|failure| (failure.server.clone(), failure.reason.clone()))
                .collect(),
            ..Default::default()
        };
        for tool in reconnected.tools() {
            self.tools.register(ToolEdit::add(tool));
        }

        // The previous connections are replaced, not kept: their tools have been
        // removed from the registry and would otherwise be unreachable ghosts
        // still holding child processes open.
        let stale = {
            let mut slot = self.mcp.lock().await;
            std::mem::replace(&mut *slot, Arc::new(reconnected))
        };
        tokio::spawn(async move { stale.shutdown().await });

        let after = picogent_engine::registry::tool_names(&self.tools.scope());
        report.removed = before.iter().filter(|name| !after.contains(name)).cloned().collect();
        report.tools = after;
        report
    }
}

/// Registers every tool a connected MCP server offers into a fresh registry.
///
/// Not a constructor argument: tools arrive after startup, and a later
/// `/reload` must be able to add and remove them without a new registry.
#[must_use]
pub fn register_mcp_tools(mcp: &McpRegistry) -> Arc<Tools> {
    let tools = Arc::new(Tools::builtin());
    for tool in mcp.tools() {
        tools.register(ToolEdit::add(tool));
    }
    tools
}

/// Registers the `skill` tool, if this workspace has any skills.
///
/// An edit rather than a built-in, because the set is per-workspace and changes
/// under `/reload`. `ToolEdit::Add` replaces a tool of the same name in place, so
/// re-registering refreshes the list rather than stacking copies that shadow each
/// other.
///
/// Removed first either way: a workspace whose skills were all deleted must stop
/// advertising the tool, and adding nothing over a stale `skill` entry would leave
/// the previous list callable.
fn register_skill_tool(
    tools: &Tools,
    skills: &Arc<std::sync::Mutex<Vec<picogent_engine::skill::Skill>>>,
) {
    tools.register(ToolEdit::Remove("skill"));
    let skills = skills.lock().unwrap_or_else(|err| err.into_inner()).clone();
    if !skills.is_empty() {
        tools.register(ToolEdit::Add(Arc::new(picogent_engine::tool::skill::SkillTool::new(
            skills,
        ))));
    }
}
