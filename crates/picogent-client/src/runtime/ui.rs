use crate::daemon::workspace_config_snapshot;
use neurust::command::Command;
use neurust::config::Config;
use neurust::session::{discover_commands, discover_skills};
use neurust::skill::Skill;
use picogent_engine::config_model::ConfigWalk;
use picogent_engine::settings::Settings;
use std::path::PathBuf;
use std::sync::Arc;

/// Configuration and workspace metadata used by interactive frontends.
///
/// It has no session manager, store, permission service, provider registry, or
/// MCP connection. Those remain owned by the daemon.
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
