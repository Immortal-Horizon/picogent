//! Wiring shared by the TUI: one config, one store, one bus, one manager.

use picogent_core::bus::Bus;
use picogent_core::catalog::Catalog;
use picogent_core::config::Config;
use picogent_core::permission::{Mode, Permissions};
use picogent_core::provider::registry::Registry;
use picogent_core::session::SessionManager;
use picogent_core::tool::ToolRegistry;
use std::path::PathBuf;
use std::sync::Arc;

pub struct Runtime {
    pub cwd: PathBuf,
    pub store: Arc<picogent_store::Store>,
    pub bus: Bus,
    pub manager: SessionManager,
    pub permissions: Arc<Permissions>,
    /// Tools offered by configured MCP servers.
    pub mcp: Arc<picogent_core::mcp::McpRegistry>,
}

impl Runtime {
    pub async fn new(cwd: PathBuf) -> Result<Self, String> {
        let store = picogent_store::Store::open(picogent_core::paths::database())
            .map_err(|err| err.to_string())?;
        Self::with_store(cwd, store).await
    }

    /// Builds a runtime over an existing store, so tests can inject one.
    pub async fn with_store(cwd: PathBuf, store: picogent_store::Store) -> Result<Self, String> {
        let config = Config::load(&cwd)?;
        let store = Arc::new(store);
        let bus = Bus::with_store(4096, Arc::clone(&store));
        let project = store
            .ensure_project(&cwd.to_string_lossy())
            .map_err(|err| err.to_string())?;
        // The TUI answers permission prompts, so it starts in prompt mode.
        let permissions = Arc::new(Permissions::new(
            &config,
            &project,
            &cwd.to_string_lossy(),
            Mode::Prompt,
            bus.clone(),
            Arc::clone(&store),
        ));
        let mcp = Arc::new(picogent_core::mcp::McpRegistry::connect_all(&config.mcp).await);
        let manager = SessionManager::new(
            Arc::new(config.clone()),
            Arc::clone(&store),
            bus.clone(),
            Arc::new(Registry::build(&config, Catalog::bundled())),
            Arc::new(ToolRegistry::builtin().with_mcp(&mcp)),
            Arc::clone(&permissions),
            cwd.clone(),
            cwd.clone(),
        );
        Ok(Runtime { cwd, store, bus, manager, permissions, mcp })
    }

    /// Reopens sessions whose execution a previous process left mid-turn.
    ///
    /// Called once at startup. The caller decides how to surface each outcome —
    /// recovery's limits (it does not replay the interrupted model call) belong
    /// where the user can see them.
    pub async fn recover(&self) -> Result<Vec<picogent_core::session::Recovery>, String> {
        self.manager.recover().await.map_err(|err| err.to_string())
    }

    pub fn project_id(&self) -> Result<String, String> {
        self.store
            .ensure_project(&self.cwd.to_string_lossy())
            .map_err(|err| err.to_string())
    }

    /// Recent sessions, newest first.
    pub fn sessions(&self, limit: usize) -> Vec<picogent_store::Session> {
        let Ok(project) = self.project_id() else { return Vec::new() };
        self.store.sessions(&project, limit).unwrap_or_default()
    }
}