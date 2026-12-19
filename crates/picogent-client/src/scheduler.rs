//! User-scoped scheduled-task operations over the local daemon.

use serde::Deserialize;
use std::collections::BTreeMap;

/// A client handle for the current OS user's scheduled tasks.
///
/// Task configuration lives in the user's config directory, so scheduler
/// operations are user-scoped rather than tied to a workspace handle.
#[derive(Clone, Copy, Debug, Default)]
pub struct UserClient;

impl UserClient {
    /// Creates a handle for the current OS user.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    /// Reads active task schedules and recent run outcomes.
    ///
    /// The response also reports whether `tasks.toml` has unapplied changes.
    #[cfg(any(unix, windows))]
    pub async fn schedule_status(&self) -> Result<ScheduleStatus, String> {
        let value = crate::daemon::schedule_status_data().await?;
        serde_json::from_value(value)
            .map_err(|error| format!("daemon returned invalid schedule status: {error}"))
    }

    /// Activates the current user's `tasks.toml` through the daemon.
    #[cfg(any(unix, windows))]
    pub async fn reload_schedules(&self) -> Result<ScheduleReload, String> {
        let value = crate::daemon::schedule_reload_data().await?;
        serde_json::from_value(value)
            .map_err(|error| format!("daemon returned invalid schedule reload result: {error}"))
    }
}

/// A point-in-time report for the active per-user task generation.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct ScheduleStatus {
    pub generation: u64,
    pub enabled_tasks: u64,
    pub verified_worker_backend_available: bool,
    pub worker_backend_error: Option<String>,
    #[serde(default)]
    pub tasks: Vec<ScheduleTaskStatus>,
    #[serde(default)]
    pub recent_runs: Vec<ScheduleRunStatus>,
    pub reload_required: bool,
    pub candidate_error: Option<String>,
    #[serde(default)]
    pub hardlink_override_tasks: Vec<String>,
    pub last_error: Option<String>,
}

/// The status of one scheduled task without exposing its prompt or grants.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct ScheduleTaskStatus {
    pub id: String,
    pub enabled: bool,
    pub workspace: String,
    pub cron: String,
    pub timezone: String,
    pub next_fire_utc_ms: Option<i64>,
    pub allow_hardlink_writes: bool,
    #[serde(default)]
    pub sandbox_modes: BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    pub sensitive_read_tools: Vec<String>,
    pub platform_profile_warning: Option<String>,
    pub openbsd_profile_warning: Option<String>,
}

/// A recent scheduled run outcome.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct ScheduleRunStatus {
    pub id: String,
    pub task_id: String,
    pub generation: u64,
    pub occurrence_utc_ms: i64,
    pub state: String,
    pub created_at_ms: i64,
    pub error: Option<String>,
}

/// The result of activating a task configuration generation.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct ScheduleReload {
    pub generation: u64,
    pub enabled_tasks: u64,
    #[serde(default)]
    pub hardlink_override_tasks: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schedule_status_deserializes_daemon_status_without_private_policy_data() {
        let status: ScheduleStatus = serde_json::from_value(serde_json::json!({
            "generation": 4,
            "enabled_tasks": 1,
            "verified_worker_backend_available": true,
            "worker_backend_error": null,
            "tasks": [{
                "id": "daily-review",
                "enabled": true,
                "workspace": "C:/work/project",
                "cron": "0 9 * * *",
                "timezone": "UTC",
                "next_fire_utc_ms": 1234,
                "allow_hardlink_writes": false,
                "sandbox_modes": {},
                "sensitive_read_tools": [],
                "platform_profile_warning": null,
                "openbsd_profile_warning": null
            }],
            "recent_runs": [{
                "id": "run-1",
                "task_id": "daily-review",
                "generation": 4,
                "occurrence_utc_ms": 1000,
                "state": "completed",
                "created_at_ms": 1001,
                "error": null
            }],
            "reload_required": false,
            "candidate_error": null,
            "hardlink_override_tasks": [],
            "last_error": null
        }))
        .expect("typed schedule status");

        assert_eq!(status.generation, 4);
        assert_eq!(status.tasks[0].id, "daily-review");
        assert_eq!(status.recent_runs[0].state, "completed");
    }

    #[test]
    fn schedule_status_accepts_partial_error_report() {
        let status: ScheduleStatus = serde_json::from_value(serde_json::json!({
            "generation": 4,
            "enabled_tasks": 0,
            "verified_worker_backend_available": false,
            "worker_backend_error": "sandbox unavailable",
            "reload_required": true,
            "last_error": "store unavailable"
        }))
        .expect("partial daemon status");

        assert!(status.tasks.is_empty());
        assert!(status.recent_runs.is_empty());
        assert_eq!(status.last_error.as_deref(), Some("store unavailable"));
    }

    #[test]
    fn schedule_reload_deserializes_activation_result() {
        let reload: ScheduleReload = serde_json::from_value(serde_json::json!({
            "generation": 5,
            "enabled_tasks": 2,
            "hardlink_override_tasks": ["nightly"],
        }))
        .expect("typed schedule reload result");

        assert_eq!(reload.generation, 5);
        assert_eq!(reload.enabled_tasks, 2);
        assert_eq!(reload.hardlink_override_tasks, ["nightly"]);
    }
}
