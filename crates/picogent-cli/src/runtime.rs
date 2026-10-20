//! Process-wide wiring shared by every CLI command.
//!
//! One config, one store handle, one event bus. Commands must not open their
//! own database: two handles mean two databases, and saved permissions or
//! sessions written through one are invisible to the other.

use picogent_engine::bus::Bus;
use picogent_engine::catalog::Catalog;
use picogent_engine::config::Config;
use picogent_engine::permission::{Mode, Permissions};
use picogent_engine::provider::registry::Registry;
use picogent_engine::session::SessionManager;
use picogent_engine::tool::ToolRegistry;
use std::path::PathBuf;
use std::sync::Arc;

pub struct Runtime {
    pub cwd: PathBuf,
    pub config: Config,
    pub store: Arc<picogent_store::Store>,
    pub bus: Bus,
    /// Tools offered by configured MCP servers. Empty when none are configured.
    pub mcp: Arc<picogent_engine::mcp::McpRegistry>,
}

impl Runtime {
    /// Loads configuration, opens the on-disk database, and connects to any
    /// configured MCP servers.
    ///
    /// Configuration errors are fatal rather than silently defaulted: running
    /// with a different ruleset than the user wrote is worse than not starting.
    /// A server that will not start is *not* fatal — but it is reported, so a
    /// capability the model can see is never one that quietly does nothing.
    pub async fn new(cwd: PathBuf) -> Result<Self, String> {
        let config = Config::load(&cwd)?;
        let path = picogent_engine::paths::database();
        let store = Arc::new(picogent_store::Store::open(&path).map_err(|err| err.to_string())?);
        // One store handle shared by the bus and the session manager.
        let bus = Bus::with_store(4096, Arc::clone(&store));
        let mcp = Arc::new(picogent_engine::mcp::McpRegistry::connect_all(&config.mcp).await);
        Ok(Runtime { cwd, config, store, bus, mcp })
    }

    pub fn project_id(&self) -> Result<String, String> {
        self.store.ensure_project(&self.cwd.to_string_lossy()).map_err(|err| err.to_string())
    }

    /// Reopens sessions whose execution was cut off by a crash or shutdown.
    ///
    /// Run once per process before anything can start a turn. Recovery is
    /// honest about its limits: it resolves the indeterminate state and reopens
    /// the session, but it does not replay the interrupted model call, because
    /// that request was never recorded.
    pub async fn recover(
        &self,
        mode: Mode,
    ) -> Result<Vec<picogent_engine::session::Recovery>, String> {
        self.session_manager(mode).recover().await.map_err(|err| err.to_string())
    }

    /// Builds a session manager that shares this runtime's store and bus.
    pub fn session_manager(&self, mode: Mode) -> SessionManager {
        let permissions = Arc::new(Permissions::new(
            &self.config,
            &self.project_id().unwrap_or_else(|_| "prj_cli".to_string()),
            &self.cwd.to_string_lossy(),
            mode,
            self.bus.clone(),
            Arc::clone(&self.store),
        ));
        let skills = picogent_engine::session::discover_skills(&self.cwd, &self.cwd);
        let tools = register_mcp_tools(&self.mcp, &self.config, Some(self.consent_gate()), skills);
        SessionManager::new(
            Arc::new(self.config.clone()),
            Arc::clone(&self.store),
            self.bus.clone(),
            Arc::new(Registry::build(&self.config, Catalog::bundled())),
            tools,
            permissions,
            self.cwd.clone(),
            self.cwd.clone(),
        )
    }

    /// The gate that decides whether a query may leave the machine, and remembers
    /// the answer across sessions.
    pub fn consent_gate(&self) -> Arc<picogent_engine::search::consent::ConsentGate> {
        Arc::new(picogent_engine::search::consent::ConsentGate::new(
            Some(Arc::clone(&self.store)),
            self.config.websearch.consent,
        ))
    }

    /// Servers that could not be reached, as one line each.
    pub fn mcp_failures(&self) -> Vec<String> {
        self.mcp.failures().iter().map(|failure| failure.to_string()).collect()
    }

    /// The model a run will use, for display purposes.
    pub fn describe_model(&self, options: &crate::commands::run::RunOptions) -> String {
        options
            .model
            .clone()
            .or_else(|| self.config.model.clone())
            .or_else(|| {
                picogent_engine::provider::registry::default_model(&self.config, Catalog::bundled())
                    .map(|model| model.to_string_ref())
            })
            .unwrap_or_else(|| {
                "none configured (set `model` or export a provider API key)".to_string()
            })
    }
}

/// Registers every tool a connected MCP server offers into a fresh registry.
///
/// Not a constructor argument: tools arrive after startup, and a later reload
/// must be able to add and remove them without a new registry.
fn register_mcp_tools(
    mcp: &picogent_engine::mcp::McpRegistry,
    config: &picogent_engine::Config,
    consent: Option<Arc<picogent_engine::search::consent::ConsentGate>>,
    skills: Vec<picogent_engine::skill::Skill>,
) -> Arc<ToolRegistry> {
    let tools = Arc::new(ToolRegistry::from_config_with_consent(config, consent));
    for tool in mcp.tools() {
        tools.register(picogent_engine::registry::ToolEdit::add(tool));
    }
    // A headless run needs this as much as the TUI does. Without it the system
    // prompt carries a catalog telling the model to call a `skill` tool it does
    // not have — the worst kind of prompt: an instruction to use a capability
    // the model can see missing.
    if !skills.is_empty() {
        tools.register(picogent_engine::registry::ToolEdit::Add(Arc::new(
            picogent_engine::tool::skill::SkillTool::new(skills),
        )));
    }
    tools
}
