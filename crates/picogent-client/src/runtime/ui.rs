use crate::daemon::workspace_config_snapshot;
use neurust::command::Command;
use neurust::config::Config;
use neurust::session::{discover_commands, discover_skills};
use neurust::skill::Skill;
use picogent_engine::config_model::ConfigWalk;
use picogent_engine::settings::Settings;
use std::path::PathBuf;
use std::sync::Arc;

const MODEL_CATALOG_MAX_AGE_SECS: u64 = 7 * 24 * 60 * 60;

/// Configuration and workspace metadata used by interactive frontends.
///
/// It has no session manager, store, permission service, provider registry, or
/// MCP connection. Those remain owned by the daemon.
pub struct UiRuntime {
    pub cwd: PathBuf,
    pub identity: Arc<neurust::Identity>,
    pub config_walk: std::sync::Mutex<ConfigWalk>,
    settings: std::sync::RwLock<Settings>,
    model_catalog: std::sync::RwLock<Arc<neurust::catalog::Catalog>>,
    pub settings_problems: Vec<String>,
    skills: std::sync::RwLock<Vec<Skill>>,
    commands: std::sync::RwLock<Vec<Command>>,
}

impl UiRuntime {
    /// Builds a frontend workspace view from the daemon's redacted config.
    ///
    /// # Errors
    ///
    /// Returns an error if the daemon cannot provide configuration or local
    /// workspace metadata cannot be read.
    pub async fn new(cwd: PathBuf) -> Result<Self, String> {
        let identity = Arc::new(picogent_engine::identity::identity());
        let snapshot = workspace_config_snapshot(&cwd).await?;
        let mut config_walk = ConfigWalk::load_client(&identity, &cwd)?;
        config_walk.merge_daemon_system_layer(&snapshot, &identity)?;
        config_walk.redact_for_presentation()?;
        let config = config_walk.structured.clone();
        let (settings, settings_problems) = Settings::from_config(&config);
        let model_catalog = load_model_catalog(&identity);
        let skills = discover_skills(&cwd, &cwd, &identity);
        let commands = discover_commands(&cwd, &cwd, &identity);
        Ok(Self {
            cwd,
            identity,
            config_walk: std::sync::Mutex::new(config_walk),
            settings: std::sync::RwLock::new(settings),
            model_catalog: std::sync::RwLock::new(Arc::new(model_catalog)),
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

    #[must_use]
    pub fn model_catalog(&self) -> Arc<neurust::catalog::Catalog> {
        Arc::clone(&self.model_catalog.read().unwrap_or_else(|error| error.into_inner()))
    }

    /// Persists and installs a catalog returned by the daemon refresh operation.
    ///
    /// # Errors
    ///
    /// Returns an error if the user cache cannot be updated.
    pub fn install_model_catalog(&self, catalog: neurust::catalog::Catalog) -> Result<(), String> {
        let cache_dir = self.identity.paths().cache_dir.join("models");
        catalog.write_cache(&cache_dir).map_err(|error| error.to_string())?;
        *self.model_catalog.write().map_err(|_| "model catalog is unavailable".to_string())? =
            Arc::new(catalog);
        Ok(())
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

    /// Refreshes this client's view after the daemon reloads workspace state.
    ///
    /// # Errors
    ///
    /// Returns an error if the daemon snapshot or local metadata cannot be read.
    pub async fn refresh(&self) -> Result<Settings, String> {
        let snapshot = workspace_config_snapshot(&self.cwd).await?;
        let mut walk = ConfigWalk::load_client(&self.identity, &self.cwd)?;
        walk.merge_daemon_system_layer(&snapshot, &self.identity)?;
        walk.redact_for_presentation()?;
        let config = walk.structured.clone();
        let settings = Settings::from_config(&config).0;
        let model_catalog = Arc::new(load_model_catalog(&self.identity));
        let skills = discover_skills(&self.cwd, &self.cwd, &self.identity);
        let commands = discover_commands(&self.cwd, &self.cwd, &self.identity);
        *self.config_walk.lock().map_err(|_| "workspace config is unavailable".to_string())? = walk;
        *self.skills.write().map_err(|_| "workspace skills are unavailable".to_string())? = skills;
        *self.commands.write().map_err(|_| "workspace commands are unavailable".to_string())? =
            commands;
        *self.settings.write().map_err(|_| "UI settings are unavailable".to_string())? =
            settings.clone();
        *self.model_catalog.write().map_err(|_| "model catalog is unavailable".to_string())? =
            model_catalog;
        Ok(settings)
    }
}

fn load_model_catalog(identity: &neurust::Identity) -> neurust::catalog::Catalog {
    neurust::catalog::Catalog::load_cached(
        &identity.paths().cache_dir.join("models"),
        MODEL_CATALOG_MAX_AGE_SECS,
    )
}
