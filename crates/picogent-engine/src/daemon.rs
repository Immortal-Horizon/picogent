//! The per-user local daemon endpoint.
//!
//! The per-user local RPC endpoint. Requests and responses use length-prefixed
//! JSON frames so later operations can share the same transport.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;

const PROTOCOL_VERSION: u16 = 1;
const MAX_REQUEST_BYTES: usize = 3 * 1024 * 1024;
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    protocol: u16,
    operation: String,
    #[serde(default)]
    workspace: Option<String>,
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    session: Option<String>,
    #[serde(default)]
    after: Option<i64>,
    #[serde(default)]
    data: serde_json::Value,
    #[serde(default)]
    client_config: Option<crate::config_model::ConfigSnapshot>,
    #[serde(default)]
    client_configs: Vec<ClientWorkspaceConfig>,
}

#[derive(Clone, Serialize, Deserialize)]
struct ClientWorkspaceConfig {
    workspace: String,
    snapshot: crate::config_model::ConfigSnapshot,
}

#[derive(Serialize, Deserialize)]
struct StoredWorkspaceConfig {
    version: u8,
    workspace: PathBuf,
    snapshot: crate::config_model::ConfigSnapshot,
}

#[derive(Serialize, Deserialize)]
struct Response {
    protocol: u16,
    status: String,
    version: String,
    pid: u32,
    #[serde(default)]
    data: serde_json::Value,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentSummary {
    pub id: String,
    pub name: String,
    pub selectable: bool,
    pub tools: std::collections::HashMap<String, bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ShellChunk {
    pub text: String,
    pub cursor: u64,
    pub remaining: u64,
    pub outcome: neurust::shell::Outcome,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SessionSearchHit {
    pub session_id: String,
    pub session_title: Option<String>,
    pub message_id: String,
    pub role: String,
    pub created_at: i64,
    pub excerpt: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DelegationStatus {
    Running,
    Succeeded,
    Failed,
    Interrupted,
    Idle,
    Unknown,
}

impl DelegationStatus {
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Interrupted => "interrupted",
            Self::Idle => "idle",
            Self::Unknown => "unknown",
        }
    }
}

/// A child session together with its current or most recent execution state.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DelegationSummary {
    #[serde(flatten)]
    pub session: neurust_store::Session,
    pub status: DelegationStatus,
}

struct DaemonState {
    identity: Arc<neurust::Identity>,
    owner_uid: Option<u32>,
    store: Arc<neurust_store::Store>,
    buses: tokio::sync::Mutex<std::collections::HashMap<PathBuf, neurust::bus::Bus>>,
    runtimes: tokio::sync::Mutex<
        std::collections::HashMap<
            PathBuf,
            Arc<tokio::sync::OnceCell<Arc<crate::runtime::Runtime>>>,
        >,
    >,
    runtime_gate: tokio::sync::RwLock<()>,
    revoked_workspaces: tokio::sync::Mutex<std::collections::HashSet<PathBuf>>,
    workspace_configs:
        tokio::sync::Mutex<std::collections::HashMap<PathBuf, crate::config_model::ConfigSnapshot>>,
    credential_broker: tokio::sync::Mutex<Option<Arc<crate::credential_broker::BrokerClient>>>,
    tasks: tokio::sync::RwLock<TaskSnapshot>,
}

/// Identity captured from the operating system on an accepted IPC connection.
/// It is deliberately not serializable and never comes from `Request`.
#[cfg(unix)]
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct PrincipalId(u32);

/// Per-user state table used by the system service. Every value owns a distinct
/// store, scheduler snapshot, runtime cache, and workspace event streams.
#[cfg(unix)]
struct UserStateRegistry {
    state_root: PathBuf,
    states: tokio::sync::Mutex<std::collections::HashMap<PrincipalId, Arc<DaemonState>>>,
}

#[cfg(any(unix, test))]
fn startup_admitted_uids(
    members: &[(u32, PathBuf)],
    service_uid: u32,
) -> std::collections::HashSet<u32> {
    let mut uids = members.iter().map(|(uid, _)| *uid).collect::<std::collections::HashSet<_>>();
    uids.insert(service_uid);
    uids.insert(0);
    uids
}

#[cfg(unix)]
impl UserStateRegistry {
    fn new(state_root: PathBuf) -> Self {
        Self { state_root, states: tokio::sync::Mutex::default() }
    }

    async fn state_for(
        &self,
        principal: PrincipalId,
        home: PathBuf,
    ) -> Result<(Arc<DaemonState>, bool), String> {
        let mut states = self.states.lock().await;
        if let Some(state) = states.get(&principal) {
            return Ok((Arc::clone(state), false));
        }
        let user_root = self.state_root.join("users").join(principal.0.to_string());
        prepare_user_state_directory(&self.state_root, &user_root)?;
        let identity = Arc::new(crate::identity::system_user_identity_at(home, user_root));
        let state = Arc::new(DaemonState::new_with_principal(identity, Some(principal.0))?);
        states.insert(principal, Arc::clone(&state));
        Ok((state, true))
    }

    async fn all(&self) -> Vec<Arc<DaemonState>> {
        self.states.lock().await.values().cloned().collect()
    }
}

#[cfg(unix)]
fn prepare_user_state_directory(
    root: &std::path::Path,
    user_root: &std::path::Path,
) -> Result<(), String> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let root_metadata = std::fs::symlink_metadata(root)
        .map_err(|error| format!("cannot inspect system state root {}: {error}", root.display()))?;
    // SAFETY: `geteuid` takes no pointers and returns this daemon's effective UID.
    let service_uid = unsafe { libc::geteuid() };
    if !root_metadata.file_type().is_dir()
        || root_metadata.uid() != service_uid
        || root_metadata.mode() & 0o022 != 0
    {
        return Err(format!("refusing unsafe system state root {}", root.display()));
    }

    let users_root = root.join("users");
    std::fs::create_dir_all(&users_root).map_err(|error| {
        format!("cannot create user state directory {}: {error}", users_root.display())
    })?;
    for directory in [users_root.as_path(), user_root] {
        std::fs::create_dir_all(directory).map_err(|error| {
            format!("cannot create user state directory {}: {error}", directory.display())
        })?;
        let metadata = std::fs::symlink_metadata(directory).map_err(|error| {
            format!("cannot inspect user state directory {}: {error}", directory.display())
        })?;
        if !metadata.file_type().is_dir() || metadata.uid() != service_uid {
            return Err(format!("refusing unsafe user state directory {}", directory.display()));
        }
        std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700)).map_err(
            |error| format!("cannot protect user state directory {}: {error}", directory.display()),
        )?;
    }
    Ok(())
}

#[cfg(unix)]
fn verify_workspace_owner(workspace: &std::path::Path, expected_uid: u32) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;

    let metadata = std::fs::metadata(workspace)
        .map_err(|error| format!("cannot inspect workspace {}: {error}", workspace.display()))?;
    if metadata.uid() != expected_uid {
        return Err(format!(
            "workspace {} is not owned by authenticated user {expected_uid}",
            workspace.display()
        ));
    }
    Ok(())
}

fn canonical_workspace_path(workspace: &str) -> Result<PathBuf, String> {
    let workspace = std::fs::canonicalize(workspace)
        .map_err(|error| format!("cannot resolve workspace `{workspace}`: {error}"))?;
    #[cfg(windows)]
    let workspace = {
        let value = workspace.to_string_lossy();
        if let Some(unc) = value.strip_prefix("\\\\?\\UNC\\") {
            PathBuf::from(format!("\\\\{unc}"))
        } else if let Some(drive) = value.strip_prefix("\\\\?\\")
            && drive.as_bytes().get(1) == Some(&b':')
        {
            PathBuf::from(drive)
        } else {
            workspace
        }
    };
    Ok(workspace)
}

struct TaskSnapshot {
    generation: u64,
    config: crate::scheduled_tasks::TaskFile,
    last_error: Option<String>,
}

fn task_definitions(
    config: &crate::scheduled_tasks::TaskFile,
    after_utc_ms: i64,
) -> Result<Vec<neurust_store::scheduled_tasks::Definition>, String> {
    let mut instruction_bytes = 0_usize;
    for task in config.tasks.iter().filter(|task| task.enabled) {
        let instructions = load_live_task_instructions(task)?;
        instruction_bytes = instruction_bytes.saturating_add(
            instructions.iter().map(|instruction| instruction.content.len()).sum::<usize>(),
        );
        if instruction_bytes > crate::scheduled_tasks::MAX_TASK_INSTRUCTION_BYTES {
            return Err(format!(
                "task instruction files exceed the {} byte total limit",
                crate::scheduled_tasks::MAX_TASK_INSTRUCTION_BYTES
            ));
        }
    }
    config
        .tasks
        .iter()
        .map(|task| {
            Ok(neurust_store::scheduled_tasks::Definition {
                id: task.id.clone(),
                enabled: task.enabled,
                config_json: serde_json::to_string(&crate::scheduled_tasks::StoredTask {
                    task: task.clone(),
                    instruction_files: Vec::new(),
                })
                .map_err(|err| err.to_string())?,
                next_fire_utc: crate::scheduled_tasks::next_fire_utc(task, after_utc_ms)?,
            })
        })
        .collect()
}

fn load_live_task_instructions(
    task: &crate::scheduled_tasks::TaskDefinition,
) -> Result<Vec<neurust::instructions::Instruction>, String> {
    use crate::scheduled_tasks::{MAX_TASK_INSTRUCTION_BYTES, MAX_TASK_INSTRUCTION_FILE_BYTES};
    use std::io::Read;

    let mut total = 0_usize;
    let mut instructions = Vec::with_capacity(task.policy.instruction_files.len());
    for path in &task.policy.instruction_files {
        let canonical = canonical_workspace_path(path)?;
        if canonical.to_string_lossy().replace('\\', "/") != *path {
            return Err(format!(
                "task {:?} instruction path {:?} must be canonical",
                task.id, path
            ));
        }
        let metadata = std::fs::symlink_metadata(&canonical).map_err(|error| {
            format!("cannot inspect task {:?} instruction file {:?}: {error}", task.id, path)
        })?;
        if !metadata.file_type().is_file() {
            return Err(format!(
                "task {:?} instruction path {:?} must be a regular file, not a symlink",
                task.id, path
            ));
        }
        if metadata.len() > MAX_TASK_INSTRUCTION_FILE_BYTES as u64 {
            return Err(format!(
                "task {:?} instruction file {:?} exceeds the {} byte limit",
                task.id, path, MAX_TASK_INSTRUCTION_FILE_BYTES
            ));
        }
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK);
        }
        let mut file = options.open(&canonical).map_err(|error| {
            format!("cannot open task {:?} instruction file {:?}: {error}", task.id, path)
        })?;
        let opened_metadata = file.metadata().map_err(|error| {
            format!("cannot inspect opened instruction file {:?}: {error}", path)
        })?;
        if !opened_metadata.file_type().is_file() {
            return Err(format!(
                "task {:?} instruction path {:?} is not a regular file",
                task.id, path
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if opened_metadata.dev() != metadata.dev() || opened_metadata.ino() != metadata.ino() {
                return Err(format!(
                    "task {:?} instruction path {:?} changed while it was opened",
                    task.id, path
                ));
            }
        }
        let mut contents = String::new();
        file.by_ref()
            .take((MAX_TASK_INSTRUCTION_FILE_BYTES + 1) as u64)
            .read_to_string(&mut contents)
            .map_err(|error| {
                format!("cannot read task {:?} instruction file {:?}: {error}", task.id, path)
            })?;
        if contents.len() > MAX_TASK_INSTRUCTION_FILE_BYTES {
            return Err(format!(
                "task {:?} instruction file {:?} exceeds the {} byte limit",
                task.id, path, MAX_TASK_INSTRUCTION_FILE_BYTES
            ));
        }
        total = total.saturating_add(contents.len());
        if total > MAX_TASK_INSTRUCTION_BYTES {
            return Err(format!(
                "task {:?} instruction files exceed the {} byte total limit",
                task.id, MAX_TASK_INSTRUCTION_BYTES
            ));
        }
        instructions.push(neurust::instructions::Instruction {
            path: canonical.clone(),
            name: canonical
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("instruction.md")
                .to_owned(),
            content: contents,
        });
    }
    Ok(instructions)
}

fn stored_task_from_json(source: &str) -> Result<crate::scheduled_tasks::StoredTask, String> {
    serde_json::from_str(source)
        .or_else(|_| {
            serde_json::from_str::<crate::scheduled_tasks::TaskDefinition>(source).map(|task| {
                crate::scheduled_tasks::StoredTask { task, instruction_files: Vec::new() }
            })
        })
        .map_err(|error| error.to_string())
}

fn task_config_from_definitions(
    definitions: Vec<neurust_store::scheduled_tasks::Definition>,
) -> Result<crate::scheduled_tasks::TaskFile, String> {
    let tasks = definitions
        .into_iter()
        .map(|definition| {
            stored_task_from_json(&definition.config_json)
                .map(|stored| stored.task)
                .map_err(|err| format!("stored task {:?} is invalid: {err}", definition.id))
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(crate::scheduled_tasks::TaskFile { tasks })
}

fn task_status_rows(
    definitions: &[neurust_store::scheduled_tasks::Definition],
) -> Result<Vec<serde_json::Value>, String> {
    definitions
        .iter()
        .map(|definition| {
            let task = stored_task_from_json(&definition.config_json)
                .map_err(|error| format!("stored task {:?} is invalid: {error}", definition.id))?
                .task;
            Ok(serde_json::json!({
                "id": definition.id,
                "enabled": definition.enabled,
                "workspace": task.workspace,
                "cron": task.schedule.cron,
                "timezone": task.schedule.timezone,
                "next_fire_utc_ms": definition.next_fire_utc,
                "allow_hardlink_writes": task.policy.allow_hardlink_writes,
                "sandbox_modes": task.policy.sandbox_modes.iter()
                    .map(|(capability, selection)| (capability.as_key(), selection))
                    .collect::<std::collections::BTreeMap<_, _>>(),
                "sensitive_read_tools": task.policy.tools.iter()
                    .filter(|grant| grant.allow_sensitive_reads)
                    .map(|grant| grant.name.clone())
                    .collect::<Vec<_>>(),
                "platform_profile_warning": freebsd_task_profile_warning(&task),
                "openbsd_profile_warning": openbsd_task_profile_warning(&task),
            }))
        })
        .collect()
}

fn freebsd_task_profile_warning(
    task: &crate::scheduled_tasks::TaskDefinition,
) -> Option<&'static str> {
    #[cfg(target_os = "freebsd")]
    {
        if crate::scheduled_tasks::supports_freebsd_capsicum_task(task) {
            Some(
                "filesystem-only Capsicum profile: worker-created network sockets are not blocked; per-worker PID ceilings are unavailable",
            )
        } else {
            Some(
                "unavailable on FreeBSD: scheduled runs support only built-in filesystem tools with no egress",
            )
        }
    }
    #[cfg(not(target_os = "freebsd"))]
    {
        let _ = task;
        None
    }
}

fn openbsd_task_profile_warning(
    task: &crate::scheduled_tasks::TaskDefinition,
) -> Option<&'static str> {
    #[cfg(target_os = "openbsd")]
    {
        if crate::scheduled_tasks::supports_openbsd_pledge_task(task) {
            Some(
                "pledge/unveil filesystem-only profile: network and process creation are blocked; memory limits apply per process",
            )
        } else {
            Some(
                "unavailable on OpenBSD: scheduled runs require built-in filesystem tools, no egress, and process_count = 1",
            )
        }
    }
    #[cfg(not(target_os = "openbsd"))]
    {
        let _ = task;
        None
    }
}

fn task_run_status_rows(runs: Vec<neurust_store::scheduled_tasks::Run>) -> Vec<serde_json::Value> {
    runs.into_iter()
        .map(|run| {
            serde_json::json!({
                "id": run.id,
                "task_id": run.task_id,
                "generation": run.generation,
                "occurrence_utc_ms": run.occurrence_utc,
                "state": run.state.as_str(),
                "created_at_ms": run.created_at,
                "error": run.error,
            })
        })
        .collect()
}

fn same_task_configuration(
    active: &[neurust_store::scheduled_tasks::Definition],
    candidate: &[neurust_store::scheduled_tasks::Definition],
) -> bool {
    active.len() == candidate.len()
        && active.iter().all(|active| {
            candidate.iter().any(|candidate| {
                active.id == candidate.id
                    && active.enabled == candidate.enabled
                    && active.config_json == candidate.config_json
            })
        })
}

fn task_snapshot_from_generation(
    generation: u64,
    definitions: Vec<neurust_store::scheduled_tasks::Definition>,
) -> TaskSnapshot {
    match task_config_from_definitions(definitions) {
        Ok(config) => TaskSnapshot { generation, config, last_error: None },
        Err(error) => TaskSnapshot {
            generation,
            config: crate::scheduled_tasks::TaskFile::default(),
            last_error: Some(error),
        },
    }
}

fn task_occurrence_id(task_id: &str, generation: u64, occurrence_utc: i64) -> String {
    format!("task_{task_id}_g{generation}_{occurrence_utc}")
}

const TASK_RUN_LEASE_SECONDS: i64 = 30;
const TASK_RUN_HEARTBEAT_SECONDS: u64 = 10;
const MAX_CONCURRENT_TASK_RUNS_PER_USER_DAEMON: usize = 2;

async fn verified_worker_backend_status() -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        crate::worker_executor::LinuxSandboxExecutor::new().verify_backend().await
    }
    #[cfg(target_os = "freebsd")]
    {
        crate::freebsd_worker::verify_kernel()
    }
    #[cfg(target_os = "openbsd")]
    {
        crate::openbsd_worker::verify_kernel()
    }
    #[cfg(windows)]
    {
        crate::windows_executor::WindowsSandboxExecutor::new().verify_backend().await
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "freebsd", target_os = "openbsd")))]
    {
        Err("verified worker sandbox is unavailable on this platform".to_owned())
    }
}

async fn verified_interactive_worker_backend_status() -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        crate::worker_executor::LinuxSandboxExecutor::new().verify_backend().await
    }
    #[cfg(target_os = "freebsd")]
    {
        crate::freebsd_worker::verify_kernel()
    }
    #[cfg(target_os = "openbsd")]
    {
        crate::openbsd_worker::verify_kernel()
    }
    #[cfg(windows)]
    {
        crate::windows_executor::WindowsSandboxExecutor::new().verify_backend().await
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "freebsd", target_os = "openbsd")))]
    {
        Err("verified worker sandbox is unavailable on this platform".to_owned())
    }
}

/// Record all due work for the active task generation. Occurrence insertion
/// and cursor advancement share one database transaction, so a repeated tick
/// cannot enqueue the same scheduled instant twice.
fn record_due_task_occurrences(
    store: &neurust_store::Store,
    now_utc_ms: i64,
) -> Result<usize, String> {
    use neurust_store::scheduled_tasks::{Run, RunState};

    let (generation, definitions) =
        store.active_task_generation().map_err(|error| error.to_string())?;
    let mut recorded = 0;
    for definition in definitions {
        if !definition.enabled || !definition.next_fire_utc.is_some_and(|fire| fire <= now_utc_ms) {
            continue;
        }
        let task = stored_task_from_json(&definition.config_json)
            .map_err(|error| format!("stored task {:?} is invalid: {error}", definition.id))?
            .task;
        let scheduled = definition
            .next_fire_utc
            .ok_or_else(|| format!("enabled task {:?} has no schedule cursor", definition.id))?;
        let Some(plan) = crate::scheduled_tasks::plan_due_occurrence(&task, scheduled, now_utc_ms)?
        else {
            continue;
        };
        let active = plan.action == crate::scheduled_tasks::DueAction::Run
            && store.task_has_active_run(&definition.id).map_err(|error| error.to_string())?;
        let state = if plan.action == crate::scheduled_tasks::DueAction::Skip || active {
            RunState::Skipped
        } else {
            RunState::Queued
        };
        let policy = crate::scheduled_tasks::tool_access_policy(&task);
        let effective_policy_json =
            serde_json::to_string(&policy).map_err(|error| error.to_string())?;
        let run = Run {
            id: task_occurrence_id(&definition.id, generation, plan.occurrence_utc),
            task_id: definition.id,
            generation,
            occurrence_utc: plan.occurrence_utc,
            state,
            created_at: now_utc_ms,
            session_id: None,
            effective_policy_json: Some(effective_policy_json),
            error: if active {
                Some("overlap policy skipped this occurrence".to_owned())
            } else {
                None
            },
        };
        if store
            .record_task_occurrence(run, plan.next_fire_utc)
            .map_err(|error| error.to_string())?
        {
            recorded += 1;
        }
    }
    Ok(recorded)
}

async fn scheduler_loop(
    state: Arc<DaemonState>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
    global_slots: Arc<tokio::sync::Semaphore>,
) {
    use tokio::task::JoinSet;

    let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut workers = JoinSet::new();
    loop {
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            _ = interval.tick() => {
                match record_due_task_occurrences(&state.store, neurust_store::store::now_ms()) {
                    Ok(0) => {}
                    Ok(count) => tracing::info!(target: "picogent::scheduler", count, "recorded due task occurrences"),
                    Err(error) => tracing::error!(target: "picogent::scheduler", %error, "scheduler tick failed"),
                }
                launch_claimable_task_runs(&state, &mut workers, &shutdown, &global_slots);
            }
            result = workers.join_next(), if !workers.is_empty() => {
                if let Some(Err(error)) = result {
                    tracing::error!(target: "picogent::scheduler", %error, "scheduled task worker panicked");
                }
            }
        }
    }
    // Every active run observes the shutdown signal, interrupts its session,
    // and writes a fenced cancelled state before the daemon exits.
    while let Some(result) = workers.join_next().await {
        if let Err(error) = result {
            tracing::error!(target: "picogent::scheduler", %error, "scheduled task worker did not stop cleanly");
        }
    }
}

fn launch_claimable_task_runs(
    state: &Arc<DaemonState>,
    workers: &mut tokio::task::JoinSet<()>,
    shutdown: &tokio::sync::watch::Receiver<bool>,
    global_slots: &Arc<tokio::sync::Semaphore>,
) {
    let available = global_slots.available_permits();
    if available == 0 {
        return;
    }
    let now = neurust_store::store::now_ms();
    let candidates = match state.store.claimable_task_runs(now, TASK_RUN_LEASE_SECONDS, available) {
        Ok(candidates) => candidates,
        Err(error) => {
            tracing::error!(target: "picogent::scheduler", %error, "cannot list claimable task runs");
            return;
        }
    };
    for candidate in candidates {
        let Ok(global_permit) = Arc::clone(global_slots).try_acquire_owned() else {
            break;
        };
        let owner = format!("picogent-daemon-{}", std::process::id());
        let claim = match state.store.claim_task_run(
            &candidate.id,
            &owner,
            neurust_store::store::now_ms(),
            TASK_RUN_LEASE_SECONDS,
        ) {
            Ok(Some(claim)) => claim,
            Ok(None) => continue,
            Err(error) => {
                tracing::error!(target: "picogent::scheduler", run = %candidate.id, %error, "cannot claim task run");
                continue;
            }
        };
        let state = Arc::clone(state);
        let shutdown = shutdown.clone();
        workers.spawn(async move {
            let _global_permit = global_permit;
            let run_id = claim.run.id.clone();
            let outcome = execute_claimed_task(&state, &claim, shutdown).await;
            let Some((terminal, error)) = outcome else {
                match state.store.release_task_run_for_recovery(
                    &claim,
                    "daemon stopped the worker before a terminal result was committed",
                ) {
                    Ok(true) => tracing::info!(target: "picogent::scheduler", run = %run_id, "stopped task run queued for recovery"),
                    Ok(false) => tracing::warn!(target: "picogent::scheduler", run = %run_id, "task run lost its lease; recovery left to the current owner"),
                    Err(error) => tracing::error!(target: "picogent::scheduler", run = %run_id, %error, "cannot release stopped task run for recovery"),
                }
                return;
            };
            match state.store.finish_task_run(
                &claim,
                terminal,
                neurust_store::store::now_ms(),
                error.as_deref(),
            ) {
                Ok(true) => tracing::info!(target: "picogent::scheduler", run = %run_id, state = ?terminal, "scheduled task finished"),
                Ok(false) => tracing::warn!(target: "picogent::scheduler", run = %run_id, "stale task worker could not record its result"),
                Err(error) => tracing::error!(target: "picogent::scheduler", run = %run_id, %error, "cannot persist scheduled task result"),
            }
        });
    }
}

async fn execute_claimed_task(
    state: &Arc<DaemonState>,
    claim: &neurust_store::scheduled_tasks::Claim,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> Option<(neurust_store::scheduled_tasks::RunState, Option<String>)> {
    use neurust_store::scheduled_tasks::RunState;

    let fail = |error: String| Some((RunState::Failed, Some(error)));
    if !cfg!(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd")) {
        let _ = (&state, &claim, &shutdown);
        return fail(
            "scheduled execution is available only with the Linux worker sandbox or a BSD filesystem-only profile".to_owned(),
        );
    }
    let definitions = match state.store.task_generation(claim.run.generation) {
        Ok(definitions) => definitions,
        Err(error) => return fail(error.to_string()),
    };
    let Some(definition) = definitions.iter().find(|definition| definition.id == claim.run.task_id)
    else {
        return fail(format!(
            "task {:?} is missing from generation {}",
            claim.run.task_id, claim.run.generation
        ));
    };
    let stored_task = match stored_task_from_json(&definition.config_json) {
        Ok(task) => task,
        Err(error) => {
            return fail(format!("stored task {:?} is invalid: {error}", definition.id));
        }
    };
    let task = stored_task.task;
    #[cfg(target_os = "freebsd")]
    if !crate::scheduled_tasks::supports_freebsd_capsicum_task(&task) {
        return fail(format!(
            "task {:?} is unavailable on FreeBSD: Capsicum scheduled runs are limited to built-in filesystem tools without egress; worker-created sockets are not blocked and per-worker PID ceilings are unavailable",
            task.id
        ));
    }
    #[cfg(target_os = "openbsd")]
    if !crate::scheduled_tasks::supports_openbsd_pledge_task(&task) {
        return fail(format!(
            "task {:?} is unavailable on OpenBSD: pledge/unveil scheduled runs require built-in filesystem tools, no egress, and process_count = 1; memory limits apply per process",
            task.id
        ));
    }
    if task
        .policy
        .tools
        .iter()
        .any(|grant| !crate::scheduled_tasks::has_verified_scheduled_backend(&grant.name))
    {
        return fail(format!(
            "task {:?} contains a tool without a verified isolated backend",
            task.id
        ));
    }
    let timeout = std::time::Duration::from_secs(task.timeout_seconds);
    let deadline = tokio::time::Instant::now() + timeout;
    let mut heartbeat = tokio::time::interval_at(
        tokio::time::Instant::now() + std::time::Duration::from_secs(TASK_RUN_HEARTBEAT_SECONDS),
        std::time::Duration::from_secs(TASK_RUN_HEARTBEAT_SECONDS),
    );
    let runtime_future = state.runtime(&task.workspace, "auto");
    tokio::pin!(runtime_future);
    let runtime = loop {
        tokio::select! {
            biased;
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    return Some(shutdown_task_outcome(true));
                }
            }
            result = &mut runtime_future => break match result {
                Ok(runtime) => runtime,
                Err(error) => return fail(error),
            },
            _ = heartbeat.tick() => match state.store.renew_task_run_claim(claim, neurust_store::store::now_ms(), TASK_RUN_LEASE_SECONDS) {
                Ok(true) => {}
                Ok(false) => return None,
                Err(error) => return Some((RunState::OutcomeUnknown, Some(format!("task lease renewal failed during workspace setup: {error}")))),
            },
            _ = tokio::time::sleep_until(deadline) => {
                return Some((RunState::TimedOut, Some(format!("task exceeded its {} second timeout during workspace setup", task.timeout_seconds))));
            }
        }
    };
    let policy = match claim.run.effective_policy_json.as_deref() {
        Some(json) => match serde_json::from_str::<neurust::permission::ToolAccessPolicy>(json) {
            Ok(policy) => policy,
            Err(error) => return fail(format!("task run policy snapshot is invalid: {error}")),
        },
        None => crate::scheduled_tasks::tool_access_policy(&task),
    };
    let session_id =
        claim.run.session_id.clone().unwrap_or_else(|| format!("ses_{}", claim.run.id));
    let session = match runtime.store.session(&session_id) {
        Ok(Some(session)) if session.project_id == runtime.project => {
            match runtime.manager.get(&session_id).await {
                Ok(session) => session,
                Err(error) => return fail(format!("cannot restore task session: {error}")),
            }
        }
        Ok(Some(_)) => {
            return fail("deterministic task session belongs to another workspace".to_owned());
        }
        Ok(None) => match runtime
            .manager
            .create(neurust::session::CreateOptions {
                id: Some(session_id.clone()),
                title: Some(format!("Scheduled task {}", task.id)),
                agent: task.agent.clone(),
                model: task.model.clone(),
                permission_mode: Some(neurust::permission::Mode::AutoAccept),
                ..Default::default()
            })
            .await
        {
            Ok(session) => session,
            Err(error) => return fail(format!("cannot create task session: {error}")),
        },
        Err(error) => return fail(format!("cannot inspect task session: {error}")),
    };
    let selected_model = session
        .model_ref
        .as_deref()
        .map(str::to_owned)
        .unwrap_or_else(|| runtime.describe_model(task.model.as_deref()));
    let (uses_chatgpt_auth, background_usage_allowed) = match runtime.config_walk.lock() {
        Ok(config) => {
            (config.uses_chatgpt_plan_auth("openai"), config.allows_chatgpt_plan_background_usage())
        }
        Err(_) => return fail("workspace config is unavailable".to_owned()),
    };
    if selected_model.starts_with("openai/") && uses_chatgpt_auth && !background_usage_allowed {
        return fail(
            "scheduled ChatGPT plan use is disabled; explicitly allow `allow_chatgpt_plan_background_usage` in your user security settings"
                .to_owned(),
        );
    }
    if let Err(error) =
        runtime.manager.set_session_tool_access_policy(&session.id, Some(policy.clone())).await
    {
        return fail(format!("cannot install task policy: {error}"));
    }
    let instruction_overrides = match load_live_task_instructions(&task) {
        Ok(instructions) => instructions,
        Err(error) => return fail(error),
    };
    if let Err(error) =
        runtime.manager.set_session_instruction_overrides(&session.id, instruction_overrides).await
    {
        return fail(format!("cannot install live task instructions: {error}"));
    }
    let policy_json = match serde_json::to_string(&policy) {
        Ok(json) => json,
        Err(error) => return fail(error.to_string()),
    };
    match state.store.set_task_run_session(claim, &session.id, &policy_json) {
        Ok(true) => {}
        Ok(false) => return None,
        Err(error) => return fail(format!("cannot persist task session: {error}")),
    }

    let inbox_id = format!("inbox_{}", claim.run.id);
    if let Ok(Some(item)) = runtime.store.inbox_item(&inbox_id, &session.id)
        && item.delivered_at.is_some()
        && !runtime.manager.is_running(&session.id)
        && let Ok(page) = runtime.manager.replay(&session.id, 0)
        && let Some(event) =
            page.events.iter().rev().find(|event| is_terminal_execution_event(&event.kind))
    {
        let outcome = recovered_task_outcome(&event.kind);
        let error =
            serde_json::from_str::<serde_json::Value>(&event.payload).ok().and_then(|data| {
                data.get("error").and_then(serde_json::Value::as_str).map(str::to_owned)
            });
        return Some((outcome, error));
    }

    let mut events = runtime.bus.subscribe();
    let prompt = neurust::session::PromptInput {
        id: Some(inbox_id.clone()),
        text: task.prompt.clone(),
        agent: task.agent.clone(),
        delivery: neurust::log::Delivery::Queue,
        permission_mode: Some(neurust::permission::Mode::AutoAccept),
        policy_generation: Some(claim.run.generation),
        ..Default::default()
    };
    if let Err(error) = runtime.manager.queue(&session.id, prompt).await {
        return fail(format!("cannot enqueue task prompt: {error}"));
    }

    loop {
        tokio::select! {
            biased;
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    let _ = runtime.manager.interrupt(&session.id).await;
                    let stopped = runtime.manager.await_idle_timeout(
                        &session.id,
                        std::time::Duration::from_secs(5),
                    ).await.is_ok();
                    return Some(shutdown_task_outcome(stopped));
                }
            }
            event = events.recv() => match event {
                Ok(event) if event.session_id.as_deref() == Some(&session.id) && is_terminal_execution_event(&event.kind) => {
                    let outcome = match event.kind.as_str() {
                        neurust::bus::kind::SESSION_EXECUTION_SUCCEEDED => RunState::Succeeded,
                        neurust::bus::kind::SESSION_EXECUTION_FAILED => RunState::Failed,
                        _ => RunState::Cancelled,
                    };
                    let error = event.data.get("error").and_then(serde_json::Value::as_str).map(str::to_owned);
                    return Some((outcome, error));
                }
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    let _ = runtime.manager.interrupt(&session.id).await;
                    let _ = runtime.manager.await_idle_timeout(&session.id, std::time::Duration::from_secs(5)).await;
                    return Some((RunState::OutcomeUnknown, Some("task event stream overflowed before a terminal event was observed".to_owned())));
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    return Some((RunState::OutcomeUnknown, Some("task event stream closed before completion".to_owned())));
                }
            },
            _ = tokio::time::sleep_until(deadline) => {
                let _ = runtime.manager.interrupt(&session.id).await;
                let _ = runtime.manager.await_idle_timeout(&session.id, std::time::Duration::from_secs(5)).await;
                return Some((RunState::TimedOut, Some(format!("task exceeded its {} second timeout", task.timeout_seconds))));
            }
            _ = heartbeat.tick() => {
                match state.store.renew_task_run_claim(claim, neurust_store::store::now_ms(), TASK_RUN_LEASE_SECONDS) {
                    Ok(true) => {}
                    Ok(false) => {
                        let _ = runtime.manager.interrupt(&session.id).await;
                        let _ = runtime.manager.await_idle_timeout(&session.id, std::time::Duration::from_secs(5)).await;
                        return None;
                    }
                    Err(error) => {
                        let _ = runtime.manager.interrupt(&session.id).await;
                        let _ = runtime.manager.await_idle_timeout(&session.id, std::time::Duration::from_secs(5)).await;
                        return Some((RunState::OutcomeUnknown, Some(format!("task lease renewal failed: {error}"))));
                    }
                }
            }
        }
    }
}

fn is_terminal_execution_event(kind: &str) -> bool {
    matches!(
        kind,
        neurust::bus::kind::SESSION_EXECUTION_SUCCEEDED
            | neurust::bus::kind::SESSION_EXECUTION_FAILED
            | neurust::bus::kind::SESSION_EXECUTION_INTERRUPTED
    )
}

fn recovered_task_outcome(kind: &str) -> neurust_store::scheduled_tasks::RunState {
    use neurust_store::scheduled_tasks::RunState;

    match kind {
        neurust::bus::kind::SESSION_EXECUTION_SUCCEEDED => RunState::Succeeded,
        neurust::bus::kind::SESSION_EXECUTION_FAILED => RunState::Failed,
        // An interrupted execution may already have produced external effects.
        // Replaying its prompt would turn an uncertain outcome into a duplicate.
        _ => RunState::OutcomeUnknown,
    }
}

fn shutdown_task_outcome(
    worker_stopped: bool,
) -> (neurust_store::scheduled_tasks::RunState, Option<String>) {
    use neurust_store::scheduled_tasks::RunState;

    let error = if worker_stopped {
        "daemon shutdown stopped this scheduled occurrence; retry it manually if needed"
    } else {
        "daemon shutdown could not confirm the worker stopped; this occurrence remains cancelled and requires inspection before manual retry"
    };
    (RunState::Cancelled, Some(error.to_owned()))
}

impl DaemonState {
    async fn shutdown_workspaces(&self) {
        let runtimes = self
            .runtimes
            .lock()
            .await
            .values()
            .filter_map(|runtime| runtime.get().cloned())
            .collect::<Vec<_>>();
        for runtime in runtimes {
            runtime.manager.shutdown().await;
            if let Err(error) = runtime.shutdown_sandbox_services().await {
                tracing::error!(target: "picogent::sandbox", %error, "failed to stop container workers during daemon shutdown");
            }
        }
    }

    fn new() -> Result<Self, String> {
        Self::new_with_identity(Arc::new(crate::identity::identity()))
    }

    fn new_with_identity(identity: Arc<neurust::Identity>) -> Result<Self, String> {
        Self::new_with_principal(identity, None)
    }

    fn new_with_principal(
        identity: Arc<neurust::Identity>,
        owner_uid: Option<u32>,
    ) -> Result<Self, String> {
        let store = neurust_store::Store::open(&identity.paths().database)
            .map_err(|err| err.to_string())?;
        let (stored_generation, stored_definitions) =
            store.active_task_generation().map_err(|err| err.to_string())?;
        // A changed tasks.toml is an unapproved candidate until `schedule
        // reload` commits a new generation. Startup always restores the last
        // activated snapshot so daemon restarts cannot widen task authority.
        let tasks = task_snapshot_from_generation(stored_generation, stored_definitions);
        Ok(Self {
            identity,
            owner_uid,
            store: Arc::new(store),
            buses: tokio::sync::Mutex::default(),
            runtimes: tokio::sync::Mutex::default(),
            runtime_gate: tokio::sync::RwLock::default(),
            revoked_workspaces: tokio::sync::Mutex::default(),
            workspace_configs: tokio::sync::Mutex::default(),
            credential_broker: tokio::sync::Mutex::default(),
            tasks: tokio::sync::RwLock::new(tasks),
        })
    }

    fn workspace_config_path(&self, workspace: &std::path::Path) -> PathBuf {
        use sha2::Digest;

        let digest = sha2::Sha256::digest(workspace.to_string_lossy().as_bytes());
        let name = digest.iter().map(|byte| format!("{byte:02x}")).collect::<String>();
        self.identity.paths().data_dir.join("workspace-configs").join(format!("{name}.json"))
    }

    fn write_workspace_config_snapshot(
        &self,
        workspace: &std::path::Path,
        snapshot: &crate::config_model::ConfigSnapshot,
    ) -> Result<(), String> {
        use std::io::Write;

        let path = self.workspace_config_path(workspace);
        let directory = path.parent().expect("workspace config cache has a parent");
        std::fs::create_dir_all(directory).map_err(|error| {
            format!("cannot create workspace config cache {}: {error}", directory.display())
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let metadata = std::fs::symlink_metadata(directory).map_err(|error| {
                format!("cannot inspect workspace config cache {}: {error}", directory.display())
            })?;
            // SAFETY: geteuid has no pointer arguments and returns the service's effective UID.
            let effective_uid = unsafe { libc::geteuid() };
            if !metadata.file_type().is_dir() || metadata.uid() != effective_uid {
                return Err(format!(
                    "refusing unsafe workspace config cache {}",
                    directory.display()
                ));
            }
            std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700)).map_err(
                |error| {
                    format!(
                        "cannot protect workspace config cache {}: {error}",
                        directory.display()
                    )
                },
            )?;
        }
        let envelope = StoredWorkspaceConfig {
            version: 1,
            workspace: workspace.to_path_buf(),
            snapshot: snapshot.clone(),
        };
        let bytes = serde_json::to_vec(&envelope).map_err(|error| error.to_string())?;
        if bytes.len() > crate::config_model::MAX_CONFIG_SNAPSHOT_BYTES + 4096 {
            return Err("stored workspace config snapshot exceeds its size limit".into());
        }
        let mut temporary = tempfile::NamedTempFile::new_in(directory).map_err(|error| {
            format!("cannot create workspace config snapshot in {}: {error}", directory.display())
        })?;
        temporary.write_all(&bytes).map_err(|error| error.to_string())?;
        temporary.as_file().sync_all().map_err(|error| error.to_string())?;
        temporary.persist(&path).map_err(|error| {
            format!("cannot activate workspace config snapshot {}: {error}", path.display())
        })?;
        Ok(())
    }

    async fn cache_workspace_config_snapshot(
        &self,
        workspace: &str,
        snapshot: crate::config_model::ConfigSnapshot,
    ) -> Result<PathBuf, String> {
        let workspace = canonical_workspace_path(workspace)?;
        if !workspace.is_dir() {
            return Err(format!("{} is not a directory", workspace.display()));
        }
        #[cfg(unix)]
        if let Some(owner_uid) = self.owner_uid {
            verify_workspace_owner(&workspace, owner_uid)?;
        }
        let config = crate::config_model::ConfigWalk::from_client_snapshot(
            snapshot.clone(),
            &self.identity,
            &workspace,
        )?;
        config.validate_daemon_provider_auth(self.owner_uid.is_some())?;
        let mut snapshots = self.workspace_configs.lock().await;
        if let Some(current) = snapshots.get(&workspace)
            && serde_json::to_vec(current).map_err(|error| error.to_string())?
                == serde_json::to_vec(&snapshot).map_err(|error| error.to_string())?
        {
            return Ok(workspace);
        }
        self.write_workspace_config_snapshot(&workspace, &snapshot)?;
        snapshots.insert(workspace.clone(), snapshot);
        Ok(workspace)
    }

    async fn client_config_snapshot(
        &self,
        workspace: &std::path::Path,
    ) -> Result<Option<crate::config_model::ConfigSnapshot>, String> {
        let mut snapshots = self.workspace_configs.lock().await;
        if let Some(snapshot) = snapshots.get(workspace) {
            return Ok(Some(snapshot.clone()));
        }
        let path = self.workspace_config_path(workspace);
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(format!("cannot inspect workspace config snapshot: {error}"));
            }
        };
        if !metadata.file_type().is_file()
            || metadata.len() as usize > crate::config_model::MAX_CONFIG_SNAPSHOT_BYTES + 4096
        {
            return Err(format!("refusing unsafe workspace config snapshot {}", path.display()));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            // SAFETY: geteuid has no pointer arguments and returns the service's effective UID.
            let effective_uid = unsafe { libc::geteuid() };
            if metadata.uid() != effective_uid || metadata.mode() & 0o077 != 0 {
                return Err(format!(
                    "refusing unprotected workspace config snapshot {}",
                    path.display()
                ));
            }
        }
        let bytes = std::fs::read(&path).map_err(|error| {
            format!("cannot read workspace config snapshot {}: {error}", path.display())
        })?;
        let stored: StoredWorkspaceConfig = serde_json::from_slice(&bytes)
            .map_err(|error| format!("invalid workspace config snapshot: {error}"))?;
        if stored.version != 1 || stored.workspace != workspace {
            return Err("workspace config snapshot identity or version does not match".into());
        }
        let config = crate::config_model::ConfigWalk::from_client_snapshot(
            stored.snapshot.clone(),
            &self.identity,
            workspace,
        )?;
        config.validate_daemon_provider_auth(self.owner_uid.is_some())?;
        snapshots.insert(workspace.to_path_buf(), stored.snapshot.clone());
        Ok(Some(stored.snapshot))
    }

    async fn reload_tasks(&self, source: &str) -> Result<(u64, usize, Vec<String>), String> {
        let path = self.identity.paths().config_dir.join("tasks.toml");
        let candidate = match crate::scheduled_tasks::from_source(path, source) {
            Ok(candidate) => candidate,
            Err(error) => {
                self.tasks.write().await.last_error = Some(error.clone());
                return Err(error);
            }
        };
        self.validate_task_sandbox_modes(&candidate.config).await?;
        let (active_generation, _) =
            self.store.active_task_generation().map_err(|err| err.to_string())?;
        let generation = active_generation
            .checked_add(1)
            .ok_or_else(|| "task configuration generation exhausted".to_string())?;
        let definitions = task_definitions(&candidate.config, neurust_store::store::now_ms())?;
        self.store
            .activate_task_generation(generation, definitions, neurust_store::store::now_ms())
            .map_err(|err| err.to_string())?;
        let enabled = candidate.config.tasks.iter().filter(|task| task.enabled).count();
        let hardlink_override_tasks = candidate
            .config
            .tasks
            .iter()
            .filter(|task| task.enabled && task.policy.allow_hardlink_writes)
            .map(|task| task.id.clone())
            .collect();
        let mut active = self.tasks.write().await;
        active.generation = generation;
        active.config = candidate.config;
        active.last_error = None;
        Ok((generation, enabled, hardlink_override_tasks))
    }

    async fn validate_task_sandbox_modes(
        &self,
        candidate: &crate::scheduled_tasks::TaskFile,
    ) -> Result<(), String> {
        for task in candidate.tasks.iter().filter(|task| task.enabled) {
            if task.policy.sandbox_modes.values().all(|selection| {
                selection.mode == crate::security_policy::SandboxMode::Secure
                    && selection.network_scope.is_none()
            }) {
                continue;
            }
            let workspace = canonical_workspace_path(&task.workspace)?;
            let snapshot = self
                .client_config_snapshot(&workspace)
                .await?
                .ok_or_else(|| {
                    format!(
                        "task {:?} selects a weaker sandbox mode but has no validated workspace config snapshot; open the workspace and reload tasks",
                        task.id
                    )
                })?;
            let config = crate::config_model::ConfigWalk::from_client_snapshot(
                snapshot,
                &self.identity,
                &workspace,
            )?;
            for (capability, selection) in &task.policy.sandbox_modes {
                config
                    .effective_security_policy
                    .validate_sandbox_selection(*capability, *selection)
                    .map_err(|error| format!("task {:?}: {error}", task.id))?;
            }
        }
        Ok(())
    }

    async fn task_status(&self, source: &str) -> serde_json::Value {
        let worker_backend = verified_worker_backend_status().await;
        let (worker_backend_available, worker_backend_error) = match worker_backend {
            Ok(()) => (true, None),
            Err(error) => (false, Some(error)),
        };
        let active = self.tasks.read().await;
        let (stored_generation, definitions) = match self.store.active_task_generation() {
            Ok(snapshot) => snapshot,
            Err(error) => {
                return serde_json::json!({
                    "generation": active.generation,
                    "enabled_tasks": active.config.tasks.iter().filter(|task| task.enabled).count(),
                    "verified_worker_backend_available": worker_backend_available,
                    "worker_backend_error": worker_backend_error,
                    "hardlink_override_tasks": active.config.tasks.iter()
                        .filter(|task| task.enabled && task.policy.allow_hardlink_writes)
                        .map(|task| task.id.clone())
                        .collect::<Vec<_>>(),
                    "reload_required": true,
                    "last_error": format!("cannot read active task generation: {error}"),
                });
            }
        };
        let (reload_required, candidate_error) = match crate::scheduled_tasks::from_source(
            self.identity.paths().config_dir.join("tasks.toml"),
            source,
        ) {
            Ok(candidate) => match self.validate_task_sandbox_modes(&candidate.config).await {
                Err(error) => (true, Some(error)),
                Ok(()) => {
                    match task_definitions(&candidate.config, neurust_store::store::now_ms()) {
                        Ok(candidate_definitions) => {
                            (!same_task_configuration(&definitions, &candidate_definitions), None)
                        }
                        Err(error) => (true, Some(error)),
                    }
                }
            },
            Err(error) => (true, Some(error)),
        };
        let (tasks, stored_error) = match task_status_rows(&definitions) {
            Ok(tasks) => (tasks, None),
            Err(error) => (Vec::new(), Some(error)),
        };
        let (runs, run_error) = match self.store.recent_task_runs(20) {
            Ok(runs) => (task_run_status_rows(runs), None),
            Err(error) => (Vec::new(), Some(error.to_string())),
        };
        serde_json::json!({
            "generation": stored_generation,
            "enabled_tasks": definitions.iter().filter(|task| task.enabled).count(),
            "verified_worker_backend_available": worker_backend_available,
            "worker_backend_error": worker_backend_error,
            "tasks": tasks,
            "recent_runs": runs,
            "reload_required": reload_required,
            "candidate_error": candidate_error,
            "hardlink_override_tasks": active.config.tasks.iter()
                .filter(|task| task.enabled && task.policy.allow_hardlink_writes)
                .map(|task| task.id.clone())
                .collect::<Vec<_>>(),
            "last_error": active.last_error.as_ref().or(stored_error.as_ref()).or(run_error.as_ref()),
        })
    }

    async fn runtime(
        &self,
        workspace: &str,
        mode: &str,
    ) -> Result<Arc<crate::runtime::Runtime>, String> {
        let _runtime_gate = self.runtime_gate.read().await;
        let workspace = canonical_workspace_path(workspace)?;
        if !workspace.is_dir() {
            return Err(format!("{} is not a directory", workspace.display()));
        }
        if self.revoked_workspaces.lock().await.contains(&workspace) {
            return Err(format!(
                "workspace access is revoked for {}; restore workspace access after its ACL is available",
                workspace.display()
            ));
        }
        #[cfg(unix)]
        if let Some(owner_uid) = self.owner_uid {
            verify_workspace_owner(&workspace, owner_uid)?;
        }
        let _ = permission_mode(mode)?;
        let store = Arc::clone(&self.store);
        let bus = {
            let mut buses = self.buses.lock().await;
            buses
                .entry(workspace.clone())
                .or_insert_with(|| {
                    let storage = neurust_store::ports::storage(&store);
                    neurust::bus::Bus::with_log(4096, storage.log().clone())
                })
                .clone()
        };
        let key = workspace.clone();
        let cell = {
            let mut runtimes = self.runtimes.lock().await;
            Arc::clone(
                runtimes.entry(key).or_insert_with(|| Arc::new(tokio::sync::OnceCell::new())),
            )
        };
        let client_snapshot = if self.owner_uid.is_some() {
            self.client_config_snapshot(&workspace).await?
        } else {
            None
        };
        let credential_broker = if self.owner_uid.is_some() {
            self.credential_broker.lock().await.clone()
        } else {
            None
        };
        if client_snapshot.as_ref().is_some_and(|snapshot| {
            snapshot.credential_backend == crate::credential_store::Backend::Keyring
        }) {
            let broker = credential_broker
                .as_ref()
                .ok_or_else(|| "per-user credential broker is unavailable".to_string())?;
            broker
                .call(
                    crate::credential_broker::BrokerOperation::Probe,
                    "probe",
                    std::path::Path::new("probe"),
                    crate::credential_broker::BrokerField::ApiKey,
                    None,
                )
                .await?;
        }
        let runtime_broker = credential_broker.clone();
        let runtime = cell
            .get_or_try_init(|| async move {
                let runtime = if let Some(snapshot) = client_snapshot {
                    crate::runtime::Runtime::with_shared_store_and_bus_with_client_snapshot(
                        workspace,
                        store,
                        bus,
                        crate::runtime::FrontEnd::Terminal,
                        Arc::clone(&self.identity),
                        None,
                        snapshot,
                        runtime_broker,
                    )
                    .await?
                } else {
                    crate::runtime::Runtime::with_shared_store_and_bus_with_identity(
                        workspace,
                        store,
                        bus,
                        crate::runtime::FrontEnd::Terminal,
                        Arc::clone(&self.identity),
                        None,
                    )
                    .await?
                };
                self.restore_task_tool_policies(&runtime).await?;
                let recoveries = runtime.recover().await?;
                for recovery in recoveries {
                    tracing::info!(
                        target: "picogent::daemon",
                        session = %recovery.session,
                        resumed = recovery.resumed,
                        "recovered interrupted workspace session"
                    );
                }
                Ok::<Arc<crate::runtime::Runtime>, String>(Arc::new(runtime))
            })
            .await?;
        if self.owner_uid.is_some() {
            runtime.set_credential_broker(credential_broker)?;
        }
        runtime.start_lifecycle_hook_listener();
        Ok(Arc::clone(runtime))
    }

    async fn revoke_workspace(&self, workspace: &str) -> Result<(), String> {
        let _runtime_gate = self.runtime_gate.write().await;
        let workspace = canonical_workspace_path(workspace)?;
        if !workspace.is_dir() {
            return Err(format!("{} is not a directory", workspace.display()));
        }
        #[cfg(unix)]
        if let Some(owner_uid) = self.owner_uid {
            verify_workspace_owner(&workspace, owner_uid)?;
        }
        self.revoked_workspaces.lock().await.insert(workspace.clone());

        let runtime =
            self.runtimes.lock().await.get(&workspace).and_then(|cell| cell.get().cloned());
        if let Some(runtime) = runtime {
            let sessions = runtime.sessions(usize::MAX);
            for session in sessions {
                if let Err(error) = runtime.manager.interrupt(&session.id).await {
                    tracing::debug!(%error, session = %session.id, "workspace revoke found no active session to interrupt");
                }
            }
            runtime.manager.shutdown().await;
            for session in runtime.sessions(usize::MAX) {
                runtime
                    .manager
                    .await_idle_timeout(&session.id, std::time::Duration::from_secs(10))
                    .await
                    .map_err(|error| {
                        format!("workspace revoke could not stop session {}: {error}", session.id)
                    })?;
            }
            runtime.shutdown_sandbox_services().await?;
        }

        self.runtimes.lock().await.remove(&workspace);
        self.buses.lock().await.remove(&workspace);
        Ok(())
    }

    async fn restore_workspace(&self, workspace: &str) -> Result<PathBuf, String> {
        let _runtime_gate = self.runtime_gate.write().await;
        let workspace = canonical_workspace_path(workspace)?;
        if !workspace.is_dir() {
            return Err(format!("{} is not a directory", workspace.display()));
        }
        #[cfg(unix)]
        if let Some(owner_uid) = self.owner_uid {
            verify_workspace_owner(&workspace, owner_uid)?;
        }
        // Verify that the service account can traverse and enumerate the root
        // before permitting runtime construction after a revocation.
        std::fs::read_dir(&workspace).map_err(|error| {
            format!("workspace ACL is not available for {}: {error}", workspace.display())
        })?;
        self.revoked_workspaces.lock().await.remove(&workspace);
        self.runtimes.lock().await.remove(&workspace);
        self.buses.lock().await.remove(&workspace);
        Ok(workspace)
    }

    async fn restore_task_tool_policies(
        &self,
        runtime: &crate::runtime::Runtime,
    ) -> Result<(), String> {
        let runs = self.store.active_task_runs().map_err(|err| err.to_string())?;
        for run in runs {
            let Some(session_id) = run.session_id.as_deref() else { continue };
            let Ok(session) = runtime.manager.get(session_id).await else { continue };
            if session.project_id != runtime.project {
                continue;
            }
            let policy_json = run.effective_policy_json.as_deref().ok_or_else(|| {
                format!("active task run {:?} has no persisted tool policy", run.id)
            })?;
            let policy: neurust::permission::ToolAccessPolicy = serde_json::from_str(policy_json)
                .map_err(|error| {
                format!("active task run {:?} has invalid tool policy: {error}", run.id)
            })?;
            runtime
                .manager
                .set_session_tool_access_policy(session_id, Some(policy))
                .await
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    }
}

fn validate_session_search(query: &str, limit: usize) -> Result<String, String> {
    let query = query.trim();
    if query.is_empty() {
        return Err("search query cannot be empty".to_owned());
    }
    if query.chars().count() > 256 {
        return Err("search query exceeds the 256-character limit".to_owned());
    }
    if limit == 0 {
        return Err("search result limit must be at least 1".to_owned());
    }
    Ok(query.to_owned())
}

fn permission_mode(mode: &str) -> Result<neurust::permission::Mode, String> {
    match mode {
        "terminal" => Ok(neurust::permission::Mode::Prompt),
        "deny" => Ok(neurust::permission::Mode::DenyAll),
        "auto" => Ok(neurust::permission::Mode::AutoAccept),
        "bypass" => Ok(neurust::permission::Mode::Bypass),
        other => Err(format!("unknown daemon client mode `{other}`")),
    }
}

#[cfg(unix)]
fn socket_path() -> PathBuf {
    crate::paths::state_dir().join("runtime").join("daemon.sock")
}

#[cfg(unix)]
fn prepare_system_socket_directory(path: &std::path::Path, gid: libc::gid_t) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;

    let metadata = std::fs::symlink_metadata(path).map_err(|error| {
        format!("cannot inspect system socket directory {}: {error}", path.display())
    })?;
    // SAFETY: `geteuid` takes no pointers and returns this daemon's effective UID.
    let service_uid = unsafe { libc::geteuid() };
    if !metadata.file_type().is_dir()
        || metadata.uid() != service_uid
        || metadata.gid() != gid
        || metadata.mode() & 0o022 != 0
        || metadata.mode() & 0o7777 != 0o2710
    {
        return Err(format!("refusing unsafe system socket directory {}", path.display()));
    }
    Ok(())
}

#[cfg(unix)]
fn home_for_uid(uid: u32) -> Result<PathBuf, String> {
    use std::ffi::CStr;
    use std::os::unix::ffi::OsStrExt;

    let mut record = std::mem::MaybeUninit::<libc::passwd>::zeroed();
    let mut result = std::ptr::null_mut();
    let mut buffer = vec![0_u8; 16 * 1024];
    // SAFETY: record, result, and buffer are writable and live for the call;
    // getpwuid_r initializes result only on success.
    let status = unsafe {
        libc::getpwuid_r(
            uid,
            record.as_mut_ptr(),
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            &mut result,
        )
    };
    if status != 0 || result.is_null() {
        return Err(format!("cannot resolve authenticated OS user {uid}"));
    }
    // SAFETY: successful getpwuid_r initialized `record` and returned its address.
    let record = unsafe { record.assume_init() };
    if record.pw_dir.is_null() {
        return Err(format!("OS user {uid} has no home directory"));
    }
    // SAFETY: pw_dir is a NUL-terminated field in the live account record.
    let home = PathBuf::from(std::ffi::OsStr::from_bytes(unsafe {
        CStr::from_ptr(record.pw_dir).to_bytes()
    }));
    if !home.is_absolute() {
        return Err(format!("OS user {uid} has a non-absolute home directory"));
    }
    Ok(home)
}

#[cfg(any(unix, test))]
fn try_exclusive_file_lock(file: &std::fs::File, path: &std::path::Path) -> Result<(), String> {
    use fs2::FileExt;

    file.try_lock_exclusive().map_err(|error| {
        if error.kind() == std::io::ErrorKind::WouldBlock {
            "another Picogent daemon owns the startup lock".to_owned()
        } else {
            format!("cannot acquire daemon lock {}: {error}", path.display())
        }
    })
}

#[cfg(unix)]
fn acquire_daemon_lock(directory: &std::path::Path) -> Result<std::fs::File, String> {
    use std::fs::OpenOptions;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};

    let path = directory.join("daemon.lock");
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open(&path)
        .map_err(|error| format!("cannot open daemon lock {}: {error}", path.display()))?;
    let metadata = file
        .metadata()
        .map_err(|error| format!("cannot inspect daemon lock {}: {error}", path.display()))?;
    // SAFETY: `geteuid` takes no pointers and returns the effective UID of this process.
    let effective_uid = unsafe { libc::geteuid() };
    if !metadata.file_type().is_file() || metadata.uid() != effective_uid || metadata.nlink() != 1 {
        return Err(format!("refusing unsafe daemon lock file {}", path.display()));
    }
    file.set_permissions(std::fs::Permissions::from_mode(0o600))
        .map_err(|error| format!("cannot protect daemon lock {}: {error}", path.display()))?;
    try_exclusive_file_lock(&file, &path)?;
    Ok(file)
}

pub async fn serve() -> Result<(), String> {
    serve_owned(false).await
}

#[cfg(any(unix, windows))]
fn watch_owner_pipe(shutdown: tokio::sync::watch::Sender<bool>) -> Result<(), String> {
    std::thread::Builder::new()
        .name("daemon-owner".into())
        .spawn(move || {
            let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
            let _ = shutdown.send(true);
        })
        .map(|_| ())
        .map_err(|error| format!("cannot watch daemon owner: {error}"))
}

#[cfg(unix)]
/// Runs a daemon child that exits when its owning launcher disconnects.
pub async fn serve_owned(exit_on_stdin_close: bool) -> Result<(), String> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
    use tokio::net::UnixListener;

    let path = socket_path();
    let parent =
        path.parent().ok_or_else(|| "daemon socket has no parent directory".to_string())?;
    std::fs::create_dir_all(parent)
        .map_err(|err| format!("cannot create daemon directory {}: {err}", parent.display()))?;
    let parent_metadata = std::fs::symlink_metadata(parent).map_err(|error| {
        format!("cannot inspect daemon directory {}: {error}", parent.display())
    })?;
    // SAFETY: `geteuid` takes no pointers and returns the effective UID of this process.
    let effective_uid = unsafe { libc::geteuid() };
    if !parent_metadata.file_type().is_dir() || parent_metadata.uid() != effective_uid {
        return Err(format!("refusing unsafe daemon directory {}", parent.display()));
    }
    std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))
        .map_err(|err| format!("cannot protect daemon directory {}: {err}", parent.display()))?;
    let _daemon_lock = acquire_daemon_lock(parent)?;
    #[cfg(target_os = "linux")]
    {
        let recovered =
            crate::worker_sandbox::recover_orphaned_worker_cgroups(&crate::paths::state_dir())
                .await?;
        if recovered > 0 {
            tracing::warn!(
                target: "picogent::sandbox",
                count = recovered,
                "stopped worker cgroups left by a previous daemon run"
            );
        }
        let recovered =
            crate::container_sandbox::recover_orphaned_containers(&crate::paths::home()).await?;
        if recovered > 0 {
            tracing::warn!(
                target: "picogent::sandbox",
                count = recovered,
                "stopped containers left by a previous daemon run"
            );
        }
    }
    let state = Arc::new(DaemonState::new()?);

    match std::fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.file_type().is_socket() => {
            if metadata.uid() != effective_uid {
                return Err(format!(
                    "refusing daemon socket owned by another uid: {}",
                    path.display()
                ));
            }
            match tokio::net::UnixStream::connect(&path).await {
                Ok(_) => return Err("picogent daemon is already accepting connections".to_string()),
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                    ) =>
                {
                    std::fs::remove_file(&path).map_err(|remove_err| {
                        format!("cannot remove stale daemon socket: {remove_err}")
                    })?;
                }
                Err(err) => {
                    return Err(format!("cannot determine whether daemon is running: {err}"));
                }
            }
        }
        Ok(_) => {
            return Err(format!("refusing to replace non-socket daemon path {}", path.display()));
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(format!("cannot inspect daemon socket {}: {err}", path.display())),
    }

    let listener = UnixListener::bind(&path)
        .map_err(|err| format!("cannot bind daemon socket {}: {err}", path.display()))?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
        .map_err(|err| format!("cannot protect daemon socket {}: {err}", path.display()))?;
    let socket_metadata = std::fs::symlink_metadata(&path)
        .map_err(|err| format!("cannot inspect daemon socket owner: {err}"))?;
    if !socket_metadata.file_type().is_socket() || socket_metadata.uid() != effective_uid {
        return Err(format!("daemon socket identity changed during startup: {}", path.display()));
    }
    let socket_owner = socket_metadata.uid();
    let socket_identity = (socket_metadata.dev(), socket_metadata.ino());
    tracing::info!(socket = %path.display(), "daemon listening");

    let (shutdown, mut stopped) = tokio::sync::watch::channel(false);
    let global_slots =
        Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_TASK_RUNS_PER_USER_DAEMON));
    let scheduler =
        tokio::spawn(scheduler_loop(Arc::clone(&state), shutdown.subscribe(), global_slots));
    if exit_on_stdin_close {
        watch_owner_pipe(shutdown.clone())?;
    }
    let mut terminate =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .map_err(|error| format!("cannot listen for service-manager shutdown: {error}"))?;
    loop {
        tokio::select! {
            changed = stopped.changed() => {
                if changed.is_err() || *stopped.borrow() {
                    break;
                }
            }
            signal = tokio::signal::ctrl_c() => {
                signal.map_err(|error| format!("cannot listen for daemon shutdown: {error}"))?;
                let _ = shutdown.send(true);
                break;
            }
            _ = terminate.recv() => {
                let _ = shutdown.send(true);
                break;
            }
            accepted = listener.accept() => {
                let (stream, _) = accepted.map_err(|err| format!("daemon accept failed: {err}"))?;
                let shutdown = shutdown.clone();
                let state = Arc::clone(&state);
                tokio::spawn(async move {
                    if let Err(err) = handle_unix_connection(stream, socket_owner, shutdown, state).await {
                        tracing::debug!(error = %err, "daemon client disconnected with an error");
                    }
                });
            }
        }
    }
    if let Err(error) = scheduler.await {
        tracing::warn!(target: "picogent::scheduler", %error, "scheduler task did not stop cleanly");
    }
    state.shutdown_workspaces().await;
    drop(listener);
    let current_socket = std::fs::symlink_metadata(&path)
        .map_err(|err| format!("cannot inspect daemon socket during shutdown: {err}"))?;
    if !current_socket.file_type().is_socket()
        || (current_socket.dev(), current_socket.ino()) != socket_identity
    {
        return Err(format!("refusing to remove replaced daemon socket {}", path.display()));
    }
    std::fs::remove_file(&path)
        .map_err(|err| format!("cannot remove daemon socket {}: {err}", path.display()))?;
    Ok(())
}

/// Runs the administrator-installed multi-user daemon. The service manager
/// owns this process; ordinary TUI startup never invokes it.
#[cfg(unix)]
pub async fn serve_system() -> Result<(), String> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
    use tokio::net::UnixListener;

    let policy =
        crate::system_daemon::SystemDaemonConfig::load(&crate::paths::system_config_dir())?;
    let (allowed_gid, members) = crate::system_daemon::group_members(&policy.allowed_group)?;
    let path = crate::paths::system_socket_path();
    let parent =
        path.parent().ok_or_else(|| "system daemon socket has no parent directory".to_string())?;
    prepare_system_socket_directory(parent, allowed_gid)?;
    let _daemon_lock = acquire_daemon_lock(parent)?;

    match std::fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.file_type().is_socket() => {
            // SAFETY: geteuid reads the effective UID of this service process.
            let service_uid = unsafe { libc::geteuid() };
            if metadata.uid() != service_uid || metadata.gid() != allowed_gid {
                return Err(format!("refusing foreign system daemon socket {}", path.display()));
            }
            match tokio::net::UnixStream::connect(&path).await {
                Ok(_) => {
                    return Err(
                        "system Picogent daemon is already accepting connections".to_owned()
                    );
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                    ) => {}
                Err(error) => return Err(format!("cannot probe system daemon socket: {error}")),
            }
            std::fs::remove_file(&path)
                .map_err(|error| format!("cannot remove stale system socket: {error}"))?;
        }
        Ok(_) => {
            return Err(format!("refusing to replace non-socket system path {}", path.display()));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!("cannot inspect system socket {}: {error}", path.display()));
        }
    }

    let listener = UnixListener::bind(&path)
        .map_err(|error| format!("cannot bind system daemon socket {}: {error}", path.display()))?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o660))
        .map_err(|error| format!("cannot protect system daemon socket: {error}"))?;
    let metadata = std::fs::symlink_metadata(&path)
        .map_err(|error| format!("cannot verify system daemon socket: {error}"))?;
    // SAFETY: geteuid reads the effective UID of this service process.
    let service_uid = unsafe { libc::geteuid() };
    let admitted_uids = startup_admitted_uids(&members, service_uid);
    if !metadata.file_type().is_socket()
        || metadata.uid() != service_uid
        || metadata.gid() != allowed_gid
        || metadata.mode() & 0o777 != 0o660
    {
        return Err(format!(
            "system daemon socket failed ownership verification: {}",
            path.display()
        ));
    }
    let socket_identity = (metadata.dev(), metadata.ino());
    tracing::info!(socket = %path.display(), group = %policy.allowed_group, "multi-user daemon listening");

    let state_root = crate::paths::system_data_dir();
    let registry = Arc::new(UserStateRegistry::new(state_root));
    #[cfg(target_os = "linux")]
    {
        let recovered =
            crate::worker_sandbox::recover_orphaned_worker_cgroups(&crate::paths::state_dir())
                .await?;
        if recovered > 0 {
            tracing::warn!(target: "picogent::sandbox", count = recovered, "stopped worker cgroups left by a previous daemon run");
        }
    }
    let (shutdown, mut stopped) = tokio::sync::watch::channel(false);
    let mut schedulers = Vec::new();
    let global_slots = Arc::new(tokio::sync::Semaphore::new(policy.max_scheduled_runs));
    // Restore every listed group member so schedules run without attached TUIs.
    for (uid, home) in members {
        let (state, created) = match registry.state_for(PrincipalId(uid), home.clone()).await {
            Ok(value) => value,
            Err(error) => {
                tracing::error!(uid, %error, "cannot initialize scheduled-task state for group member");
                continue;
            }
        };
        if created {
            #[cfg(target_os = "linux")]
            if let Err(error) = crate::container_sandbox::recover_orphaned_containers(&home).await {
                tracing::warn!(target: "picogent::sandbox", uid, %error, "container recovery failed for user");
            }
            schedulers.push(tokio::spawn(scheduler_loop(
                state,
                shutdown.subscribe(),
                Arc::clone(&global_slots),
            )));
        }
    }
    let mut terminate =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .map_err(|error| format!("cannot listen for service-manager shutdown: {error}"))?;

    loop {
        tokio::select! {
            changed = stopped.changed() => {
                if changed.is_err() || *stopped.borrow() {
                    break;
                }
            }
            signal = tokio::signal::ctrl_c() => {
                signal.map_err(|error| format!("cannot listen for daemon shutdown: {error}"))?;
                let _ = shutdown.send(true);
                break;
            }
            _ = terminate.recv() => {
                let _ = shutdown.send(true);
                break;
            }
            accepted = listener.accept() => {
                let (stream, _) = accepted.map_err(|error| format!("system daemon accept failed: {error}"))?;
                let peer = match stream.peer_cred() {
                    Ok(peer) => peer,
                    Err(error) => {
                        tracing::warn!(%error, "cannot authenticate system daemon peer");
                        continue;
                    }
                };
                let uid = peer.uid();
                if !admitted_uids.contains(&uid) {
                    tracing::warn!(uid, "system daemon peer was not admitted at service startup");
                    continue;
                }
                let home = match home_for_uid(uid) {
                    Ok(home) => home,
                    Err(error) => {
                        tracing::warn!(uid, %error, "cannot resolve system daemon peer account");
                        continue;
                    }
                };
                let (state, created) = match registry.state_for(PrincipalId(uid), home.clone()).await {
                    Ok(value) => value,
                    Err(error) => {
                        tracing::error!(uid, %error, "cannot initialize per-user daemon state");
                        continue;
                    }
                };
                if created {
                    #[cfg(target_os = "linux")]
                    if let Err(error) = crate::container_sandbox::recover_orphaned_containers(&home).await {
                        tracing::warn!(target: "picogent::sandbox", uid, %error, "container recovery failed for user");
                    }
                    schedulers.push(tokio::spawn(scheduler_loop(
                        state.clone(),
                        shutdown.subscribe(),
                        Arc::clone(&global_slots),
                    )));
                }
                let shutdown_for_client = shutdown.clone();
                let can_shutdown = uid == service_uid || uid == 0;
                tokio::spawn(async move {
                    if let Err(error) = handle_connection(stream, shutdown_for_client, state, can_shutdown, Some(uid)).await {
                        tracing::debug!(uid, %error, "system daemon client disconnected with an error");
                    }
                });
            }
        }
    }

    for scheduler in schedulers {
        if let Err(error) = scheduler.await {
            tracing::warn!(target: "picogent::scheduler", %error, "per-user scheduler did not stop cleanly");
        }
    }
    for state in registry.all().await {
        state.shutdown_workspaces().await;
    }
    drop(listener);
    let current = std::fs::symlink_metadata(&path)
        .map_err(|error| format!("cannot inspect system socket during shutdown: {error}"))?;
    if !current.file_type().is_socket() || (current.dev(), current.ino()) != socket_identity {
        return Err(format!("refusing to remove replaced system socket {}", path.display()));
    }
    std::fs::remove_file(&path)
        .map_err(|error| format!("cannot remove system socket {}: {error}", path.display()))?;
    Ok(())
}

#[cfg(not(unix))]
pub async fn serve_system() -> Result<(), String> {
    Err("multi-user system daemon transport is not available on this platform".to_owned())
}

/// Runs the per-user login-session helper that gives the system daemon access
/// to this user's keyring without exposing that keyring to the service account.
#[cfg(unix)]
pub async fn serve_credential_broker() -> Result<(), String> {
    use std::time::Duration;
    use tokio::net::UnixStream;

    let mut terminate =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .map_err(|error| format!("cannot listen for credential broker shutdown: {error}"))?;
    loop {
        let connected = tokio::select! {
            _ = tokio::signal::ctrl_c() => return Ok(()),
            _ = terminate.recv() => return Ok(()),
            result = UnixStream::connect(crate::paths::system_socket_path()) => result,
        };
        match connected {
            Ok(stream) => {
                if let Err(error) = credential_broker_session(stream).await {
                    tracing::warn!(target: "picogent::credentials", %error, "credential broker disconnected");
                }
            }
            Err(error) => {
                tracing::debug!(target: "picogent::credentials", %error, "system daemon unavailable to credential broker");
            }
        }
        tokio::select! {
            _ = tokio::signal::ctrl_c() => return Ok(()),
            _ = terminate.recv() => return Ok(()),
            _ = tokio::time::sleep(Duration::from_secs(2)) => {}
        }
    }
}

#[cfg(not(unix))]
pub async fn serve_credential_broker() -> Result<(), String> {
    Err("per-user OS-keyring broker is not available on this platform".into())
}

#[cfg(unix)]
async fn credential_broker_session(mut stream: tokio::net::UnixStream) -> Result<(), String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let request = Request {
        protocol: PROTOCOL_VERSION,
        operation: "credentials.broker.connect".into(),
        workspace: None,
        mode: None,
        limit: None,
        session: None,
        after: None,
        data: serde_json::to_value(crate::credential_broker::BrokerHandshake {
            protocol: crate::credential_broker::BROKER_PROTOCOL_VERSION,
        })
        .map_err(|error| error.to_string())?,
        client_config: None,
        client_configs: Vec::new(),
    };
    let bytes = encode_request(request)?;
    stream
        .write_all(&(bytes.len() as u32).to_be_bytes())
        .await
        .map_err(|error| error.to_string())?;
    stream.write_all(&bytes).await.map_err(|error| error.to_string())?;
    let mut length = [0_u8; 4];
    stream.read_exact(&mut length).await.map_err(|error| error.to_string())?;
    let length = u32::from_be_bytes(length) as usize;
    if length == 0 || length > MAX_RESPONSE_BYTES {
        return Err("invalid credential broker registration response size".into());
    }
    let mut bytes = vec![0; length];
    stream.read_exact(&mut bytes).await.map_err(|error| error.to_string())?;
    let response: Response = serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
    if response.protocol != PROTOCOL_VERSION || response.status != "ok" {
        return Err(response.data["error"]
            .as_str()
            .unwrap_or("system daemon refused credential broker registration")
            .to_owned());
    }

    loop {
        let mut length = [0_u8; 4];
        stream.read_exact(&mut length).await.map_err(|error| error.to_string())?;
        let length = u32::from_be_bytes(length) as usize;
        if length == 0 || length > crate::credential_broker::MAX_BROKER_SECRET_BYTES + 8192 {
            return Err("invalid credential broker request frame size".into());
        }
        let mut bytes = vec![0; length];
        stream.read_exact(&mut bytes).await.map_err(|error| error.to_string())?;
        let request: crate::credential_broker::BrokerRequest =
            serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
        let id = request.id;
        let result = match request.validate() {
            Ok(()) => {
                tokio::task::spawn_blocking(move || execute_credential_broker_request(request))
                    .await
                    .map_err(|error| format!("credential keyring operation failed: {error}"))?
            }
            Err(error) => Err(error),
        };
        let response = crate::credential_broker::BrokerResponse { id, result };
        let bytes = serde_json::to_vec(&response).map_err(|error| error.to_string())?;
        stream
            .write_all(&(bytes.len() as u32).to_be_bytes())
            .await
            .map_err(|error| error.to_string())?;
        stream.write_all(&bytes).await.map_err(|error| error.to_string())?;
    }
}

#[cfg(unix)]
fn execute_credential_broker_request(
    request: crate::credential_broker::BrokerRequest,
) -> Result<Option<String>, String> {
    use crate::credential_broker::{BrokerField, BrokerOperation};
    use crate::credential_store::{Keyring, SecretField};

    let field = match request.field {
        BrokerField::ApiKey => SecretField::ApiKey,
        BrokerField::Header(name) => SecretField::Header(name),
    };
    match request.operation {
        BrokerOperation::Probe => Keyring::probe().map(|()| None),
        BrokerOperation::Get => Keyring::get(&request.provider, &request.scope, &field),
        BrokerOperation::Set => {
            let secret =
                request.secret.as_deref().ok_or("credential broker set requires a secret")?;
            Keyring::set(&request.provider, &request.scope, &field, secret)?;
            Ok(None)
        }
        BrokerOperation::Delete => {
            Keyring::delete(&request.provider, &request.scope, &field)?;
            Ok(None)
        }
    }
}

#[cfg(unix)]
async fn handle_unix_connection(
    stream: tokio::net::UnixStream,
    socket_owner: u32,
    shutdown: tokio::sync::watch::Sender<bool>,
    state: Arc<DaemonState>,
) -> Result<(), String> {
    let peer = stream
        .peer_cred()
        .map_err(|err| format!("cannot verify daemon peer credentials: {err}"))?;
    verify_unix_peer_uid(peer.uid(), socket_owner)?;
    handle_connection(stream, shutdown, state, true, Some(peer.uid())).await
}

#[cfg(unix)]
fn verify_unix_peer_uid(peer_uid: u32, socket_owner: u32) -> Result<(), String> {
    if peer_uid == socket_owner {
        Ok(())
    } else {
        Err(format!("daemon peer uid {peer_uid} does not match socket owner uid {socket_owner}"))
    }
}

async fn handle_connection<S>(
    mut stream: S,
    shutdown: tokio::sync::watch::Sender<bool>,
    state: Arc<DaemonState>,
    can_shutdown: bool,
    peer_uid: Option<u32>,
) -> Result<(), String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    if let Some(owner_uid) = state.owner_uid
        && peer_uid != Some(owner_uid)
    {
        return Err("daemon connection peer does not match per-user state".to_owned());
    }

    let mut length = [0_u8; 4];
    stream.read_exact(&mut length).await.map_err(|err| err.to_string())?;
    let length = u32::from_be_bytes(length) as usize;
    if length == 0 || length > MAX_REQUEST_BYTES {
        return Err(format!("invalid request frame size {length}"));
    }
    let mut bytes = vec![0; length];
    stream.read_exact(&mut bytes).await.map_err(|err| err.to_string())?;
    let request: Request = serde_json::from_slice(&bytes).map_err(|err| err.to_string())?;
    let compatible = request.protocol == PROTOCOL_VERSION;
    if compatible && request.operation == "credentials.broker.connect" {
        let uid = peer_uid
            .ok_or_else(|| "credential broker requires authenticated Unix IPC".to_string())?;
        verify_broker_principal(state.owner_uid, Some(uid))?;
        let handshake: crate::credential_broker::BrokerHandshake =
            serde_json::from_value(request.data)
                .map_err(|error| format!("invalid credential broker handshake: {error}"))?;
        if handshake.protocol != crate::credential_broker::BROKER_PROTOCOL_VERSION {
            return Err("incompatible credential broker protocol".into());
        }
        let (client, commands, stopped) = crate::credential_broker::BrokerClient::channel();
        let previous = state.credential_broker.lock().await.replace(Arc::clone(&client));
        if let Some(previous) = previous {
            previous.close();
        }
        let response = Response {
            protocol: PROTOCOL_VERSION,
            status: "ok".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            pid: std::process::id(),
            data: serde_json::json!({"registered": true}),
        };
        let response = serde_json::to_vec(&response).map_err(|error| error.to_string())?;
        stream
            .write_all(&(response.len() as u32).to_be_bytes())
            .await
            .map_err(|error| error.to_string())?;
        stream.write_all(&response).await.map_err(|error| error.to_string())?;
        let result = crate::credential_broker::serve(stream, commands, stopped).await;
        let mut registered = state.credential_broker.lock().await;
        if registered.as_ref().is_some_and(|current| Arc::ptr_eq(current, &client)) {
            *registered = None;
        }
        return result;
    }
    if compatible
        && let (Some(workspace), Some(snapshot)) =
            (request.workspace.as_deref(), request.client_config.clone())
        && let Err(error) = state.cache_workspace_config_snapshot(workspace, snapshot).await
    {
        let response = Response {
            protocol: PROTOCOL_VERSION,
            status: "error".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            pid: std::process::id(),
            data: serde_json::json!({"error": error}),
        };
        let response = serde_json::to_vec(&response).map_err(|error| error.to_string())?;
        stream
            .write_all(&(response.len() as u32).to_be_bytes())
            .await
            .map_err(|error| error.to_string())?;
        stream.write_all(&response).await.map_err(|error| error.to_string())?;
        return Ok(());
    }
    for client_config in request.client_configs.iter().filter(|_| compatible).cloned() {
        if let Err(error) = state
            .cache_workspace_config_snapshot(&client_config.workspace, client_config.snapshot)
            .await
        {
            let response = Response {
                protocol: PROTOCOL_VERSION,
                status: "error".to_string(),
                version: env!("CARGO_PKG_VERSION").to_string(),
                pid: std::process::id(),
                data: serde_json::json!({"error": error}),
            };
            let response = serde_json::to_vec(&response).map_err(|error| error.to_string())?;
            stream
                .write_all(&(response.len() as u32).to_be_bytes())
                .await
                .map_err(|error| error.to_string())?;
            stream.write_all(&response).await.map_err(|error| error.to_string())?;
            return Ok(());
        }
    }
    if compatible && request.operation == "session.run" {
        return handle_run_connection(stream, request, state).await;
    }
    if compatible && request.operation == "session.follow" {
        return handle_follow_connection(stream, request, state).await;
    }
    let stopping = compatible && can_shutdown && request.operation == "shutdown";
    let (status, data) = if !compatible {
        ("incompatible", incompatible_protocol_data(request.protocol))
    } else {
        match request.operation.as_str() {
            "health" => (
                "ok",
                serde_json::json!({
                    "system_service": state.owner_uid.is_some(),
                    "worker_sandbox_available": verified_interactive_worker_backend_status().await.is_ok(),
                    "worker_sandbox_warning": worker_sandbox_warning(),
                }),
            ),
            "schedule.status" => {
                match request.data.get("source").and_then(|value| value.as_str()) {
                    Some(source) => ("ok", state.task_status(source).await),
                    None => (
                        "error",
                        serde_json::json!({"error": "schedule.status requires a client config snapshot"}),
                    ),
                }
            }
            "schedule.reload" => {
                match request.data.get("source").and_then(|value| value.as_str()) {
                    Some(source) => match state.reload_tasks(source).await {
                        Ok((generation, enabled, hardlink_override_tasks)) => (
                            "ok",
                            serde_json::json!({
                                "generation": generation,
                                "enabled_tasks": enabled,
                                "hardlink_override_tasks": hardlink_override_tasks,
                            }),
                        ),
                        Err(error) => ("error", serde_json::json!({ "error": error })),
                    },
                    None => (
                        "error",
                        serde_json::json!({"error": "schedule.reload requires a client config snapshot"}),
                    ),
                }
            }
            "credentials.backend.status" => {
                let backend = request.data.get("backend").cloned().and_then(|value| {
                    serde_json::from_value::<crate::credential_store::Backend>(value).ok()
                });
                match backend {
                    Some(crate::credential_store::Backend::Keyring)
                        if state.owner_uid.is_some() =>
                    {
                        let broker = state.credential_broker.lock().await.clone();
                        match broker {
                            Some(broker) => match broker
                                .call(
                                    crate::credential_broker::BrokerOperation::Probe,
                                    "probe",
                                    std::path::Path::new("probe"),
                                    crate::credential_broker::BrokerField::ApiKey,
                                    None,
                                )
                                .await
                            {
                                Ok(_) => (
                                    "ok",
                                    serde_json::json!({"backend": crate::credential_store::Backend::Keyring, "available": true}),
                                ),
                                Err(error) => (
                                    "error",
                                    serde_json::json!({"error": error, "backend": crate::credential_store::Backend::Keyring, "available": false}),
                                ),
                            },
                            None => (
                                "error",
                                serde_json::json!({ "error": "per-user credential broker is unavailable", "backend": crate::credential_store::Backend::Keyring, "available": false }),
                            ),
                        }
                    }
                    Some(crate::credential_store::Backend::Keyring) => {
                        match crate::credential_store::Keyring::probe() {
                            Ok(()) => (
                                "ok",
                                serde_json::json!({"backend": crate::credential_store::Backend::Keyring, "available": true}),
                            ),
                            Err(error) => (
                                "error",
                                serde_json::json!({"error": error, "backend": crate::credential_store::Backend::Keyring, "available": false}),
                            ),
                        }
                    }
                    Some(backend) => ("ok", serde_json::json!({"backend": backend})),
                    None => (
                        "error",
                        serde_json::json!({"error": "client credential backend is required"}),
                    ),
                }
            }
            "credentials.backend.set" => match request.data.get("backend") {
                Some(backend) => match serde_json::from_value::<crate::credential_store::Backend>(
                    backend.clone(),
                ) {
                    Ok(backend) => match validate_credential_backend(&state, backend).await {
                        Ok(()) => ("ok", serde_json::json!({"backend": backend})),
                        Err(error) => ("error", serde_json::json!({"error": error})),
                    },
                    Err(error) => ("error", serde_json::json!({"error": error.to_string()})),
                },
                None => ("error", serde_json::json!({"error": "backend is required"})),
            },
            "credentials.migrate.store" => {
                let result = match request.workspace.as_deref() {
                    Some(workspace) => {
                        store_migration_secret(&state, workspace, request.data).await
                    }
                    None => Err("credentials.migrate.store requires workspace".into()),
                };
                match result {
                    Ok(()) => ("ok", serde_json::json!({"stored": true})),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "credentials.migrate" => {
                let result = match (request.workspace.as_deref(), request.mode.as_deref()) {
                    (Some(workspace), Some(mode)) => {
                        migrate_provider_secrets(&state, workspace, mode).await
                    }
                    _ => Err("credentials.migrate requires workspace and mode".into()),
                };
                match result {
                    Ok(count) => ("ok", serde_json::json!({"migrated": count})),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "shutdown" if can_shutdown => ("stopping", serde_json::Value::Null),
            "shutdown" => (
                "error",
                serde_json::json!({ "error": "system daemon shutdown requires the service account" }),
            ),
            "workspace.open" => {
                let result = match (request.workspace.as_deref(), request.mode.as_deref()) {
                    (Some(workspace), Some(mode)) => {
                        state.runtime(workspace, mode).await.map(|runtime| {
                            serde_json::json!({
                                "workspace": runtime.cwd.to_string_lossy(),
                                "project": runtime.project,
                            })
                        })
                    }
                    _ => Err("workspace.open requires workspace and mode".to_string()),
                };
                match result {
                    Ok(data) => ("ok", data),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "project.init.draft" => {
                let result = match (request.workspace.as_deref(), request.mode.as_deref()) {
                    (Some(workspace), Some(mode)) => match state.runtime(workspace, mode).await {
                        Ok(runtime) => crate::project_init::generate(&runtime).await,
                        Err(error) => Err(error),
                    },
                    _ => Err("project.init.draft requires workspace and mode".to_owned()),
                };
                match result {
                    Ok(draft) => ("ok", serde_json::json!({"draft": draft})),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "project.manifest" => {
                let result = request
                    .workspace
                    .as_deref()
                    .ok_or_else(|| "project.manifest requires workspace".to_owned())
                    .and_then(|workspace| {
                        crate::project_init::scan_manifest(std::path::Path::new(workspace))
                    })
                    .and_then(|manifest| {
                        serde_json::to_value(manifest)
                            .map_err(|error| format!("cannot encode project manifest: {error}"))
                    });
                match result {
                    Ok(data) => ("ok", data),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "workspace.revoke" => match request.workspace.as_deref() {
                Some(workspace) => match state.revoke_workspace(workspace).await {
                    Ok(()) => (
                        "ok",
                        serde_json::json!({
                            "workspace": workspace,
                            "revoked": true,
                            "next_step": "remove the daemon service account's workspace ACL; use workspace restore after access is granted again",
                        }),
                    ),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                },
                None => {
                    ("error", serde_json::json!({"error": "workspace.revoke requires workspace"}))
                }
            },
            "workspace.restore" => match request.workspace.as_deref() {
                Some(workspace) => match state.restore_workspace(workspace).await {
                    Ok(workspace) => {
                        ("ok", serde_json::json!({"workspace": workspace, "revoked": false}))
                    }
                    Err(error) => ("error", serde_json::json!({"error": error})),
                },
                None => {
                    ("error", serde_json::json!({"error": "workspace.restore requires workspace"}))
                }
            },
            "workspace.config.snapshot" => {
                let result = match (request.workspace.as_deref(), request.mode.as_deref()) {
                    (Some(workspace), Some(mode)) => {
                        state.runtime(workspace, mode).await.and_then(|runtime| {
                            let snapshot = runtime_config_snapshot(&runtime)?;
                            serde_json::to_value(snapshot).map_err(|error| error.to_string())
                        })
                    }
                    _ => Err("workspace.config.snapshot requires workspace and mode".to_string()),
                };
                match result {
                    Ok(data) => ("ok", data),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "workspace.prompt_layers" => {
                let result = match (request.workspace.as_deref(), request.mode.as_deref()) {
                    (Some(workspace), Some(mode)) => {
                        workspace_prompt_layers_in_daemon(&state, workspace, mode).await
                    }
                    _ => Err("workspace.prompt_layers requires workspace and mode".to_string()),
                };
                match result {
                    Ok(data) => ("ok", data),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "workspace.config.activate" => {
                let result = match (
                    request.workspace.as_deref(),
                    request.mode.as_deref(),
                    request.client_config.clone(),
                ) {
                    (Some(workspace), Some(mode), Some(snapshot)) => {
                        activate_workspace_config(&state, workspace, mode, snapshot).await
                    }
                    _ => Err("workspace.config.activate requires a client snapshot".to_string()),
                };
                match result {
                    Ok(data) => ("ok", data),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "workspace.config.set" => {
                let result = match (request.workspace.as_deref(), request.mode.as_deref()) {
                    (Some(workspace), Some(mode)) => {
                        if state.owner_uid.is_some() {
                            Err("configuration writes must be performed by the authenticated client".into())
                        } else {
                            apply_workspace_config_set(&state, workspace, mode, request.data).await
                        }
                    }
                    _ => Err("workspace.config.set requires workspace and mode".to_string()),
                };
                match result {
                    Ok(data) => ("ok", data),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "workspace.config.restore" => {
                let result = match (request.workspace.as_deref(), request.mode.as_deref()) {
                    (Some(workspace), Some(mode)) => {
                        if state.owner_uid.is_some() {
                            Err("configuration writes must be performed by the authenticated client".into())
                        } else {
                            apply_workspace_config_restore(&state, workspace, mode, request.data)
                                .await
                        }
                    }
                    _ => Err("workspace.config.restore requires workspace and mode".to_string()),
                };
                match result {
                    Ok(data) => ("ok", data),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "workspace.config.set_many" => {
                let result = match (request.workspace.as_deref(), request.mode.as_deref()) {
                    (Some(workspace), Some(mode)) => {
                        if state.owner_uid.is_some() {
                            Err("configuration writes must be performed by the authenticated client".into())
                        } else {
                            apply_workspace_config_set_many(&state, workspace, mode, request.data)
                                .await
                        }
                    }
                    _ => Err("workspace.config.set_many requires workspace and mode".to_string()),
                };
                match result {
                    Ok(data) => ("ok", data),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "provider.secrets.set" => {
                let result = match (request.workspace.as_deref(), request.mode.as_deref()) {
                    (Some(workspace), Some(mode)) => {
                        apply_provider_secrets(&state, workspace, mode, request.data).await
                    }
                    _ => Err("provider.secrets.set requires workspace and mode".to_string()),
                };
                match result {
                    Ok(data) => ("ok", data),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "workspace.config.remove" => {
                let result = match (request.workspace.as_deref(), request.mode.as_deref()) {
                    (Some(workspace), Some(mode)) => {
                        if state.owner_uid.is_some() {
                            Err("configuration writes must be performed by the authenticated client".into())
                        } else {
                            apply_workspace_config_remove(&state, workspace, mode, request.data)
                                .await
                        }
                    }
                    _ => Err("workspace.config.remove requires workspace and mode".to_string()),
                };
                match result {
                    Ok(data) => ("ok", data),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "workspace.mcp_status" => {
                let result = match (request.workspace.as_deref(), request.mode.as_deref()) {
                    (Some(workspace), Some(mode)) => {
                        let session_id =
                            request.data.get("session_id").and_then(serde_json::Value::as_str);
                        workspace_mcp_status_in_daemon(&state, workspace, mode, session_id).await
                    }
                    _ => Err("workspace.mcp_status requires workspace and mode".to_string()),
                };
                match result {
                    Ok(data) => ("ok", data),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "workspace.lsp_status" => {
                let result = match (request.workspace.as_deref(), request.mode.as_deref()) {
                    (Some(workspace), Some(mode)) => {
                        let session_id =
                            request.data.get("session_id").and_then(serde_json::Value::as_str);
                        workspace_lsp_status_in_daemon(&state, workspace, mode, session_id).await
                    }
                    _ => Err("workspace.lsp_status requires workspace and mode".to_string()),
                };
                match result {
                    Ok(data) => ("ok", data),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "workspace.mcp_reconnect" => {
                let result =
                    match (
                        request.workspace.as_deref(),
                        request.mode.as_deref(),
                        request.data.get("server").and_then(serde_json::Value::as_str),
                    ) {
                        (Some(workspace), Some(mode), Some(server)) if !server.is_empty() => {
                            workspace_mcp_reconnect_in_daemon(&state, workspace, mode, server).await
                        }
                        _ => Err("workspace.mcp_reconnect requires workspace, mode, and server"
                            .to_string()),
                    };
                match result {
                    Ok(data) => ("ok", data),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "workspace.mcp_permission_revoke" => {
                let result = match (
                    request.workspace.as_deref(),
                    request.mode.as_deref(),
                    request.data.get("action").and_then(serde_json::Value::as_str),
                    request.data.get("resource").and_then(serde_json::Value::as_str),
                ) {
                    (Some(workspace), Some(mode), Some(action), Some(resource)) => {
                        workspace_mcp_permission_revoke_in_daemon(
                            &state, workspace, mode, action, resource,
                        )
                        .await
                    }
                    _ => Err(
                        "workspace.mcp_permission_revoke requires workspace, mode, action, and resource"
                            .to_string(),
                    ),
                };
                match result {
                    Ok(data) => ("ok", data),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "workspace.command_tool_permission" => {
                let result = match (
                    request.workspace.as_deref(),
                    request.mode.as_deref(),
                    request.data.get("tool").and_then(serde_json::Value::as_str),
                    request.data.get("grant").and_then(serde_json::Value::as_bool),
                ) {
                    (Some(workspace), Some(mode), Some(tool), Some(grant)) => {
                        workspace_command_tool_permission_in_daemon(
                            &state, workspace, mode, tool, grant,
                        )
                        .await
                    }
                    _ => Err(
                        "workspace.command_tool_permission requires workspace, mode, tool, and grant"
                            .to_string(),
                    ),
                };
                match result {
                    Ok(data) => ("ok", data),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "workspace.catalog_refresh" => {
                let result = match (request.workspace.as_deref(), request.mode.as_deref()) {
                    (Some(workspace), Some(mode)) => {
                        workspace_catalog_refresh_in_daemon(&state, workspace, mode).await
                    }
                    _ => Err("workspace.catalog_refresh requires workspace and mode".to_string()),
                };
                match result {
                    Ok(data) => ("ok", data),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "workspace.local_models" => {
                let result = match (request.workspace.as_deref(), request.mode.as_deref()) {
                    (Some(workspace), Some(mode)) => {
                        let provider =
                            request.data.get("provider").and_then(serde_json::Value::as_str);
                        workspace_local_models_in_daemon(&state, workspace, mode, provider).await
                    }
                    _ => Err("workspace.local_models requires workspace and mode".to_string()),
                };
                match result {
                    Ok(data) => ("ok", data),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "workspace.provider_health" => {
                let result = match (request.workspace.as_deref(), request.mode.as_deref()) {
                    (Some(workspace), Some(mode)) => {
                        workspace_provider_health_in_daemon(&state, workspace, mode).await
                    }
                    _ => Err("workspace.provider_health requires workspace and mode".to_string()),
                };
                match result {
                    Ok(data) => ("ok", data),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "workspace.chatgpt_models" => {
                let result = match (request.workspace.as_deref(), request.mode.as_deref()) {
                    (Some(workspace), Some(mode)) => {
                        workspace_chatgpt_models_in_daemon(&state, workspace, mode).await
                    }
                    _ => Err("workspace.chatgpt_models requires workspace and mode".to_string()),
                };
                match result {
                    Ok(data) => ("ok", data),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "workspace.reload" => {
                let result = match (request.workspace.as_deref(), request.mode.as_deref()) {
                    (Some(workspace), Some(mode)) => state.runtime(workspace, mode).await,
                    _ => Err("workspace.reload requires workspace and mode".to_string()),
                };
                match result {
                    Ok(runtime) => {
                        let reload = if state.owner_uid.is_some()
                            && let Some(snapshot) = request.client_config.clone()
                        {
                            let broker = state.credential_broker.lock().await.clone();
                            runtime.reload_with_client_snapshot(snapshot, broker).await
                        } else {
                            runtime.reload().await
                        };
                        match reload {
                            Ok(report) => (
                                "ok",
                                serde_json::json!({
                                    "reconnected": report.reconnected,
                                    "removed": report.removed,
                                    "failed": report.failed,
                                    "tools": report.tools,
                                }),
                            ),
                            Err(error) => ("error", serde_json::json!({"error": error})),
                        }
                    }
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "sessions.list" => {
                let result = match (request.workspace.as_deref(), request.mode.as_deref()) {
                    (Some(workspace), Some(mode)) => {
                        let limit = request.limit.unwrap_or(10).min(1000);
                        let offset = request
                            .data
                            .get("offset")
                            .and_then(serde_json::Value::as_u64)
                            .unwrap_or(0)
                            .min(1_000_000) as usize;
                        state
                            .runtime(workspace, mode)
                            .await
                            .and_then(|runtime| {
                                runtime
                                    .store
                                    .sessions_page(&runtime.project, limit, offset)
                                    .map_err(|err| err.to_string())
                            })
                            .and_then(|sessions| {
                                serde_json::to_value(sessions).map_err(|err| err.to_string())
                            })
                    }
                    _ => Err("sessions.list requires workspace and mode".to_string()),
                };
                match result {
                    Ok(data) if !data.is_null() => ("ok", data),
                    Ok(_) => ("error", serde_json::json!({"error": "could not encode sessions"})),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "sessions.search" => {
                let query = request.data.get("query").and_then(serde_json::Value::as_str);
                let limit = request.limit.unwrap_or(20).min(100);
                let result = match (request.workspace.as_deref(), request.mode.as_deref(), query) {
                    (Some(workspace), Some(mode), Some(query)) => {
                        async {
                            let query = validate_session_search(query, limit)?;
                            let runtime = state.runtime(workspace, mode).await?;
                            runtime
                                .store
                                .search_messages(&runtime.project, &query, limit)
                                .map_err(|error| error.to_string())
                        }
                        .await
                    }
                    (_, _, None) => Err("sessions.search requires a query".to_owned()),
                    _ => Err("sessions.search requires workspace and mode".to_owned()),
                }
                .and_then(|hits| serde_json::to_value(hits).map_err(|error| error.to_string()));
                match result {
                    Ok(data) => ("ok", data),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "usage.report" => {
                let days = request.limit.unwrap_or(30);
                let result = if days <= 3650 {
                    usage_report_in_daemon(
                        &state,
                        request.workspace.as_deref(),
                        request.mode.as_deref().unwrap_or("terminal"),
                        days as u32,
                        request
                            .data
                            .get("all")
                            .and_then(serde_json::Value::as_bool)
                            .unwrap_or(false),
                    )
                    .await
                } else {
                    Err("usage.report days must be between 0 and 3650".to_string())
                };
                match result {
                    Ok(data) => ("ok", data),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "session.create" => {
                let result = match (request.workspace.as_deref(), request.mode.as_deref()) {
                    (Some(workspace), Some(mode)) => {
                        create_session_in_daemon(&state, workspace, mode, request.data).await
                    }
                    _ => Err("session.create requires workspace and mode".to_string()),
                };
                match result {
                    Ok(data) => ("ok", data),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "session.plan.get" | "session.plan.set" => {
                let result = match (
                    request.workspace.as_deref(),
                    request.mode.as_deref(),
                    request.session.as_deref(),
                ) {
                    (Some(workspace), Some(mode), Some(session_id)) => {
                        session_plan_in_daemon(
                            &state,
                            workspace,
                            mode,
                            session_id,
                            (request.operation == "session.plan.set").then_some(request.data),
                        )
                        .await
                    }
                    _ => {
                        Err(format!("{} requires workspace, mode, and session", request.operation))
                    }
                };
                match result {
                    Ok(data) => ("ok", data),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "session.prompt_layers.get"
            | "session.prompt_layers.set"
            | "session.prompt_layers.reset" => {
                let result = match (
                    request.workspace.as_deref(),
                    request.mode.as_deref(),
                    request.session.as_deref(),
                ) {
                    (Some(workspace), Some(mode), Some(session_id)) => {
                        session_prompt_layers_in_daemon(
                            &state,
                            workspace,
                            mode,
                            session_id,
                            (request.operation == "session.prompt_layers.set")
                                .then_some(request.data),
                            request.operation == "session.prompt_layers.reset",
                        )
                        .await
                    }
                    _ => {
                        Err(format!("{} requires workspace, mode, and session", request.operation))
                    }
                };
                match result {
                    Ok(data) => ("ok", data),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "session.tasks.get" | "session.tasks.set" => {
                let result = match (
                    request.workspace.as_deref(),
                    request.mode.as_deref(),
                    request.session.as_deref(),
                ) {
                    (Some(workspace), Some(mode), Some(session_id)) => {
                        session_tasks_in_daemon(
                            &state,
                            workspace,
                            mode,
                            session_id,
                            (request.operation == "session.tasks.set").then_some(request.data),
                        )
                        .await
                    }
                    _ => {
                        Err(format!("{} requires workspace, mode, and session", request.operation))
                    }
                };
                match result {
                    Ok(data) => ("ok", data),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "session.shell_egress.get" => {
                let result = match (
                    request.workspace.as_deref(),
                    request.mode.as_deref(),
                    request.session.as_deref(),
                ) {
                    (Some(workspace), Some(mode), Some(session_id)) => {
                        session_shell_egress_in_daemon(&state, workspace, mode, session_id, None)
                            .await
                    }
                    _ => Err("session.shell_egress.get requires workspace, mode, and session"
                        .to_string()),
                };
                match result {
                    Ok(data) => ("ok", data),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "session.shell_egress.set" => {
                let result = match (
                    request.workspace.as_deref(),
                    request.mode.as_deref(),
                    request.session.as_deref(),
                ) {
                    (Some(workspace), Some(mode), Some(session_id)) => {
                        session_shell_egress_in_daemon(
                            &state,
                            workspace,
                            mode,
                            session_id,
                            Some(request.data),
                        )
                        .await
                    }
                    _ => Err("session.shell_egress.set requires workspace, mode, and session"
                        .to_string()),
                };
                match result {
                    Ok(data) => ("ok", data),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "session.sandbox_modes.get" => {
                let result = match (
                    request.workspace.as_deref(),
                    request.mode.as_deref(),
                    request.session.as_deref(),
                ) {
                    (Some(workspace), Some(mode), Some(session_id)) => {
                        session_sandbox_modes_in_daemon(&state, workspace, mode, session_id, None)
                            .await
                    }
                    _ => Err("session.sandbox_modes.get requires workspace, mode, and session"
                        .to_string()),
                };
                match result {
                    Ok(data) => ("ok", data),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "session.sandbox_modes.set" => {
                let result = match (
                    request.workspace.as_deref(),
                    request.mode.as_deref(),
                    request.session.as_deref(),
                ) {
                    (Some(workspace), Some(mode), Some(session_id)) => {
                        session_sandbox_modes_in_daemon(
                            &state,
                            workspace,
                            mode,
                            session_id,
                            Some(request.data),
                        )
                        .await
                    }
                    _ => Err("session.sandbox_modes.set requires workspace, mode, and session"
                        .to_string()),
                };
                match result {
                    Ok(data) => ("ok", data),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "checkpoint.list" | "checkpoint.create" | "checkpoint.apply" => {
                let operation = match request.operation.as_str() {
                    "checkpoint.list" => parse_checkpoint_approvals(&request.data)
                        .map(|approvals| crate::checkpoints::Operation::List { approvals }),
                    "checkpoint.create" => {
                        match request.data.get("name").and_then(serde_json::Value::as_str) {
                            Some(name) => {
                                parse_checkpoint_approvals(&request.data).map(|approvals| {
                                    crate::checkpoints::Operation::Create {
                                        name: name.to_owned(),
                                        approvals,
                                    }
                                })
                            }
                            None => Err("checkpoint.create requires a name".to_owned()),
                        }
                    }
                    "checkpoint.apply" => request
                        .data
                        .get("checkpoint")
                        .cloned()
                        .ok_or_else(|| "checkpoint.apply requires a checkpoint".to_owned())
                        .and_then(|checkpoint| {
                            let approvals = parse_checkpoint_approvals(&request.data)?;
                            serde_json::from_value::<crate::checkpoints::Checkpoint>(checkpoint)
                                .map(|checkpoint| crate::checkpoints::Operation::Apply {
                                    checkpoint,
                                    approvals,
                                })
                                .map_err(|error| format!("invalid checkpoint: {error}"))
                        }),
                    _ => unreachable!("checkpoint operation is selected by the match arm"),
                };
                let result =
                    match (request.workspace.as_deref(), request.mode.as_deref(), operation) {
                        (Some(workspace), Some(mode), Ok(operation)) => {
                            match state.runtime(workspace, mode).await {
                                Ok(runtime) => runtime.checkpoint(operation).await,
                                Err(error) => Err(error),
                            }
                        }
                        (_, _, Err(error)) => Err(error),
                        _ => Err("checkpoint operation requires workspace and mode".to_owned()),
                    };
                match result {
                    Ok(data) => ("ok", data),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "session.prompt" => {
                let result = match (
                    request.workspace.as_deref(),
                    request.mode.as_deref(),
                    request.session.as_deref(),
                ) {
                    (Some(workspace), Some(mode), Some(session_id)) => {
                        prompt_session_in_daemon(&state, workspace, mode, session_id, request.data)
                            .await
                    }
                    _ => Err("session.prompt requires workspace, mode, and session".to_string()),
                };
                match result {
                    Ok(data) => ("ok", data),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "session.permission_mode.set" => {
                let result = match (
                    request.workspace.as_deref(),
                    request.mode.as_deref(),
                    request.session.as_deref(),
                ) {
                    (Some(workspace), Some(mode), Some(session_id)) => {
                        session_permission_mode_set_in_daemon(
                            &state,
                            workspace,
                            mode,
                            session_id,
                            request.data,
                        )
                        .await
                    }
                    _ => Err("session.permission_mode.set requires workspace, mode, and session"
                        .to_owned()),
                };
                match result {
                    Ok(data) => ("ok", data),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "command.expand" => {
                let result = match (
                    request.workspace.as_deref(),
                    request.mode.as_deref(),
                    request.session.as_deref(),
                ) {
                    (Some(workspace), Some(mode), Some(session_id)) => {
                        expand_command_in_daemon(&state, workspace, mode, session_id, request.data)
                            .await
                    }
                    _ => Err("command.expand requires workspace, mode, and session".to_string()),
                };
                match result {
                    Ok(data) => ("ok", data),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "session.check" => {
                let result = match (
                    request.workspace.as_deref(),
                    request.mode.as_deref(),
                    request.session.as_deref(),
                ) {
                    (Some(workspace), Some(mode), Some(session_id)) => {
                        session_check_in_daemon(&state, workspace, mode, session_id, request.data)
                            .await
                    }
                    _ => Err("session.check requires workspace, mode, and session".to_owned()),
                };
                match result {
                    Ok(data) => ("ok", data),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "session.tool.preflight" => {
                let result =
                    match (
                        request.workspace.as_deref(),
                        request.mode.as_deref(),
                        request.session.as_deref(),
                    ) {
                        (Some(workspace), Some(mode), Some(session_id)) => {
                            session_tool_preflight_in_daemon(
                                &state,
                                workspace,
                                mode,
                                session_id,
                                request.data,
                            )
                            .await
                        }
                        _ => Err("session.tool.preflight requires workspace, mode, and session"
                            .to_owned()),
                    };
                match result {
                    Ok(()) => ("ok", serde_json::json!(true)),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "session.interrupt" => {
                let result = match (
                    request.workspace.as_deref(),
                    request.mode.as_deref(),
                    request.session.as_deref(),
                ) {
                    (Some(workspace), Some(mode), Some(session_id)) => {
                        interrupt_session_in_daemon(&state, workspace, mode, session_id).await
                    }
                    _ => Err("session.interrupt requires workspace, mode, and session".to_string()),
                };
                match result {
                    Ok(data) => ("ok", data),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "session.close" => {
                let result = match (
                    request.workspace.as_deref(),
                    request.mode.as_deref(),
                    request.session.as_deref(),
                ) {
                    (Some(workspace), Some(mode), Some(session_id)) => {
                        close_session_in_daemon(&state, workspace, mode, session_id).await
                    }
                    _ => Err("session.close requires workspace, mode, and session".to_string()),
                };
                match result {
                    Ok(data) => ("ok", data),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "session.mutate" => {
                let result = match (request.workspace.as_deref(), request.mode.as_deref()) {
                    (Some(workspace), Some(mode)) => {
                        mutate_session_in_daemon(
                            &state,
                            workspace,
                            mode,
                            request.session.as_deref().unwrap_or_default(),
                            request.data,
                        )
                        .await
                    }
                    _ => Err("session.mutate requires workspace and mode".to_string()),
                };
                match result {
                    Ok(data) => ("ok", data),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "session.children" => {
                let result = match (request.workspace.as_deref(), request.mode.as_deref()) {
                    (Some(workspace), Some(mode)) => {
                        children_in_daemon(
                            &state,
                            workspace,
                            mode,
                            request.session.as_deref().unwrap_or_default(),
                        )
                        .await
                    }
                    _ => Err("session.children requires workspace, mode, and session".to_string()),
                };
                match result {
                    Ok(data) => ("ok", data),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "session.delegations" => {
                let result = match (request.workspace.as_deref(), request.mode.as_deref()) {
                    (Some(workspace), Some(mode)) => {
                        delegations_in_daemon(
                            &state,
                            workspace,
                            mode,
                            request.session.as_deref().unwrap_or_default(),
                        )
                        .await
                    }
                    _ => {
                        Err("session.delegations requires workspace, mode, and session".to_string())
                    }
                };
                match result {
                    Ok(data) => ("ok", data),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "session.read" => {
                let result = match (request.workspace.as_deref(), request.mode.as_deref()) {
                    (Some(workspace), Some(mode)) => {
                        let id = request.session.as_deref().unwrap_or_default();
                        state.runtime(workspace, mode).await.and_then(|runtime| {
                            let session = runtime
                                .store
                                .session(id)
                                .map_err(|err| err.to_string())?
                                .filter(|session| session.project_id == runtime.project)
                                .ok_or_else(|| format!("session `{id}` not found"))?;
                            let history = runtime
                                .store
                                .messages_with_parts(id, 10_000)
                                .map_err(|err| err.to_string())?;
                            let messages: Vec<_> = history
                                .iter()
                                .map(|entry| {
                                    serde_json::json!({
                                        "id": entry.message.id,
                                        "role": entry.message.role,
                                        "created": entry.message.created_at,
                                        "finish": entry.message.finish,
                                        "error": entry.message.error,
                                        "tokens": entry.message.tokens,
                                        "cost": entry.message.cost,
                                        "parts": entry.parts,
                                    })
                                })
                                .collect();
                            Ok(serde_json::json!({
                                "session": crate::commands::session_json(&session),
                                "duration": crate::commands::age(session.created_at, session.updated_at),
                                "messages": messages,
                            }))
                        })
                    }
                    _ => Err("session.read requires workspace and mode".to_string()),
                };
                match result {
                    Ok(data) => ("ok", data),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "session.transcript" => {
                let result = match (
                    request.workspace.as_deref(),
                    request.mode.as_deref(),
                    request.session.as_deref(),
                ) {
                    (Some(workspace), Some(mode), Some(id)) => {
                        session_transcript_in_daemon(
                            &state,
                            workspace,
                            mode,
                            id,
                            request.limit.unwrap_or(500).min(1000),
                            request.data.get("offset").and_then(serde_json::Value::as_u64).map(
                                |offset| {
                                    offset.min(i64::MAX as u64).min(usize::MAX as u64) as usize
                                },
                            ),
                        )
                        .await
                    }
                    _ => {
                        Err("session.transcript requires workspace, mode, and session".to_string())
                    }
                };
                match result {
                    Ok(data) => ("ok", data),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "session.export" => {
                let result = match (
                    request.workspace.as_deref(),
                    request.mode.as_deref(),
                    request.session.as_deref(),
                ) {
                    (Some(workspace), Some(mode), Some(session_id)) => {
                        let format = request
                            .data
                            .get("format")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("markdown");
                        session_export_in_daemon(&state, workspace, mode, session_id, format).await
                    }
                    _ => Err("session.export requires workspace, mode, and session".to_owned()),
                };
                match result {
                    Ok(content) => ("ok", serde_json::Value::String(content)),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "session.share" => {
                let result = match (
                    request.workspace.as_deref(),
                    request.mode.as_deref(),
                    request.session.as_deref(),
                ) {
                    (Some(workspace), Some(mode), Some(session_id)) => {
                        let format = request
                            .data
                            .get("format")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("html");
                        let redact = request
                            .data
                            .get("redact")
                            .and_then(serde_json::Value::as_bool)
                            .unwrap_or(true);
                        session_share_in_daemon(&state, workspace, mode, session_id, format, redact)
                            .await
                    }
                    _ => Err("session.share requires workspace, mode, and session".to_owned()),
                };
                match result {
                    Ok(content) => ("ok", serde_json::Value::String(content)),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "session.inbox" => {
                let result = match (
                    request.workspace.as_deref(),
                    request.mode.as_deref(),
                    request.session.as_deref(),
                ) {
                    (Some(workspace), Some(mode), Some(id)) => {
                        session_inbox_in_daemon(&state, workspace, mode, id).await
                    }
                    _ => Err("session.inbox requires workspace, mode, and session".to_string()),
                };
                match result {
                    Ok(data) => ("ok", data),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "session.revert_state" => {
                let result =
                    match (
                        request.workspace.as_deref(),
                        request.mode.as_deref(),
                        request.session.as_deref(),
                    ) {
                        (Some(workspace), Some(mode), Some(id)) => {
                            session_revert_state_in_daemon(
                                &state,
                                workspace,
                                mode,
                                id,
                                request.data.get("from").and_then(serde_json::Value::as_str),
                            )
                            .await
                        }
                        _ => Err("session.revert_state requires workspace, mode, and session"
                            .to_string()),
                    };
                match result {
                    Ok(data) => ("ok", data),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "session.cursor" => {
                let result = match (
                    request.workspace.as_deref(),
                    request.mode.as_deref(),
                    request.session.as_deref(),
                ) {
                    (Some(workspace), Some(mode), Some(id)) => {
                        session_cursor_in_daemon(&state, workspace, mode, id).await
                    }
                    _ => Err("session.cursor requires workspace, mode, and session".to_string()),
                };
                match result {
                    Ok(cursor) => ("ok", serde_json::json!({"cursor": cursor})),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "workspace.agents" => match request.workspace.as_deref() {
                Some(workspace) => {
                    match workspace_agents_in_daemon(&state, workspace, "terminal").await {
                        Ok(agents) => ("ok", serde_json::json!({"agents": agents})),
                        Err(error) => ("error", serde_json::json!({"error": error})),
                    }
                }
                None => {
                    ("error", serde_json::json!({"error": "workspace.agents requires workspace"}))
                }
            },
            "workspace.agent.configured" => match request.workspace.as_deref() {
                Some(workspace) => {
                    let result = state
                        .runtime(workspace, "terminal")
                        .await
                        .map(|runtime| neurust::agent::load(&runtime.config));
                    match result {
                        Ok(agents) => match serde_json::to_value(agents) {
                            Ok(data) => ("ok", data),
                            Err(error) => {
                                ("error", serde_json::json!({"error": error.to_string()}))
                            }
                        },
                        Err(error) => ("error", serde_json::json!({"error": error})),
                    }
                }
                None => (
                    "error",
                    serde_json::json!({"error": "workspace.agent.configured requires workspace"}),
                ),
            },
            "session.shell_jobs" => {
                let result = match (
                    request.workspace.as_deref(),
                    request.mode.as_deref(),
                    request.session.as_deref(),
                ) {
                    (Some(workspace), Some(mode), Some(id)) => {
                        session_shell_jobs_in_daemon(&state, workspace, mode, id).await
                    }
                    _ => {
                        Err("session.shell_jobs requires workspace, mode, and session".to_string())
                    }
                };
                match result {
                    Ok(jobs) => ("ok", serde_json::json!({"jobs": jobs})),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "session.shell_output" => {
                let result = match (
                    request.workspace.as_deref(),
                    request.mode.as_deref(),
                    request.session.as_deref(),
                    request.data.get("job_id").and_then(serde_json::Value::as_str),
                    request.data.get("cursor").and_then(serde_json::Value::as_u64),
                    request.data.get("limit").and_then(serde_json::Value::as_u64),
                ) {
                    (
                        Some(workspace),
                        Some(mode),
                        Some(session),
                        Some(job),
                        Some(cursor),
                        Some(limit),
                    ) => {
                        session_shell_output_in_daemon(
                            &state,
                            workspace,
                            mode,
                            session,
                            job,
                            cursor,
                            usize::try_from(limit).unwrap_or(usize::MAX),
                        )
                        .await
                    }
                    _ => Err("session.shell_output requires workspace, mode, session, job_id, cursor, and limit".to_string()),
                };
                match result {
                    Ok(chunk) => ("ok", serde_json::json!({"chunk": chunk})),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "session.shell_kill" => {
                let result = match (
                    request.workspace.as_deref(),
                    request.mode.as_deref(),
                    request.session.as_deref(),
                    request.data.get("job_id").and_then(serde_json::Value::as_str),
                ) {
                    (Some(workspace), Some(mode), Some(session), Some(job)) => {
                        session_shell_kill_in_daemon(&state, workspace, mode, session, job).await
                    }
                    _ => Err("session.shell_kill requires workspace, mode, session, and job_id"
                        .to_string()),
                };
                match result {
                    Ok(stopped) => ("ok", serde_json::json!({"stopped": stopped})),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "session.replay" => {
                let result = match (
                    request.workspace.as_deref(),
                    request.mode.as_deref(),
                    request.session.as_deref(),
                ) {
                    (Some(workspace), Some(mode), Some(id)) => {
                        session_replay_in_daemon(
                            &state,
                            workspace,
                            mode,
                            id,
                            request.after.unwrap_or_default(),
                        )
                        .await
                    }
                    _ => Err("session.replay requires workspace, mode, and session".to_string()),
                };
                match result {
                    Ok(data) => ("ok", data),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "permission.reply" => {
                let result = match request.workspace.as_deref() {
                    Some(workspace) => permission_reply(&state, workspace, request.data).await,
                    None => Err("permission.reply requires a workspace".to_string()),
                };
                match result {
                    Ok(data) => ("ok", data),
                    Err(error) if error == "permission request not found" => {
                        ("stale", serde_json::json!({"error": error}))
                    }
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            "interaction.answer" => {
                let result = match request.workspace.as_deref() {
                    Some(workspace) => interaction_answer(&state, workspace, request.data).await,
                    None => Err("interaction.answer requires a workspace".to_string()),
                };
                match result {
                    Ok(true) => ("ok", serde_json::json!({"accepted": true})),
                    Ok(false) => ("stale", serde_json::json!({"accepted": false})),
                    Err(error) => ("error", serde_json::json!({"error": error})),
                }
            }
            _ => ("unknown_operation", serde_json::Value::Null),
        }
    };
    let response = Response {
        protocol: PROTOCOL_VERSION,
        status: status.to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        pid: std::process::id(),
        data,
    };
    let mut bytes = serde_json::to_vec(&response).map_err(|err| err.to_string())?;
    if bytes.len() > MAX_RESPONSE_BYTES {
        let response = Response {
            protocol: PROTOCOL_VERSION,
            status: "error".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            pid: std::process::id(),
            data: serde_json::json!({"error": "daemon response exceeds maximum frame size"}),
        };
        bytes = serde_json::to_vec(&response).map_err(|err| err.to_string())?;
    }
    stream.write_all(&(bytes.len() as u32).to_be_bytes()).await.map_err(|err| err.to_string())?;
    stream.write_all(&bytes).await.map_err(|err| err.to_string())?;
    stream.shutdown().await.map_err(|err| err.to_string())?;
    if stopping {
        let _ = shutdown.send(true);
    }
    Ok(())
}

fn incompatible_protocol_data(requested: u16) -> serde_json::Value {
    serde_json::json!({
        "requested_protocol": requested,
        "supported_protocols": [PROTOCOL_VERSION],
        "error": format!(
            "daemon protocol {requested} is unsupported; this daemon supports protocol {PROTOCOL_VERSION}"
        ),
    })
}

fn verify_broker_principal(owner_uid: Option<u32>, peer_uid: Option<u32>) -> Result<(), String> {
    match (owner_uid, peer_uid) {
        (Some(owner), Some(peer)) if owner == peer => Ok(()),
        (Some(_), Some(_)) => {
            Err("credential broker peer does not match the per-user daemon state".into())
        }
        _ => Err("credential broker requires authenticated per-user system IPC".into()),
    }
}

async fn activate_workspace_config(
    state: &DaemonState,
    workspace: &str,
    mode: &str,
    snapshot: crate::config_model::ConfigSnapshot,
) -> Result<serde_json::Value, String> {
    let runtime = state.runtime(workspace, mode).await?;
    let reload = if state.owner_uid.is_some() {
        let broker = state.credential_broker.lock().await.clone();
        runtime.reload_with_client_snapshot(snapshot, broker).await?
    } else {
        runtime.reload().await?
    };
    let snapshot = runtime_config_snapshot(&runtime)?;
    Ok(serde_json::json!({
        "snapshot": snapshot,
        "reconnected": reload.reconnected,
        "removed": reload.removed,
        "failed": reload.failed,
        "tools": reload.tools,
    }))
}

async fn apply_workspace_config_set(
    state: &DaemonState,
    workspace: &str,
    mode: &str,
    data: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let area: crate::config_model::ConfigArea =
        serde_json::from_value(data.get("area").cloned().ok_or("config update requires an area")?)
            .map_err(|error| format!("invalid config area: {error}"))?;
    let key = data
        .get("key")
        .and_then(serde_json::Value::as_str)
        .filter(|key| !key.is_empty())
        .ok_or("config update requires a key")?;
    let value = data.get("value").cloned().ok_or("config update requires a value")?;
    if key.split('.').any(|part| part.is_empty() || part == "..") {
        return Err("config key contains an invalid path component".into());
    }

    let runtime = state.runtime(workspace, mode).await?;
    {
        let mut walk = runtime
            .config_walk
            .lock()
            .map_err(|_| "workspace config is unavailable".to_string())?;
        if let Some(provider_id) = key.strip_prefix("provider.") {
            if provider_id.is_empty() || provider_id.contains('.') {
                return Err("provider config update requires a provider id".into());
            }
            walk.set_provider(area, provider_id, value).map_err(|error| error.to_string())?;
        } else {
            walk.set(area, key, value).map_err(|error| error.to_string())?;
        }
    }

    let reload = runtime.reload().await?;
    let snapshot = runtime_config_snapshot(&runtime)?;
    Ok(serde_json::json!({
        "snapshot": snapshot,
        "reconnected": reload.reconnected,
        "removed": reload.removed,
        "failed": reload.failed,
        "tools": reload.tools,
    }))
}

async fn apply_workspace_config_restore(
    state: &DaemonState,
    workspace: &str,
    mode: &str,
    data: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let area: crate::config_model::ConfigArea =
        serde_json::from_value(data.get("area").cloned().ok_or("config restore requires an area")?)
            .map_err(|error| format!("invalid config area: {error}"))?;
    let key = data
        .get("key")
        .and_then(serde_json::Value::as_str)
        .filter(|key| !key.is_empty())
        .ok_or("config restore requires a key")?;
    if key.split('.').any(|part| part.is_empty() || part == "..") {
        return Err("config key contains an invalid path component".into());
    }
    let remove = data.get("remove").and_then(serde_json::Value::as_bool).unwrap_or(false);
    let value = data.get("value").cloned();
    let runtime = state.runtime(workspace, mode).await?;
    {
        let mut walk = runtime
            .config_walk
            .lock()
            .map_err(|_| "workspace config is unavailable".to_string())?;
        let edit = if remove {
            walk.remove(area, key)
        } else {
            walk.set(area, key, value.ok_or("config restore requires a value")?)
        };
        match edit {
            Ok(()) => {}
            Err(crate::config_model::ConfigEditError::MissingFile(edit)) => {
                walk.restore_and_set(&edit)?;
            }
            Err(crate::config_model::ConfigEditError::Other(error)) => return Err(error),
        }
    }
    let reload = runtime.reload().await?;
    let snapshot = runtime_config_snapshot(&runtime)?;
    Ok(serde_json::json!({
        "snapshot": snapshot,
        "reconnected": reload.reconnected,
        "removed": reload.removed,
        "failed": reload.failed,
        "tools": reload.tools,
    }))
}

async fn apply_workspace_config_set_many(
    state: &DaemonState,
    workspace: &str,
    mode: &str,
    data: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let area: crate::config_model::ConfigArea =
        serde_json::from_value(data.get("area").cloned().ok_or("config update requires an area")?)
            .map_err(|error| format!("invalid config area: {error}"))?;
    let raw_updates = data
        .get("updates")
        .and_then(serde_json::Value::as_array)
        .filter(|updates| !updates.is_empty())
        .ok_or("config update requires at least one update")?;
    let updates = raw_updates
        .iter()
        .map(|update| {
            let key = update
                .get("key")
                .and_then(serde_json::Value::as_str)
                .filter(|key| !key.is_empty())
                .ok_or("config update requires a key")?;
            if key.split('.').any(|part| part.is_empty() || part == "..") {
                return Err("config key contains an invalid path component".to_string());
            }
            let value = update.get("value").cloned().ok_or("config update requires a value")?;
            Ok((key.to_string(), value))
        })
        .collect::<Result<Vec<_>, String>>()?;
    let runtime = state.runtime(workspace, mode).await?;
    {
        let mut walk = runtime
            .config_walk
            .lock()
            .map_err(|_| "workspace config is unavailable".to_string())?;
        walk.set_many(area, &updates).map_err(|error| error.to_string())?;
    }
    let reload = runtime.reload().await?;
    let snapshot = runtime_config_snapshot(&runtime)?;
    Ok(serde_json::json!({
        "snapshot": snapshot,
        "reconnected": reload.reconnected,
        "removed": reload.removed,
        "failed": reload.failed,
        "tools": reload.tools,
    }))
}

async fn apply_provider_secrets(
    state: &DaemonState,
    workspace: &str,
    mode: &str,
    data: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let area: crate::config_model::ConfigArea =
        serde_json::from_value(data.get("area").cloned().ok_or("secret update requires an area")?)
            .map_err(|error| format!("invalid config area: {error}"))?;
    let provider = data
        .get("provider")
        .and_then(serde_json::Value::as_str)
        .filter(|provider| {
            !provider.is_empty()
                && provider
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        })
        .ok_or("secret update requires a valid provider id")?;
    let updates = data
        .get("secrets")
        .and_then(serde_json::Value::as_array)
        .filter(|updates| !updates.is_empty())
        .ok_or("secret update requires at least one secret")?;
    let runtime = state.runtime(workspace, mode).await?;
    let (backend, scope) = {
        let walk = runtime
            .config_walk
            .lock()
            .map_err(|_| "workspace config is unavailable".to_string())?;
        (walk.credential_backend, walk.target_for(area))
    };
    let broker =
        if state.owner_uid.is_some() && backend == crate::credential_store::Backend::Keyring {
            Some(
                state
                    .credential_broker
                    .lock()
                    .await
                    .clone()
                    .ok_or_else(|| "per-user credential broker is unavailable".to_string())?,
            )
        } else {
            None
        };

    for update in updates {
        let field = update
            .get("field")
            .and_then(serde_json::Value::as_str)
            .ok_or("provider secret is missing its field")?;
        let value = update
            .get("value")
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or("provider secret value cannot be empty")?;
        let field = match field {
            "api_key" => crate::credential_store::SecretField::ApiKey,
            header if header.strip_prefix("header:").is_some() => {
                let name = header[7..].to_string();
                crate::config_model::validate_provider_secret_header(&name)?;
                crate::credential_store::SecretField::Header(name)
            }
            _ => return Err("unsupported provider secret field".into()),
        };
        match backend {
            crate::credential_store::Backend::Config => {
                if state.owner_uid.is_some() {
                    return Err(
                        "config-file credential writes must be performed by the client".into()
                    );
                }
                let field_name = match &field {
                    crate::credential_store::SecretField::ApiKey => "api_key".to_string(),
                    crate::credential_store::SecretField::Header(name) => {
                        format!("header:{name}")
                    }
                };
                runtime
                    .config_walk
                    .lock()
                    .map_err(|_| "workspace config is unavailable".to_string())?
                    .set_provider_secret(area, provider, &field_name, value)
                    .map_err(|error| error.to_string())?;
            }
            crate::credential_store::Backend::Keyring => {
                if let Some(broker) = &broker {
                    let broker_field = match &field {
                        crate::credential_store::SecretField::ApiKey => {
                            crate::credential_broker::BrokerField::ApiKey
                        }
                        crate::credential_store::SecretField::Header(name) => {
                            crate::credential_broker::BrokerField::Header(name.clone())
                        }
                    };
                    broker
                        .call(
                            crate::credential_broker::BrokerOperation::Set,
                            provider,
                            &scope,
                            broker_field,
                            Some(value.to_string()),
                        )
                        .await?;
                } else {
                    crate::credential_store::Keyring::set(provider, &scope, &field, value)?;
                }
            }
        }
    }

    let reload = if state.owner_uid.is_some() {
        let snapshot =
            state.client_config_snapshot(std::path::Path::new(workspace)).await?.ok_or_else(
                || "client config snapshot is required for credential reload".to_string(),
            )?;
        runtime.reload_with_client_snapshot(snapshot, broker).await?
    } else {
        runtime.reload().await?
    };
    let snapshot = runtime_config_snapshot(&runtime)?;
    Ok(serde_json::json!({
        "snapshot": snapshot,
        "reconnected": reload.reconnected,
        "removed": reload.removed,
        "failed": reload.failed,
        "tools": reload.tools,
    }))
}

async fn set_credential_backend(
    state: &DaemonState,
    backend: crate::credential_store::Backend,
) -> Result<(), String> {
    if state.owner_uid.is_some() && backend == crate::credential_store::Backend::Keyring {
        return Err(
            "system daemon keyring access requires the per-user credential broker, which is unavailable"
                .to_owned(),
        );
    }
    if backend == crate::credential_store::Backend::Keyring {
        crate::credential_store::Keyring::probe()?;
    }
    let identity = &state.identity;
    let previous = crate::credential_store::backend(&identity.paths().config_dir)?;
    if previous == backend {
        return Ok(());
    }
    let runtimes = {
        let runtimes = state.runtimes.lock().await;
        runtimes.values().filter_map(|cell| cell.get().cloned()).collect::<Vec<_>>()
    };
    crate::credential_store::set_backend(&identity.paths().config_dir, backend)?;
    for runtime in &runtimes {
        if let Err(error) = runtime.reload().await {
            let rollback =
                crate::credential_store::set_backend(&identity.paths().config_dir, previous);
            for runtime in &runtimes {
                let _ = runtime.reload().await;
            }
            return match rollback {
                Ok(()) => Err(format!("credential backend change was rolled back: {error}")),
                Err(rollback_error) => Err(format!(
                    "credential backend reload failed: {error}; rollback failed: {rollback_error}"
                )),
            };
        }
    }
    Ok(())
}

async fn validate_credential_backend(
    state: &DaemonState,
    backend: crate::credential_store::Backend,
) -> Result<(), String> {
    if backend == crate::credential_store::Backend::Config {
        return Ok(());
    }
    if state.owner_uid.is_some() {
        let broker = state
            .credential_broker
            .lock()
            .await
            .clone()
            .ok_or_else(|| "per-user credential broker is unavailable".to_string())?;
        broker
            .call(
                crate::credential_broker::BrokerOperation::Probe,
                "probe",
                std::path::Path::new("probe"),
                crate::credential_broker::BrokerField::ApiKey,
                None,
            )
            .await?;
        Ok(())
    } else {
        crate::credential_store::Keyring::probe()
    }
}

async fn store_migration_secret(
    state: &DaemonState,
    workspace: &str,
    data: serde_json::Value,
) -> Result<(), String> {
    let workspace = canonical_workspace_path(workspace)?;
    let snapshot = state
        .client_config_snapshot(&workspace)
        .await?
        .ok_or_else(|| "client config snapshot is required for credential migration".to_string())?;
    let source = data
        .get("source")
        .and_then(serde_json::Value::as_str)
        .map(std::path::PathBuf::from)
        .ok_or_else(|| "credential migration requires a source config path".to_string())?;
    let provider = data
        .get("provider")
        .and_then(serde_json::Value::as_str)
        .filter(|provider| {
            !provider.is_empty()
                && provider
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        })
        .ok_or("credential migration requires a valid provider id")?;
    let field = data
        .get("field")
        .and_then(serde_json::Value::as_str)
        .ok_or("credential migration is missing its field")?;
    let value = data
        .get("value")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or("credential migration secret cannot be empty")?;
    if value.len() > crate::credential_broker::MAX_BROKER_SECRET_BYTES {
        return Err("credential migration secret exceeds its size limit".into());
    }

    let layer = snapshot
        .layers
        .iter()
        .find(|layer| layer.path == source && layer.area != crate::config_model::ConfigArea::System)
        .ok_or_else(|| {
            "credential migration source is outside the client config snapshot".to_string()
        })?;
    let marker =
        layer.values["provider"][provider]["_picogentSecretPresence"].as_object().ok_or_else(
            || "credential migration provider is not in the client config snapshot".to_string(),
        )?;
    let broker_field = match field {
        "api_key" if marker.get("api_key").and_then(serde_json::Value::as_bool) == Some(true) => {
            crate::credential_broker::BrokerField::ApiKey
        }
        header if header.starts_with("header:") => {
            let name = &header[7..];
            crate::config_model::validate_provider_secret_header(name)?;
            let listed = marker
                .get("headers")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|headers| headers.iter().any(|value| value.as_str() == Some(name)));
            if !listed {
                return Err(
                    "credential migration header is not marked secret in the source layer".into()
                );
            }
            crate::credential_broker::BrokerField::Header(name.to_string())
        }
        "api_key" => {
            return Err(
                "credential migration API key is not marked secret in the source layer".into()
            );
        }
        _ => return Err("unsupported provider credential migration field".into()),
    };

    if state.owner_uid.is_some() {
        let broker = state
            .credential_broker
            .lock()
            .await
            .clone()
            .ok_or_else(|| "per-user credential broker is unavailable".to_string())?;
        broker
            .call(
                crate::credential_broker::BrokerOperation::Set,
                provider,
                &source,
                broker_field,
                Some(value.to_string()),
            )
            .await?;
    } else {
        let field = match broker_field {
            crate::credential_broker::BrokerField::ApiKey => {
                crate::credential_store::SecretField::ApiKey
            }
            crate::credential_broker::BrokerField::Header(name) => {
                crate::credential_store::SecretField::Header(name)
            }
        };
        crate::credential_store::Keyring::set(provider, &source, &field, value)?;
    }
    Ok(())
}

async fn migrate_provider_secrets(
    state: &DaemonState,
    workspace: &str,
    mode: &str,
) -> Result<usize, String> {
    if state.owner_uid.is_some() {
        return Err(
            "provider-secret migration requires the per-user credential broker in system mode"
                .to_owned(),
        );
    }
    crate::credential_store::Keyring::probe()?;
    let runtime = state.runtime(workspace, mode).await?;
    let secrets = runtime
        .config_walk
        .lock()
        .map_err(|_| "workspace config is unavailable".to_string())?
        .provider_secrets();

    for (scope, provider, field, value) in &secrets {
        let field = if field == "api_key" {
            crate::credential_store::SecretField::ApiKey
        } else if let Some(name) = field.strip_prefix("header:") {
            crate::credential_store::SecretField::Header(name.to_string())
        } else {
            return Err("unsupported provider secret field during migration".into());
        };
        crate::credential_store::Keyring::set(provider, scope, &field, value)?;
    }

    set_credential_backend(state, crate::credential_store::Backend::Keyring).await?;
    {
        let mut walk = runtime
            .config_walk
            .lock()
            .map_err(|_| "workspace config is unavailable".to_string())?;
        for (scope, provider, field, _) in &secrets {
            walk.remove_provider_secret_at(scope, provider, field)
                .map_err(|error| error.to_string())?;
        }
    }
    runtime.reload().await?;
    Ok(secrets.len())
}

async fn apply_workspace_config_remove(
    state: &DaemonState,
    workspace: &str,
    mode: &str,
    data: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let area: crate::config_model::ConfigArea =
        serde_json::from_value(data.get("area").cloned().ok_or("config removal requires an area")?)
            .map_err(|error| format!("invalid config area: {error}"))?;
    let key = data
        .get("key")
        .and_then(serde_json::Value::as_str)
        .filter(|key| !key.is_empty())
        .ok_or("config removal requires a key")?;
    let runtime = state.runtime(workspace, mode).await?;
    {
        let mut walk = runtime
            .config_walk
            .lock()
            .map_err(|_| "workspace config is unavailable".to_string())?;
        walk.remove(area, key).map_err(|error| error.to_string())?;
    }
    let reload = runtime.reload().await?;
    let snapshot = runtime_config_snapshot(&runtime)?;
    Ok(serde_json::json!({
        "snapshot": snapshot,
        "reconnected": reload.reconnected,
        "removed": reload.removed,
        "failed": reload.failed,
        "tools": reload.tools,
    }))
}

fn runtime_config_snapshot(
    runtime: &crate::runtime::Runtime,
) -> Result<crate::config_model::ConfigSnapshot, String> {
    let backend = crate::credential_store::backend(&runtime.identity.paths().config_dir)?;
    let walk =
        runtime.config_walk.lock().map_err(|_| "workspace config is unavailable".to_string())?;
    let mut snapshot = walk.redacted_snapshot();
    if backend == crate::credential_store::Backend::Keyring
        && let Some(providers) = walk.tree.get("provider").and_then(toml::Value::as_table)
    {
        for (provider_id, provider) in providers {
            let fallback =
                walk.source_for(&format!("provider.{provider_id}")).unwrap_or(&runtime.cwd);
            let api_scope = walk.provider_secret_source(provider_id, "api_key").unwrap_or(fallback);
            let api_key = crate::credential_store::Keyring::get(
                provider_id,
                api_scope,
                &crate::credential_store::SecretField::ApiKey,
            )?
            .is_some();
            let mut authorization = false;
            let mut other_headers = false;
            if let Some(headers) = provider.get("headers").and_then(toml::Value::as_table) {
                for name in headers.keys().filter(|name| {
                    crate::config_model::validate_provider_secret_header(name).is_ok()
                }) {
                    let scope = walk
                        .provider_secret_source(provider_id, &format!("header:{name}"))
                        .unwrap_or(api_scope);
                    if crate::credential_store::Keyring::get(
                        provider_id,
                        scope,
                        &crate::credential_store::SecretField::Header(name.clone()),
                    )?
                    .is_some()
                    {
                        if name.eq_ignore_ascii_case("authorization") {
                            authorization = true;
                        } else {
                            other_headers = true;
                        }
                    }
                }
            }
            if let Some(entry) = snapshot
                .tree
                .get_mut("provider")
                .and_then(serde_json::Value::as_object_mut)
                .and_then(|providers| providers.get_mut(provider_id))
                .and_then(serde_json::Value::as_object_mut)
            {
                let previous = entry
                    .get("_picogentSecretPresence")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                entry.insert(
                        "_picogentSecretPresence".into(),
                        serde_json::json!({
                            "api_key": api_key || previous["api_key"].as_bool().unwrap_or(false),
                            "authorization": authorization || previous["authorization"].as_bool().unwrap_or(false),
                            "other_headers": other_headers || previous["other_headers"].as_bool().unwrap_or(false),
                        }),
                    );
            }
        }
    }
    crate::config_model::checked_config_snapshot(snapshot)
}

async fn permission_reply(
    state: &DaemonState,
    workspace: &str,
    data: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let id = data
        .get("id")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "permission.reply requires an id".to_string())?;
    let reply = data
        .get("reply")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "permission.reply requires a reply".to_string())?;
    if !matches!(
        reply,
        neurust::permission::REPLY_ONCE
            | neurust::permission::REPLY_ALWAYS
            | neurust::permission::REPLY_REJECT
    ) {
        return Err("permission reply must be once, always, or reject".to_string());
    }
    let runtime = state.runtime(workspace, "terminal").await?;
    runtime.permissions.reply(id, reply.to_string()).await.map_err(|err| err.to_string())?;
    Ok(serde_json::json!({"accepted": true}))
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CreateSessionRequest {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub parent_id: Option<String>,
    #[serde(default)]
    pub forked_from: Option<String>,
    #[serde(default)]
    pub permission_mode: Option<neurust::permission::Mode>,
}

impl From<CreateSessionRequest> for neurust::session::CreateOptions {
    fn from(request: CreateSessionRequest) -> Self {
        Self {
            id: None,
            title: request.title,
            agent: request.agent,
            model: request.model,
            parent_id: request.parent_id,
            forked_from: request.forked_from,
            permission_mode: request.permission_mode,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SessionPromptRequest {
    pub input: neurust::session::PromptInput,
    #[serde(default)]
    pub queue: bool,
}

fn session_in_workspace(
    runtime: &crate::runtime::Runtime,
    session_id: &str,
) -> Result<neurust_store::Session, String> {
    project_session(
        runtime.store.session(session_id).map_err(|err| err.to_string())?,
        &runtime.project,
        session_id,
    )
}

fn project_session(
    session: Option<neurust_store::Session>,
    project_id: &str,
    session_id: &str,
) -> Result<neurust_store::Session, String> {
    session
        .filter(|session| session.project_id == project_id)
        .ok_or_else(|| format!("session `{session_id}` not found in this workspace"))
}

async fn create_session_in_daemon(
    state: &DaemonState,
    workspace: &str,
    mode: &str,
    data: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let mut request: CreateSessionRequest = serde_json::from_value(data)
        .map_err(|err| format!("invalid session.create data: {err}"))?;
    request.permission_mode.get_or_insert(permission_mode(mode)?);
    let runtime = state.runtime(workspace, mode).await?;
    for related_session in
        [request.parent_id.as_deref(), request.forked_from.as_deref()].into_iter().flatten()
    {
        session_in_workspace(&runtime, related_session)?;
    }
    let session = runtime.manager.create(request.into()).await.map_err(|err| err.to_string())?;
    serde_json::to_value(session).map_err(|err| err.to_string())
}

async fn session_plan_in_daemon(
    state: &DaemonState,
    workspace: &str,
    mode: &str,
    session_id: &str,
    update: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    let runtime = state.runtime(workspace, mode).await?;
    let session = session_in_workspace(&runtime, session_id)?;
    let key = crate::coding_plan::key(&runtime.project, &session.id);
    if let Some(data) = update {
        let plan: crate::coding_plan::Plan = serde_json::from_value(data)
            .map_err(|error| format!("invalid session plan: {error}"))?;
        plan.validate()?;
        let value = serde_json::to_string(&plan).map_err(|error| error.to_string())?;
        runtime
            .store
            .set_kv(&key, &value)
            .map_err(|error| format!("could not save session plan: {error}"))?;
        return serde_json::to_value(plan).map_err(|error| error.to_string());
    }

    let value = runtime
        .store
        .get_kv(&key)
        .map_err(|error| format!("could not load session plan: {error}"))?;
    match value {
        Some(value) => {
            let plan: crate::coding_plan::Plan = serde_json::from_str(&value)
                .map_err(|error| format!("stored session plan is invalid: {error}"))?;
            plan.validate()?;
            serde_json::to_value(plan).map_err(|error| error.to_string())
        }
        None => Ok(serde_json::Value::Null),
    }
}

async fn session_prompt_layers_in_daemon(
    state: &DaemonState,
    workspace: &str,
    mode: &str,
    session_id: &str,
    update: Option<serde_json::Value>,
    reset: bool,
) -> Result<serde_json::Value, String> {
    let runtime = state.runtime(workspace, mode).await?;
    session_in_workspace(&runtime, session_id)?;
    if reset {
        runtime
            .manager
            .clear_session_prompt_layers(session_id)
            .await
            .map_err(|error| error.to_string())?;
    } else if let Some(data) = update {
        let layers: neurust::prompt::PromptLayers = serde_json::from_value(data)
            .map_err(|error| format!("invalid session prompt layers: {error}"))?;
        layers.validate().map_err(|error| error.to_string())?;
        runtime
            .manager
            .set_session_prompt_layers(session_id, layers)
            .await
            .map_err(|error| error.to_string())?;
    }
    Ok(crate::prompt_layers::view(&runtime.manager.session_prompt_layers(session_id)))
}

async fn session_tasks_in_daemon(
    state: &DaemonState,
    workspace: &str,
    mode: &str,
    session_id: &str,
    update: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    let runtime = state.runtime(workspace, mode).await?;
    let session = session_in_workspace(&runtime, session_id)?;
    let key = crate::coding_tasks::key(&runtime.project, &session.id);
    if let Some(data) = update {
        let tasks: crate::coding_tasks::TaskList = serde_json::from_value(data)
            .map_err(|error| format!("invalid session tasks: {error}"))?;
        tasks.validate()?;
        let value = serde_json::to_string(&tasks).map_err(|error| error.to_string())?;
        runtime
            .store
            .set_kv(&key, &value)
            .map_err(|error| format!("could not save session tasks: {error}"))?;
        return serde_json::to_value(tasks).map_err(|error| error.to_string());
    }
    let value = runtime
        .store
        .get_kv(&key)
        .map_err(|error| format!("could not load session tasks: {error}"))?;
    match value {
        Some(value) => {
            let tasks: crate::coding_tasks::TaskList = serde_json::from_str(&value)
                .map_err(|error| format!("stored session tasks are invalid: {error}"))?;
            tasks.validate()?;
            serde_json::to_value(tasks).map_err(|error| error.to_string())
        }
        None => serde_json::to_value(crate::coding_tasks::TaskList::default())
            .map_err(|error| error.to_string()),
    }
}

async fn session_shell_egress_in_daemon(
    state: &DaemonState,
    workspace: &str,
    mode: &str,
    session_id: &str,
    update: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    let runtime = state.runtime(workspace, mode).await?;
    session_in_workspace(&runtime, session_id)?;
    if let Some(data) = update {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Update {
            destinations: Vec<neurust::tool::NetworkDestination>,
        }
        let Update { mut destinations } = serde_json::from_value(data)
            .map_err(|error| format!("invalid session shell egress list: {error}"))?;
        for destination in &mut destinations {
            destination.host = destination.host.trim().trim_end_matches('.').to_ascii_lowercase();
            let is_ip = destination.host.parse::<std::net::IpAddr>().is_ok();
            let valid_hostname = destination.host.chars().all(|character| {
                character.is_ascii_alphanumeric() || matches!(character, '.' | '-')
            });
            if destination.host.is_empty()
                || (!is_ip && !valid_hostname)
                || destination.host.starts_with('.')
                || destination.host.starts_with('-')
            {
                return Err(format!("invalid shell egress host {:?}", destination.host));
            }
            if destination.port == 0 {
                return Err("shell egress ports must be between 1 and 65535".into());
            }
        }
        destinations
            .sort_by(|left, right| left.host.cmp(&right.host).then(left.port.cmp(&right.port)));
        destinations.dedup();
        runtime
            .store
            .set_session_egress_allowlist(session_id, destinations.clone())
            .map_err(|error| error.to_string())?;
        runtime
            .manager
            .set_session_egress_allowlist(session_id, destinations.clone())
            .await
            .map_err(|error| error.to_string())?;
    }
    let destinations =
        runtime.store.session_egress_allowlist(session_id).map_err(|error| error.to_string())?;
    runtime
        .manager
        .set_session_egress_allowlist(session_id, destinations.clone())
        .await
        .map_err(|error| error.to_string())?;
    serde_json::to_value(destinations).map_err(|error| error.to_string())
}

async fn session_sandbox_modes_in_daemon(
    state: &DaemonState,
    workspace: &str,
    mode: &str,
    session_id: &str,
    update: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    let runtime = state.runtime(workspace, mode).await?;
    session_in_workspace(&runtime, session_id)?;
    if let Some(data) = update {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Update {
            modes: std::collections::BTreeMap<
                crate::security_policy::SandboxCapability,
                crate::security_policy::SandboxSelection,
            >,
        }
        let Update { modes } = serde_json::from_value(data)
            .map_err(|error| format!("invalid session sandbox modes: {error}"))?;
        let policy = runtime
            .config_walk
            .lock()
            .map_err(|_| "workspace security policy is unavailable".to_string())?
            .effective_security_policy
            .clone();
        for (capability, selection) in &modes {
            policy
                .validate_sandbox_selection(*capability, *selection)
                .map_err(|error| error.to_string())?;
        }
        let modes: std::collections::BTreeMap<_, _> = modes
            .into_iter()
            .map(|(capability, selection)| {
                (
                    capability.as_key().to_owned(),
                    neurust::permission::SandboxSelection {
                        mode: selection.mode.to_neurust(),
                        acknowledged: selection.acknowledged,
                        network_scope: selection
                            .network_scope
                            .map(crate::security_policy::NetworkScope::to_neurust),
                        network_scope_acknowledged: selection.network_scope_acknowledged,
                    },
                )
            })
            .collect();
        runtime
            .store
            .set_session_sandbox_modes(session_id, modes.clone())
            .map_err(|error| error.to_string())?;
        runtime
            .manager
            .set_session_sandbox_modes(session_id, modes)
            .await
            .map_err(|error| error.to_string())?;
    }
    let stored =
        runtime.store.session_sandbox_modes(session_id).map_err(|error| error.to_string())?;
    let modes: std::collections::BTreeMap<_, _> = stored
        .into_iter()
        .map(|(key, selection)| {
            let capability = serde_json::from_value::<crate::security_policy::SandboxCapability>(
                serde_json::Value::String(key.clone()),
            )
            .map_err(|_| format!("stored unknown sandbox capability `{key}`"))?;
            Ok((
                capability,
                crate::security_policy::SandboxSelection {
                    mode: match selection.mode {
                        neurust::permission::SandboxMode::Secure => {
                            crate::security_policy::SandboxMode::Secure
                        }
                        neurust::permission::SandboxMode::Minimal => {
                            crate::security_policy::SandboxMode::Minimal
                        }
                        neurust::permission::SandboxMode::Off => {
                            crate::security_policy::SandboxMode::Off
                        }
                    },
                    acknowledged: selection.acknowledged,
                    network_scope: selection.network_scope.map(|scope| match scope {
                        neurust::permission::NetworkScope::BrokeredDestinations => {
                            crate::security_policy::NetworkScope::BrokeredDestinations
                        }
                        neurust::permission::NetworkScope::DirectPublic => {
                            crate::security_policy::NetworkScope::DirectPublic
                        }
                        neurust::permission::NetworkScope::PrivateOnly => {
                            crate::security_policy::NetworkScope::PrivateOnly
                        }
                        neurust::permission::NetworkScope::Unrestricted => {
                            crate::security_policy::NetworkScope::Unrestricted
                        }
                    }),
                    network_scope_acknowledged: selection.network_scope_acknowledged,
                },
            ))
        })
        .collect::<Result<_, String>>()?;
    serde_json::to_value(modes).map_err(|error| error.to_string())
}

async fn session_transcript_in_daemon(
    state: &DaemonState,
    workspace: &str,
    mode: &str,
    session_id: &str,
    limit: usize,
    offset: Option<usize>,
) -> Result<serde_json::Value, String> {
    let runtime = state.runtime(workspace, mode).await?;
    let session = session_in_workspace(&runtime, session_id)?;
    let history = match offset {
        Some(offset) => runtime
            .store
            .messages_page_with_parts(session_id, offset, limit)
            .map_err(|err| err.to_string())?,
        None => {
            runtime.store.messages_with_parts(session_id, limit).map_err(|err| err.to_string())?
        }
    };
    let (message_count, part_count) =
        runtime.store.transcript_counts(session_id).map_err(|err| err.to_string())?;
    let messages: Vec<_> = history
        .into_iter()
        .map(|entry| serde_json::json!({"message": entry.message, "parts": entry.parts}))
        .collect();
    Ok(serde_json::json!({
        "session": crate::commands::session_json(&session),
        "messages": messages,
        "message_count": message_count,
        "part_count": part_count,
    }))
}

async fn session_export_in_daemon(
    state: &DaemonState,
    workspace: &str,
    mode: &str,
    session_id: &str,
    format: &str,
) -> Result<String, String> {
    let format = match format {
        "markdown" => crate::cli::ExportFormat::Markdown,
        "json" => crate::cli::ExportFormat::Json,
        _ => return Err("session export format must be `markdown` or `json`".to_owned()),
    };
    let runtime = state.runtime(workspace, mode).await?;
    session_in_workspace(&runtime, session_id)?;
    let data = crate::commands::sessions::session_data(&runtime, session_id)?;
    crate::commands::sessions::render_export(&data, format)
}

async fn session_share_in_daemon(
    state: &DaemonState,
    workspace: &str,
    mode: &str,
    session_id: &str,
    format: &str,
    redact: bool,
) -> Result<String, String> {
    let format = match format {
        "html" => crate::cli::ShareFormat::Html,
        "json" => crate::cli::ShareFormat::Json,
        _ => return Err("session share format must be `html` or `json`".to_owned()),
    };
    let runtime = state.runtime(workspace, mode).await?;
    session_in_workspace(&runtime, session_id)?;
    let data = crate::commands::sessions::session_data(&runtime, session_id)?;
    crate::commands::sessions::render_share(&data, format, redact)
}

async fn session_inbox_in_daemon(
    state: &DaemonState,
    workspace: &str,
    mode: &str,
    session_id: &str,
) -> Result<serde_json::Value, String> {
    let runtime = state.runtime(workspace, mode).await?;
    let session = session_in_workspace(&runtime, session_id)?;
    let items = runtime.manager.inbox(&session.id).map_err(|err| err.to_string())?;
    Ok(serde_json::Value::Array(
        items
            .into_iter()
            .filter(|item| item.is_pending())
            .map(|item| {
                serde_json::json!({
                    "id": item.id,
                    "kind": item.kind,
                    "payload": item.payload,
                    "delivery": item.delivery.as_str(),
                    "enqueued_at": item.enqueued_at,
                })
            })
            .collect(),
    ))
}

async fn session_shell_jobs_in_daemon(
    state: &DaemonState,
    workspace: &str,
    mode: &str,
    session_id: &str,
) -> Result<Vec<neurust::shell::Job>, String> {
    let runtime = state.runtime(workspace, mode).await?;
    let session = session_in_workspace(&runtime, session_id)?;
    Ok(runtime.manager.shell.list(Some(&session.id)).await)
}

async fn session_shell_output_in_daemon(
    state: &DaemonState,
    workspace: &str,
    mode: &str,
    session_id: &str,
    job_id: &str,
    cursor: u64,
    limit: usize,
) -> Result<ShellChunk, String> {
    let runtime = state.runtime(workspace, mode).await?;
    let session = session_in_workspace(&runtime, session_id)?;
    let jobs = runtime.manager.shell.list(Some(&session.id)).await;
    if !jobs.iter().any(|job| job.id == job_id) {
        return Err(format!("shell job `{job_id}` not found in this session"));
    }
    if limit == 0 || limit > 256 * 1024 {
        return Err("shell output limit must be between 1 and 262144 bytes".to_string());
    }
    let chunk = runtime.manager.shell.output(job_id, cursor, limit).await?;
    Ok(ShellChunk {
        text: chunk.text,
        cursor: chunk.cursor,
        remaining: chunk.remaining,
        outcome: chunk.outcome,
    })
}

async fn session_shell_kill_in_daemon(
    state: &DaemonState,
    workspace: &str,
    mode: &str,
    session_id: &str,
    job_id: &str,
) -> Result<bool, String> {
    let runtime = state.runtime(workspace, mode).await?;
    let session = session_in_workspace(&runtime, session_id)?;
    let jobs = runtime.manager.shell.list(Some(&session.id)).await;
    if !jobs.iter().any(|job| job.id == job_id) {
        return Err(format!("shell job `{job_id}` not found in this session"));
    }
    Ok(runtime.manager.shell.kill(job_id).await)
}

async fn session_replay_in_daemon(
    state: &DaemonState,
    workspace: &str,
    mode: &str,
    session_id: &str,
    after: i64,
) -> Result<serde_json::Value, String> {
    let runtime = state.runtime(workspace, mode).await?;
    let session = runtime
        .store
        .session(session_id)
        .map_err(|err| err.to_string())?
        .filter(|session| session.project_id == runtime.project);
    let Some(session) = session else {
        return serde_json::to_value(neurust::log::EventPage::default())
            .map_err(|err| err.to_string());
    };
    let page = runtime.manager.replay(&session.id, after).map_err(|err| err.to_string())?;
    serde_json::to_value(page).map_err(|err| err.to_string())
}

async fn session_revert_state_in_daemon(
    state: &DaemonState,
    workspace: &str,
    mode: &str,
    session_id: &str,
    from: Option<&str>,
) -> Result<serde_json::Value, String> {
    let runtime = state.runtime(workspace, mode).await?;
    let session = session_in_workspace(&runtime, session_id)?;
    let revert_count = runtime.store.revert_count(&session.id).map_err(|err| err.to_string())?;
    let said_since = runtime
        .store
        .anything_said_since_last_revert(&session.id)
        .map_err(|err| err.to_string())?;
    let undoable = runtime.store.undoable_revert(&session.id).map_err(|err| err.to_string())?;
    let counts = from
        .map(|from| runtime.store.count_from(&session.id, Some(from)))
        .transpose()
        .map_err(|err| err.to_string())?;
    Ok(serde_json::json!({
        "revert_guard": {
            "undoable": revert_count == 0 || !said_since,
            "previous_reverts": revert_count,
        },
        "undoable_revert": undoable,
        "removed_counts": counts.map(|(messages, parts)| serde_json::json!({
            "messages": messages,
            "parts": parts,
        })),
    }))
}

async fn session_cursor_in_daemon(
    state: &DaemonState,
    workspace: &str,
    mode: &str,
    session_id: &str,
) -> Result<i64, String> {
    let runtime = state.runtime(workspace, mode).await?;
    let session = session_in_workspace(&runtime, session_id)?;
    runtime.manager.replay_cursor(&session.id).map_err(|err| err.to_string())
}

async fn workspace_catalog_refresh_in_daemon(
    state: &DaemonState,
    workspace: &str,
    mode: &str,
) -> Result<serde_json::Value, String> {
    let runtime = state.runtime(workspace, mode).await?;
    let catalog = neurust::catalog::Catalog::fetch(neurust::catalog::DEFAULT_SOURCE)
        .await
        .map_err(|error| error.to_string())?;
    let providers = catalog.providers.len();
    let models = catalog.all_models().len();
    let generated = catalog.generated.clone();
    let catalog_bytes = serde_json::to_vec(&catalog).map_err(|error| error.to_string())?;
    const MAX_CATALOG_RPC_BYTES: usize = 2 * 1024 * 1024;
    if catalog_bytes.len() > MAX_CATALOG_RPC_BYTES {
        return Err(format!(
            "refreshed model catalog exceeds the {}-byte IPC limit",
            MAX_CATALOG_RPC_BYTES
        ));
    }
    let cache_dir = runtime.identity.paths().cache_dir.join("models");
    catalog.write_cache(&cache_dir).map_err(|error| error.to_string())?;
    Ok(serde_json::json!({
        "generated": generated,
        "providers": providers,
        "models": models,
        "catalog": catalog,
    }))
}

async fn workspace_local_models_in_daemon(
    state: &DaemonState,
    workspace: &str,
    mode: &str,
    provider: Option<&str>,
) -> Result<serde_json::Value, String> {
    let runtime = state.runtime(workspace, mode).await?;
    let config = runtime
        .config_walk
        .lock()
        .map_err(|_| "workspace config is unavailable".to_string())?
        .structured
        .clone();
    crate::local_models::discover(&config, provider).await
}

async fn workspace_provider_health_in_daemon(
    state: &DaemonState,
    workspace: &str,
    mode: &str,
) -> Result<serde_json::Value, String> {
    let runtime = state.runtime(workspace, mode).await?;
    let config = runtime
        .config_walk
        .lock()
        .map_err(|_| "workspace config is unavailable".to_string())?
        .structured
        .clone();
    Ok(crate::provider_health::report(&config).await)
}

async fn workspace_chatgpt_models_in_daemon(
    state: &DaemonState,
    workspace: &str,
    mode: &str,
) -> Result<serde_json::Value, String> {
    require_per_user_chatgpt_model_service(state.owner_uid)?;
    let runtime = state.runtime(workspace, mode).await?;
    let config_walk = runtime
        .config_walk
        .lock()
        .map_err(|_| "workspace config is unavailable".to_string())?
        .clone();
    if !config_walk.uses_chatgpt_plan_auth("openai") {
        return Err("ChatGPT Plan authentication is not enabled for this workspace".into());
    }
    let config_dir = runtime.identity.paths().config_dir.clone();
    let backend = crate::credential_store::backend(&config_dir)?;
    let models = crate::chatgpt_oauth::list_models(&config_dir, backend).await?;
    serde_json::to_value(models).map_err(|error| error.to_string())
}

fn require_per_user_chatgpt_model_service(owner_uid: Option<u32>) -> Result<(), String> {
    if owner_uid.is_some() {
        Err("ChatGPT Plan model discovery is unavailable in shared system-daemon mode".into())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod chatgpt_model_service_tests {
    use super::require_per_user_chatgpt_model_service;

    #[test]
    fn only_per_user_daemons_may_access_account_model_listing() {
        assert!(require_per_user_chatgpt_model_service(None).is_ok());
        assert!(
            require_per_user_chatgpt_model_service(Some(1000))
                .unwrap_err()
                .contains("shared system-daemon")
        );
    }
}

async fn workspace_mcp_reconnect_in_daemon(
    state: &DaemonState,
    workspace: &str,
    mode: &str,
    server: &str,
) -> Result<serde_json::Value, String> {
    state.runtime(workspace, mode).await?.reconnect_mcp_server(server).await
}

async fn workspace_mcp_permission_revoke_in_daemon(
    state: &DaemonState,
    workspace: &str,
    mode: &str,
    action: &str,
    resource: &str,
) -> Result<serde_json::Value, String> {
    if !is_exact_mcp_permission_action(action) {
        return Err("MCP grant revocation requires one exact MCP tool action".into());
    }
    if !is_exact_mcp_permission_resource(resource) {
        return Err("MCP grant revocation requires one exact, bounded resource".into());
    }
    let runtime = state.runtime(workspace, mode).await?;
    let revoked = runtime
        .permissions
        .revoke_saved_permission(action, resource)
        .map_err(|error| error.to_string())?;
    Ok(serde_json::json!({"revoked": revoked, "action": action, "resource": resource}))
}

async fn workspace_command_tool_permission_in_daemon(
    state: &DaemonState,
    workspace: &str,
    mode: &str,
    tool_name: &str,
    grant: bool,
) -> Result<serde_json::Value, String> {
    if !tool_name.starts_with("command_")
        || tool_name.len() > 128
        || !tool_name.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_' || byte == b'-'
        })
    {
        return Err("command-tool permissions require one exact registered tool name".into());
    }
    let runtime = state.runtime(workspace, mode).await?;
    let (action, resource) = runtime.command_tool_permission_target(tool_name)?;
    let changed = if grant {
        runtime
            .permissions
            .grant_saved_permission(&action, &resource)
            .map_err(|error| error.to_string())?
    } else {
        runtime
            .permissions
            .revoke_saved_permission(&action, &resource)
            .map_err(|error| error.to_string())?
    };
    Ok(serde_json::json!({
        "tool": tool_name,
        "action": action,
        "resource": resource,
        "grant": grant,
        "changed": changed,
    }))
}

fn is_exact_mcp_permission_action(action: &str) -> bool {
    action.starts_with("mcp__")
        && action.len() > "mcp__".len()
        && action.len() <= 512
        && !action.chars().any(|character| character.is_control() || matches!(character, '*' | '?'))
}

fn is_exact_mcp_permission_resource(resource: &str) -> bool {
    !resource.is_empty() && resource.len() <= 2048 && !resource.chars().any(char::is_control)
}

async fn workspace_mcp_status_in_daemon(
    state: &DaemonState,
    workspace: &str,
    mode: &str,
    session_id: Option<&str>,
) -> Result<serde_json::Value, String> {
    let runtime = state.runtime(workspace, mode).await?;
    let config = runtime
        .config_walk
        .lock()
        .map_err(|_| "workspace config is unavailable".to_string())?
        .structured
        .clone();
    let session = session_id
        .map(|id| {
            runtime
                .store
                .session(id)
                .map_err(|error| error.to_string())?
                .filter(|session| session.project_id == runtime.project)
                .ok_or_else(|| "MCP status session is not in this workspace".to_owned())
        })
        .transpose()?;
    let registry = runtime.mcp.lock().await.clone();
    let server_names = registry.server_names();
    let connected = server_names.iter().cloned().collect::<std::collections::HashSet<_>>();
    let failures = registry
        .failures()
        .iter()
        .map(|failure| (failure.server.clone(), failure.reason.clone()))
        .collect::<std::collections::HashMap<_, _>>();
    let configured_servers = configured_mcp_server_status(&config.mcp, &connected, &failures);
    let exposed_tool_names = registry.tools().iter().map(|tool| tool.name()).collect::<Vec<_>>();
    let server_tools = mcp_server_tool_status(&server_names, &exposed_tool_names);
    let server_egress = mcp_server_egress_status(&config.mcp);
    let saved_rules = runtime
        .store
        .saved_permissions(&runtime.project)
        .map_err(|error| error.to_string())?
        .into_iter()
        .map(|rule| (rule.action, rule.resource, "allow".to_owned(), "saved"))
        .collect::<Vec<_>>();
    let mut permission_rules = saved_rules;
    permission_rules.extend(config.permissions.rules().iter().map(|rule| {
        (
            rule.action.clone(),
            rule.resource.clone(),
            rule.effect.as_str().to_owned(),
            "active config",
        )
    }));
    if let Some(agent_id) = session
        .as_ref()
        .and_then(|session| session.agent_id.as_deref())
        .or(config.default_agent.as_deref())
        && let Some(agent) = config.agent.get(agent_id)
        && let Some(rules) = &agent.permissions
    {
        permission_rules.extend(rules.rules().iter().map(|rule| {
            (
                rule.action.clone(),
                rule.resource.clone(),
                rule.effect.as_str().to_owned(),
                "agent config",
            )
        }));
    }
    let tool_actions = registry
        .tools()
        .iter()
        .map(|tool| (tool.name(), tool.permission_action()))
        .collect::<Vec<_>>();
    let server_tool_policies =
        mcp_server_tool_policy_status(&server_names, &tool_actions, &permission_rules);
    #[cfg(target_os = "linux")]
    let resource_limits = server_names
        .iter()
        .filter_map(|name| {
            let config = config.mcp.get(name)?;
            config.command.as_ref()?;
            Some(serde_json::json!({
                "server": name,
                "memory_bytes": config
                    .memory_bytes
                    .unwrap_or(neurust::config::DEFAULT_MCP_MEMORY_BYTES),
                "process_count": config
                    .process_count
                    .unwrap_or(neurust::config::DEFAULT_MCP_PROCESS_COUNT),
            }))
        })
        .collect::<Vec<_>>();
    #[cfg(not(target_os = "linux"))]
    let resource_limits: Vec<serde_json::Value> = Vec::new();
    #[cfg(target_os = "linux")]
    let hardlink_status = crate::worker_sandbox::first_workspace_hardlink(&runtime.cwd);
    #[cfg(target_os = "linux")]
    let warnings = config
        .mcp
        .iter()
        .filter(|(_, server)| server.is_enabled() && server.allow_hardlink_writes)
        .filter_map(|(name, _)| {
            match &hardlink_status {
                Ok(Some(path)) => Some(serde_json::json!({
                    "server": name,
                    "reason": format!(
                        "writes can follow workspace hard links and may change data outside this workspace ({})",
                        path.display()
                    ),
                })),
                Ok(None) => None,
                Err(error) => Some(serde_json::json!({
                    "server": name,
                    "reason": format!("workspace hard-link status could not be verified: {error}"),
                })),
            }
        })
        .collect::<Vec<_>>();
    #[cfg(not(target_os = "linux"))]
    let warnings: Vec<serde_json::Value> = Vec::new();
    Ok(serde_json::json!({
        "servers": server_names,
        "configured_servers": configured_servers,
        "server_tools": server_tools,
        "server_egress": server_egress,
        "server_tool_policies": server_tool_policies,
        "permission_mode": session.as_ref().map(|session| session.permission_mode.as_str()),
        "resource_limits": resource_limits,
        "failures": registry.failures().iter().map(|failure| {
            serde_json::json!({ "server": failure.server, "reason": failure.reason })
        }).collect::<Vec<_>>(),
        "warnings": warnings,
        "tool_count": registry.tools().len(),
    }))
}

async fn workspace_lsp_status_in_daemon(
    state: &DaemonState,
    workspace: &str,
    mode: &str,
    session_id: Option<&str>,
) -> Result<serde_json::Value, String> {
    let runtime = state.runtime(workspace, mode).await?;
    Ok(serde_json::json!({"servers": runtime.lsp_health(session_id).await}))
}

async fn workspace_prompt_layers_in_daemon(
    state: &DaemonState,
    workspace: &str,
    mode: &str,
) -> Result<serde_json::Value, String> {
    let runtime = state.runtime(workspace, mode).await?;
    let config = runtime
        .config_walk
        .lock()
        .map_err(|_| "workspace config is unavailable".to_string())?
        .clone();
    let effective = crate::prompt_layers::from_config(&config.structured)?;
    Ok(crate::prompt_layers::layered_view(&config, &effective))
}

fn mcp_server_tool_status(server_names: &[String], tool_names: &[&str]) -> Vec<serde_json::Value> {
    server_names
        .iter()
        .map(|server| {
            let prefix = format!("mcp__{server}__");
            let mut tools = tool_names
                .iter()
                .filter_map(|name| name.strip_prefix(&prefix))
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .collect::<Vec<_>>();
            tools.sort();
            serde_json::json!({ "server": server, "tools": tools })
        })
        .collect()
}

fn mcp_server_tool_policy_status(
    server_names: &[String],
    tools: &[(&str, &str)],
    rules: &[(String, String, String, &'static str)],
) -> Vec<serde_json::Value> {
    server_names
        .iter()
        .map(|server| {
            let prefix = format!("mcp__{server}__");
            let mut tools = tools
                .iter()
                .filter_map(|(name, action)| {
                    let short_name = name.strip_prefix(&prefix)?;
                    if short_name.is_empty() {
                        return None;
                    }
                    let mut matching = rules
                        .iter()
                        .filter(|(pattern, _, _, _)| neurust::util::wildcard_match(action, pattern))
                        .map(|(_, resource, effect, source)| {
                            serde_json::json!({
                                "resource": resource,
                                "effect": effect,
                                "source": source,
                            })
                        })
                        .collect::<Vec<_>>();
                    let total = matching.len();
                    matching.truncate(16);
                    Some(serde_json::json!({
                        "name": short_name,
                        "action": action,
                        "default": "ask",
                        "rules": matching,
                        "omitted_rules": total.saturating_sub(16),
                    }))
                })
                .collect::<Vec<_>>();
            tools.sort_by(|left, right| left["name"].as_str().cmp(&right["name"].as_str()));
            let total = tools.len();
            tools.truncate(12);
            serde_json::json!({
                "server": server,
                "tools": tools,
                "omitted_tools": total.saturating_sub(12),
            })
        })
        .collect()
}

fn mcp_server_egress_status(
    config: &std::collections::HashMap<String, neurust::config::McpServerConfig>,
) -> Vec<serde_json::Value> {
    let mut servers = config.keys().collect::<Vec<_>>();
    servers.sort();
    servers
        .into_iter()
        .map(|server| {
            let mut tools = config[server].tool_egress.iter().collect::<Vec<_>>();
            tools.sort_by(|left, right| left.0.cmp(right.0));
            serde_json::json!({
                "server": server,
                "tools": tools.into_iter().map(|(tool, destinations)| serde_json::json!({
                    "name": tool,
                    "destinations": destinations,
                })).collect::<Vec<_>>(),
            })
        })
        .collect()
}

fn configured_mcp_server_status(
    config: &std::collections::HashMap<String, neurust::config::McpServerConfig>,
    connected: &std::collections::HashSet<String>,
    failures: &std::collections::HashMap<String, String>,
) -> Vec<serde_json::Value> {
    let mut names = config.keys().collect::<Vec<_>>();
    names.sort();
    names
        .into_iter()
        .map(|name| {
            let enabled = config[name].is_enabled();
            let status = if !enabled {
                "disabled"
            } else if connected.contains(name) {
                "connected"
            } else if failures.contains_key(name) {
                "failed"
            } else {
                "unavailable"
            };
            serde_json::json!({
                "name": name,
                "enabled": enabled,
                "status": status,
                "failure": failures.get(name),
            })
        })
        .collect()
}

async fn workspace_agents_in_daemon(
    state: &DaemonState,
    workspace: &str,
    mode: &str,
) -> Result<Vec<AgentSummary>, String> {
    let runtime = state.runtime(workspace, mode).await?;
    Ok(runtime
        .manager
        .agents()
        .into_iter()
        .map(|agent| {
            let selectable = agent.is_selectable();
            AgentSummary { id: agent.id, name: agent.name, selectable, tools: agent.tools }
        })
        .collect())
}

async fn usage_report_in_daemon(
    state: &DaemonState,
    workspace: Option<&str>,
    mode: &str,
    days: u32,
    all: bool,
) -> Result<serde_json::Value, String> {
    let report = if all {
        state.store.usage_report(None, days).map_err(|err| err.to_string())?
    } else {
        let workspace = workspace.ok_or_else(|| "usage.report requires workspace".to_string())?;
        let runtime = state.runtime(workspace, mode).await?;
        runtime.store.usage_report(Some(&runtime.project), days).map_err(|err| err.to_string())?
    };
    serde_json::to_value(report).map_err(|err| err.to_string())
}

async fn children_in_daemon(
    state: &DaemonState,
    workspace: &str,
    mode: &str,
    session_id: &str,
) -> Result<serde_json::Value, String> {
    let runtime = state.runtime(workspace, mode).await?;
    let session = session_in_workspace(&runtime, session_id)?;
    let children = runtime.store.children_of(&session.id).map_err(|error| error.to_string())?;
    let children = children.into_iter().filter(|child| child.project_id == runtime.project);
    serde_json::to_value(children.collect::<Vec<_>>()).map_err(|error| error.to_string())
}

async fn delegations_in_daemon(
    state: &DaemonState,
    workspace: &str,
    mode: &str,
    session_id: &str,
) -> Result<serde_json::Value, String> {
    let runtime = state.runtime(workspace, mode).await?;
    let session = session_in_workspace(&runtime, session_id)?;
    let children = runtime.store.children_of(&session.id).map_err(|error| error.to_string())?;
    let children =
        children.into_iter().filter(|child| child.project_id == runtime.project).map(|session| {
            let status = delegation_status(&runtime, &session.id);
            DelegationSummary { session, status }
        });
    serde_json::to_value(children.collect::<Vec<_>>()).map_err(|error| error.to_string())
}

fn delegation_status(runtime: &crate::runtime::Runtime, session_id: &str) -> DelegationStatus {
    if runtime.manager.is_running(session_id) {
        return DelegationStatus::Running;
    }
    let Ok(cursor) = runtime.manager.replay_cursor(session_id) else {
        return DelegationStatus::Unknown;
    };
    let after = cursor.saturating_sub(1000);
    let Ok(page) = runtime.manager.replay(session_id, after) else {
        return DelegationStatus::Unknown;
    };
    let kinds = page.events.into_iter().map(|event| event.kind).collect::<Vec<_>>();
    if runtime.manager.is_running(session_id) {
        DelegationStatus::Running
    } else {
        delegation_status_from_event_kinds(false, &kinds)
    }
}

fn delegation_status_from_event_kinds(running: bool, kinds: &[String]) -> DelegationStatus {
    if running {
        return DelegationStatus::Running;
    }
    kinds
        .iter()
        .rev()
        .find_map(|kind| match kind.as_str() {
            neurust::bus::kind::SESSION_EXECUTION_SUCCEEDED => Some(DelegationStatus::Succeeded),
            neurust::bus::kind::SESSION_EXECUTION_FAILED => Some(DelegationStatus::Failed),
            neurust::bus::kind::SESSION_EXECUTION_INTERRUPTED => {
                Some(DelegationStatus::Interrupted)
            }
            neurust::bus::kind::SESSION_EXECUTION_STARTED
            | neurust::bus::kind::SESSION_EXECUTION_RECOVERED => Some(DelegationStatus::Unknown),
            _ => None,
        })
        .unwrap_or(DelegationStatus::Idle)
}

async fn prompt_session_in_daemon(
    state: &DaemonState,
    workspace: &str,
    mode: &str,
    session_id: &str,
    data: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let request: SessionPromptRequest = serde_json::from_value(data)
        .map_err(|err| format!("invalid session.prompt data: {err}"))?;
    let selected_mode = permission_mode(mode)?;
    let runtime = state.runtime(workspace, mode).await?;
    let session = session_in_workspace(&runtime, session_id)?;
    let shell_egress =
        runtime.store.session_egress_allowlist(session_id).map_err(|error| error.to_string())?;
    runtime
        .manager
        .set_session_egress_allowlist(session_id, shell_egress)
        .await
        .map_err(|error| error.to_string())?;
    if request.queue {
        runtime.manager.queue_with_mode(&session.id, request.input, selected_mode).await
    } else {
        runtime.manager.prompt_with_mode(&session.id, request.input, selected_mode).await
    }
    .map_err(|err| err.to_string())?;
    Ok(serde_json::json!({"accepted": true}))
}

async fn session_permission_mode_set_in_daemon(
    state: &DaemonState,
    workspace: &str,
    current_mode: &str,
    session_id: &str,
    data: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let requested = data
        .get("permission_mode")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "session.permission_mode.set requires permission_mode".to_owned())?;
    let mode = permission_mode(requested)?;
    let runtime = state.runtime(workspace, current_mode).await?;
    let session = session_in_workspace(&runtime, session_id)?;
    runtime.manager.set_mode(&session.id, mode).await.map_err(|error| error.to_string())?;
    Ok(serde_json::json!({"permission_mode": mode.as_str()}))
}

async fn expand_command_in_daemon(
    state: &DaemonState,
    workspace: &str,
    mode: &str,
    session_id: &str,
    data: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let text = data
        .get("text")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "command.expand requires text".to_string())?;
    let runtime = state.runtime(workspace, mode).await?;
    let session = session_in_workspace(&runtime, session_id)?;
    let shell_egress =
        runtime.store.session_egress_allowlist(session_id).map_err(|error| error.to_string())?;
    runtime
        .manager
        .set_session_egress_allowlist(session_id, shell_egress)
        .await
        .map_err(|error| error.to_string())?;
    let commands = runtime.commands.lock().unwrap_or_else(|error| error.into_inner()).clone();
    let Some(plan) = neurust::command::plan(text, &commands) else {
        return Ok(serde_json::Value::Null);
    };
    let shell_steps = plan
        .segments
        .iter()
        .filter_map(|segment| match segment {
            neurust::command::CommandSegment::Shell(command) => Some(command.clone()),
            neurust::command::CommandSegment::Text(_) => None,
        })
        .collect::<Vec<_>>();
    if !shell_steps.is_empty() {
        runtime
            .manager
            .set_mode(&session.id, permission_mode(mode)?)
            .await
            .map_err(|error| error.to_string())?;
    }
    let mut outputs = Vec::with_capacity(shell_steps.len());
    for command in shell_steps {
        outputs.push(
            runtime
                .manager
                .preflight_shell(&session.id, &command)
                .await
                .map_err(|error| error.to_string())?,
        );
    }
    let expansion = plan
        .finish(&outputs)
        .ok_or_else(|| "command expansion did not receive every shell result".to_string())?;
    serde_json::to_value(expansion).map_err(|error| error.to_string())
}

async fn session_check_in_daemon(
    state: &DaemonState,
    workspace: &str,
    mode: &str,
    session_id: &str,
    data: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let command = data
        .get("command")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "session.check requires a command".to_owned())?;
    let command = command.trim();
    if command.is_empty() || command.chars().count() > 8_192 {
        return Err("check command must be between 1 and 8192 characters".to_owned());
    }
    let runtime = state.runtime(workspace, mode).await?;
    let session = session_in_workspace(&runtime, session_id)?;
    let shell_egress =
        runtime.store.session_egress_allowlist(session_id).map_err(|error| error.to_string())?;
    runtime
        .manager
        .set_session_egress_allowlist(session_id, shell_egress)
        .await
        .map_err(|error| error.to_string())?;
    let part = runtime
        .manager
        .preflight_tool(&session.id, "shell", serde_json::json!({"command": command}))
        .await
        .map_err(|error| error.to_string())?;
    let metadata = part
        .tool_metadata
        .ok_or_else(|| "shell check returned no execution metadata".to_owned())?;
    serde_json::to_value(check_output_from_metadata(&metadata)).map_err(|error| error.to_string())
}

fn check_output_from_metadata(metadata: &serde_json::Value) -> CheckOutput {
    CheckOutput {
        exit_code: metadata
            .get("exitCode")
            .and_then(serde_json::Value::as_i64)
            .and_then(|code| i32::try_from(code).ok()),
        timed_out: metadata.get("timedOut").and_then(serde_json::Value::as_bool).unwrap_or(false),
        truncated: metadata.get("truncated").and_then(serde_json::Value::as_bool).unwrap_or(false),
        stdout: metadata
            .get("stdout")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        stderr: metadata
            .get("stderr")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned(),
    }
}

async fn session_tool_preflight_in_daemon(
    state: &DaemonState,
    workspace: &str,
    mode: &str,
    session_id: &str,
    data: serde_json::Value,
) -> Result<(), String> {
    const MAX_INPUT_BYTES: usize = 1024 * 1024;
    let name = data
        .get("name")
        .and_then(serde_json::Value::as_str)
        .filter(|name| !name.trim().is_empty() && name.len() <= 128)
        .ok_or_else(|| "tool preflight requires a valid tool name".to_owned())?;
    let input = data
        .get("input")
        .cloned()
        .ok_or_else(|| "tool preflight requires tool input".to_owned())?;
    if serde_json::to_vec(&input).map_err(|error| error.to_string())?.len() > MAX_INPUT_BYTES {
        return Err("tool preflight input exceeds the 1 MiB limit".to_owned());
    }
    let runtime = state.runtime(workspace, mode).await?;
    let session = session_in_workspace(&runtime, session_id)?;
    let shell_egress =
        runtime.store.session_egress_allowlist(session_id).map_err(|error| error.to_string())?;
    runtime
        .manager
        .set_session_egress_allowlist(session_id, shell_egress)
        .await
        .map_err(|error| error.to_string())?;
    runtime
        .manager
        .preflight_tool(&session.id, name, input)
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

async fn interrupt_session_in_daemon(
    state: &DaemonState,
    workspace: &str,
    mode: &str,
    session_id: &str,
) -> Result<serde_json::Value, String> {
    let runtime = state.runtime(workspace, mode).await?;
    let session = session_in_workspace(&runtime, session_id)?;
    runtime.manager.interrupt(&session.id).await.map_err(|err| err.to_string())?;
    Ok(serde_json::json!({"accepted": true}))
}

async fn close_session_in_daemon(
    state: &DaemonState,
    workspace: &str,
    mode: &str,
    session_id: &str,
) -> Result<serde_json::Value, String> {
    let runtime = state.runtime(workspace, mode).await?;
    let session = session_in_workspace(&runtime, session_id)?;
    if runtime.manager.is_running(&session.id) {
        runtime.manager.interrupt(&session.id).await.map_err(|error| error.to_string())?;
        runtime.manager.await_idle(&session.id).await.map_err(|error| error.to_string())?;
    }
    runtime
        .manager
        .close_session_resources(&session.id)
        .await
        .map_err(|error| error.to_string())?;
    Ok(serde_json::json!({"closed": true}))
}

async fn mutate_session_in_daemon(
    state: &DaemonState,
    workspace: &str,
    mode: &str,
    session_id: &str,
    data: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let action = data
        .get("action")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "session.mutate requires an action".to_string())?;
    let runtime = state.runtime(workspace, mode).await?;
    let _session = session_in_workspace(&runtime, session_id)?;
    let input = data.get("value").cloned().unwrap_or(serde_json::Value::Null);
    let requires_idle = matches!(action, "fork" | "revert" | "undo_revert" | "delete" | "compact");
    if requires_idle && runtime.manager.is_running(session_id) {
        return Err(format!("cannot {action} while session `{session_id}` is running"));
    }
    match action {
        "fork" => {
            let at = input.get("at").and_then(serde_json::Value::as_str);
            let fork = runtime.manager.fork(session_id, at).await.map_err(|err| err.to_string())?;
            serde_json::to_value(fork).map_err(|err| err.to_string())
        }
        "revert" => {
            let from = input.get("from").and_then(serde_json::Value::as_str);
            let report =
                runtime.manager.revert(session_id, from).await.map_err(|err| err.to_string())?;
            serde_json::to_value(report).map_err(|err| err.to_string())
        }
        "undo_revert" => {
            let report =
                runtime.manager.undo_revert(session_id).await.map_err(|err| err.to_string())?;
            serde_json::to_value(report).map_err(|err| err.to_string())
        }
        "rename" => {
            let title = input
                .get("title")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| "session.mutate rename requires a title".to_string())?;
            let renamed =
                runtime.manager.rename(session_id, title).await.map_err(|err| err.to_string())?;
            serde_json::to_value(renamed).map_err(|err| err.to_string())
        }
        "switch_agent" => {
            let agent = input
                .get("agent")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| "session.mutate switch_agent requires an agent".to_string())?;
            runtime.manager.switch_agent(session_id, agent).await.map_err(|err| err.to_string())?;
            Ok(serde_json::json!({"changed": true}))
        }
        "switch_model" => {
            let model = input
                .get("model")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| "session.mutate switch_model requires a model".to_string())?;
            runtime.manager.switch_model(session_id, model).await.map_err(|err| err.to_string())?;
            Ok(serde_json::json!({"changed": true}))
        }
        "set_pinned" => {
            let pinned = input
                .as_bool()
                .ok_or_else(|| "session.mutate set_pinned requires a boolean".to_string())?;
            runtime.store.set_session_pinned(session_id, pinned).map_err(|err| err.to_string())?;
            Ok(serde_json::json!({"pinned": pinned}))
        }
        "compact" => {
            runtime.manager.compact(session_id).await.map_err(|err| err.to_string())?;
            Ok(serde_json::json!({"compacted": true}))
        }
        "delete" => {
            runtime
                .manager
                .close_session_resources(session_id)
                .await
                .map_err(|err| err.to_string())?;
            runtime.store.delete_session(session_id).map_err(|err| err.to_string())?;
            Ok(serde_json::json!({"deleted": true}))
        }
        _ => Err(format!("unknown session mutation `{action}`")),
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InteractionAnswer {
    Answered { answers: Vec<String> },
    Cancelled,
}

async fn interaction_answer(
    state: &DaemonState,
    workspace: &str,
    data: serde_json::Value,
) -> Result<bool, String> {
    let id = data
        .get("id")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "interaction.answer requires an id".to_string())?;
    let answer: InteractionAnswer = serde_json::from_value(
        data.get("outcome")
            .cloned()
            .ok_or_else(|| "interaction.answer requires an outcome".to_string())?,
    )
    .map_err(|err| format!("invalid question outcome: {err}"))?;
    let outcome = match answer {
        InteractionAnswer::Answered { answers } => neurust::interaction::Outcome::Answered(answers),
        InteractionAnswer::Cancelled => neurust::interaction::Outcome::Cancelled,
    };
    let runtime = state.runtime(workspace, "terminal").await?;
    Ok(runtime.manager.interaction.answer(id, outcome).await)
}

#[derive(Clone, Serialize, Deserialize)]
pub struct RunRequest {
    pub text: String,
    #[serde(default)]
    pub session: Option<String>,
    #[serde(default)]
    pub continue_last: bool,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub new_session_id: Option<String>,
    #[serde(default)]
    pub submission_id: Option<String>,
}

async fn handle_run_connection<S>(
    mut stream: S,
    request: Request,
    state: Arc<DaemonState>,
) -> Result<(), String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let result = async {
        let workspace = request.workspace.as_deref().ok_or("session.run requires workspace")?;
        let mode = request.mode.as_deref().ok_or("session.run requires mode")?;
        let input: RunRequest =
            serde_json::from_value(request.data).map_err(|err| err.to_string())?;
        let runtime = state.runtime(workspace, mode).await?;
        let started = crate::commands::run::start(
            &runtime,
            crate::commands::run::RunOptions {
                text: input.text,
                session: input.session,
                continue_last: input.continue_last,
                model: input.model,
                agent: input.agent,
                session_id: input.new_session_id,
                submission_id: input.submission_id,
                format: crate::cli::Format::Silent,
                permission_mode: permission_mode(mode)?,
            },
        )
        .await?;
        Ok::<_, String>((runtime, started))
    }
    .await;

    let (_runtime, mut started) = match result {
        Ok(started) => started,
        Err(error) => {
            let response = Response {
                protocol: PROTOCOL_VERSION,
                status: "error".to_string(),
                version: env!("CARGO_PKG_VERSION").to_string(),
                pid: std::process::id(),
                data: serde_json::json!({"error": error}),
            };
            return write_frame(&mut stream, &response).await;
        }
    };

    let session_id = started.session.id.clone();
    let metadata = serde_json::json!({
        "session_id": session_id,
        "model": started.model,
        "agent": started.agent,
        "has_turn": started.has_turn,
        "deny_note": started.deny_note,
    });
    let mut client_connected = write_frame(
        &mut stream,
        &Response {
            protocol: PROTOCOL_VERSION,
            status: if started.has_turn { "started" } else { "finished" }.to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            pid: std::process::id(),
            data: metadata,
        },
    )
    .await
    .is_ok();
    if !started.has_turn {
        return Ok(());
    }

    loop {
        match started.events.recv().await {
            Ok(event) if event.session_id.as_deref() == Some(&session_id) => {
                let terminal = matches!(
                    event.kind.as_str(),
                    neurust::bus::kind::SESSION_EXECUTION_SUCCEEDED
                        | neurust::bus::kind::SESSION_EXECUTION_FAILED
                        | neurust::bus::kind::SESSION_EXECUTION_INTERRUPTED
                );
                let failed = event.kind == neurust::bus::kind::SESSION_EXECUTION_FAILED;
                let reason = event.data.get("error").cloned().unwrap_or(serde_json::Value::Null);
                let data = serde_json::to_value(event).map_err(|err| err.to_string())?;
                if client_connected
                    && write_frame(
                        &mut stream,
                        &Response {
                            protocol: PROTOCOL_VERSION,
                            status: "event".to_string(),
                            version: env!("CARGO_PKG_VERSION").to_string(),
                            pid: std::process::id(),
                            data,
                        },
                    )
                    .await
                    .is_err()
                {
                    client_connected = false;
                }
                if terminal {
                    if client_connected {
                        let _ = write_frame(
                            &mut stream,
                            &Response {
                                protocol: PROTOCOL_VERSION,
                                status: if failed { "error" } else { "finished" }.to_string(),
                                version: env!("CARGO_PKG_VERSION").to_string(),
                                pid: std::process::id(),
                                data: serde_json::json!({"session_id": session_id, "error": reason}),
                            },
                        )
                        .await;
                    }
                    return Ok(());
                }
            }
            Ok(_) => {}
            Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                if client_connected
                    && write_frame(
                        &mut stream,
                        &Response {
                            protocol: PROTOCOL_VERSION,
                            status: "event".to_string(),
                            version: env!("CARGO_PKG_VERSION").to_string(),
                            pid: std::process::id(),
                            data: serde_json::json!({"kind": "stream_gap", "skipped": skipped}),
                        },
                    )
                    .await
                    .is_err()
                {
                    client_connected = false;
                }
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                return Err("event stream closed before the turn finished".to_string());
            }
        }
    }
}

async fn write_frame<S>(stream: &mut S, response: &Response) -> Result<(), String>
where
    S: tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::AsyncWriteExt;

    let bytes = serde_json::to_vec(response).map_err(|err| err.to_string())?;
    if bytes.len() > MAX_RESPONSE_BYTES {
        return Err("daemon stream frame exceeds maximum response size".to_string());
    }
    stream.write_all(&(bytes.len() as u32).to_be_bytes()).await.map_err(|err| err.to_string())?;
    stream.write_all(&bytes).await.map_err(|err| err.to_string())?;
    Ok(())
}

async fn handle_follow_connection<S>(
    mut stream: S,
    request: Request,
    state: Arc<DaemonState>,
) -> Result<(), String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let result = async {
        let workspace = request.workspace.as_deref().ok_or("session.follow requires workspace")?;
        let mode = request.mode.as_deref().ok_or("session.follow requires mode")?;
        let session_id = request.session.as_deref().ok_or("session.follow requires session")?;
        let runtime = state.runtime(workspace, mode).await?;
        let session = runtime
            .store
            .session(session_id)
            .map_err(|err| err.to_string())?
            .filter(|session| session.project_id == runtime.project)
            .ok_or_else(|| format!("session `{session_id}` not found"))?;
        let events = runtime.bus.subscribe();
        let cursor = runtime.manager.replay_cursor(session_id).map_err(|err| err.to_string())?;
        let after = request.after.unwrap_or_default();
        if after < 0 || after > cursor {
            return Err(format!("session replay cursor {after} is outside 0..={cursor}"));
        }
        let permissions = runtime.permissions.requests(session_id).await;
        let mut questions = runtime.manager.interaction.list().await;
        questions.retain(|question| question.session_id == session_id);
        Ok::<_, String>((runtime, session, events, cursor, after, permissions, questions))
    }
    .await;

    let (_runtime, session, mut events, cursor, after, permissions, questions) = match result {
        Ok(attached) => attached,
        Err(error) => {
            return write_frame(
                &mut stream,
                &Response {
                    protocol: PROTOCOL_VERSION,
                    status: "error".to_string(),
                    version: env!("CARGO_PKG_VERSION").to_string(),
                    pid: std::process::id(),
                    data: serde_json::json!({"error": error}),
                },
            )
            .await;
        }
    };
    let session_id = session.id.clone();
    write_frame(
        &mut stream,
        &Response {
            protocol: PROTOCOL_VERSION,
            status: "attached".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            pid: std::process::id(),
            data: serde_json::json!({
                "session": crate::commands::session_json(&session),
                "cursor": after,
                "latest_cursor": cursor,
                "running": _runtime.manager.is_running(&session_id),
                "permissions": permissions,
                "questions": questions,
            }),
        },
    )
    .await?;

    let mut replay_cursor = after;
    loop {
        let page = match _runtime.manager.replay(&session_id, replay_cursor) {
            Ok(page) => page,
            Err(error) => {
                let _ = write_frame(
                    &mut stream,
                    &Response {
                        protocol: PROTOCOL_VERSION,
                        status: "error".to_string(),
                        version: env!("CARGO_PKG_VERSION").to_string(),
                        pid: std::process::id(),
                        data: serde_json::json!({"error": error.to_string()}),
                    },
                )
                .await;
                return Ok(());
            }
        };
        let exhausted_page = page.events.len() < 1000;
        for event in page.events {
            replay_cursor = replay_cursor.max(event.seq);
            write_frame(
                &mut stream,
                &Response {
                    protocol: PROTOCOL_VERSION,
                    status: "replay_event".to_string(),
                    version: env!("CARGO_PKG_VERSION").to_string(),
                    pid: std::process::id(),
                    data: serde_json::to_value(event).map_err(|err| err.to_string())?,
                },
            )
            .await?;
        }
        if exhausted_page {
            break;
        }
    }

    loop {
        match events.recv().await {
            Ok(event) if event.session_id.as_deref() == Some(&session_id) => {
                if let Some(seq) = event.seq {
                    if seq <= replay_cursor {
                        continue;
                    }
                    replay_cursor = seq;
                }
                write_frame(
                    &mut stream,
                    &Response {
                        protocol: PROTOCOL_VERSION,
                        status: "live_event".to_string(),
                        version: env!("CARGO_PKG_VERSION").to_string(),
                        pid: std::process::id(),
                        data: serde_json::to_value(event).map_err(|err| err.to_string())?,
                    },
                )
                .await?;
            }
            Ok(_) => {}
            Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                let _ = write_frame(
                    &mut stream,
                    &Response {
                        protocol: PROTOCOL_VERSION,
                        status: "gap".to_string(),
                        version: env!("CARGO_PKG_VERSION").to_string(),
                        pid: std::process::id(),
                        data: serde_json::json!({"cursor": replay_cursor, "skipped": skipped}),
                    },
                )
                .await;
                return Ok(());
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => return Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incompatible_protocol_response_advertises_supported_versions() {
        let data = incompatible_protocol_data(2);
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../protocol/daemon/fixtures/v1/incompatible-response.json"
        ))
        .expect("versioned incompatibility fixture");

        assert_eq!(data["requested_protocol"], 2);
        assert_eq!(data["supported_protocols"], serde_json::json!([PROTOCOL_VERSION]));
        assert_eq!(fixture["protocol"], PROTOCOL_VERSION);
        assert_eq!(fixture["status"], "incompatible");
        assert_eq!(fixture["data"], data);
        assert_eq!(
            data["error"],
            format!(
                "daemon protocol 2 is unsupported; this daemon supports protocol {PROTOCOL_VERSION}"
            )
        );
    }

    #[test]
    fn delegation_status_uses_live_state_and_latest_execution_event() {
        let succeeded = neurust::bus::kind::SESSION_EXECUTION_SUCCEEDED.to_owned();
        let failed = neurust::bus::kind::SESSION_EXECUTION_FAILED.to_owned();
        let interrupted = neurust::bus::kind::SESSION_EXECUTION_INTERRUPTED.to_owned();
        let started = neurust::bus::kind::SESSION_EXECUTION_STARTED.to_owned();

        assert_eq!(
            delegation_status_from_event_kinds(true, &[succeeded.clone()]),
            DelegationStatus::Running
        );
        assert_eq!(
            delegation_status_from_event_kinds(false, &[succeeded.clone(), failed.clone()]),
            DelegationStatus::Failed
        );
        assert_eq!(
            delegation_status_from_event_kinds(false, &[interrupted]),
            DelegationStatus::Interrupted
        );
        assert_eq!(
            delegation_status_from_event_kinds(false, &[succeeded, started]),
            DelegationStatus::Unknown,
            "a stale success must not hide a later execution with no recorded outcome"
        );
        assert_eq!(delegation_status_from_event_kinds(false, &[]), DelegationStatus::Idle);
    }

    #[test]
    fn delegation_summary_flattens_session_fields_and_serializes_status_tags() {
        let summary = DelegationSummary {
            session: neurust_store::Session {
                id: "ses_child".into(),
                parent_id: Some("ses_parent".into()),
                forked_from: None,
                project_id: "prj_test".into(),
                title: Some("inspect".into()),
                agent_id: Some("general".into()),
                model_ref: None,
                permission_mode: neurust::permission::Mode::DenyAll,
                policy_generation: 0,
                pinned: false,
                created_at: 1,
                updated_at: 2,
                archived_at: None,
                tokens: Default::default(),
                cost: 0.0,
            },
            status: DelegationStatus::Succeeded,
        };
        let encoded = serde_json::to_value(summary).expect("delegation JSON");
        assert_eq!(encoded["status"], "succeeded");
        assert_eq!(encoded["id"], "ses_child");
        let decoded: DelegationSummary =
            serde_json::from_value(encoded).expect("delegation JSON round trip");
        assert_eq!(decoded.session.id, "ses_child");
        assert_eq!(decoded.status, DelegationStatus::Succeeded);
    }

    #[test]
    fn mcp_status_distinguishes_disabled_connected_failed_and_unavailable_servers() {
        let config = toml::from_str::<neurust::config::Config>(
            "[mcp.disabled]\nenabled = false\n\n[mcp.connected]\nenabled = true\n\n[mcp.failed]\nenabled = true\n\n[mcp.unavailable]\nenabled = true\n",
        )
        .expect("MCP fixture config")
        .mcp;
        let status = configured_mcp_server_status(
            &config,
            &std::collections::HashSet::from(["connected".to_owned()]),
            &std::collections::HashMap::from([("failed".to_owned(), "refused".to_owned())]),
        );
        let by_name = status
            .iter()
            .map(|entry| (entry["name"].as_str().unwrap(), entry))
            .collect::<std::collections::HashMap<_, _>>();
        assert_eq!(by_name["disabled"]["status"], "disabled");
        assert_eq!(by_name["connected"]["status"], "connected");
        assert_eq!(by_name["failed"]["status"], "failed");
        assert_eq!(by_name["failed"]["failure"], "refused");
        assert_eq!(by_name["unavailable"]["status"], "unavailable");
    }

    #[test]
    fn mcp_tool_status_groups_namespaced_tools_by_server() {
        let status = mcp_server_tool_status(
            &["docs".to_owned(), "db".to_owned()],
            &["mcp__docs__search", "mcp__docs__resources_list", "mcp__db__lookup"],
        );

        assert_eq!(status[0]["server"], "docs");
        assert_eq!(status[0]["tools"], serde_json::json!(["resources_list", "search"]));
        assert_eq!(status[1]["server"], "db");
        assert_eq!(status[1]["tools"], serde_json::json!(["lookup"]));
    }

    #[test]
    fn mcp_policy_status_keeps_action_matched_rules_and_sources_in_order() {
        let status = mcp_server_tool_policy_status(
            &["docs".to_owned(), "db".to_owned()],
            &[
                ("mcp__docs__search", "mcp__docs__search"),
                ("mcp__docs__resources_list", "mcp__docs__resources_list"),
                ("mcp__db__lookup", "mcp__db__lookup"),
            ],
            &[
                ("*".to_owned(), "*".to_owned(), "ask".to_owned(), "active config"),
                (
                    "mcp__docs__search".to_owned(),
                    "network:docs.example:443".to_owned(),
                    "allow".to_owned(),
                    "saved",
                ),
            ],
        );

        let search = &status[0]["tools"][1];
        assert_eq!(search["name"], "search");
        assert_eq!(search["rules"][0]["effect"], "ask");
        assert_eq!(search["rules"][1]["source"], "saved");
        let lookup = &status[1]["tools"][0];
        assert_eq!(lookup["name"], "lookup");
        assert_eq!(lookup["rules"].as_array().map(Vec::len), Some(1));
    }

    #[test]
    fn mcp_grant_revoke_accepts_only_exact_bounded_targets() {
        assert!(is_exact_mcp_permission_action("mcp__docs__search"));
        assert!(!is_exact_mcp_permission_action("shell"));
        assert!(!is_exact_mcp_permission_action("mcp__docs__*"));
        assert!(is_exact_mcp_permission_resource("network:docs.example:443"));
        assert!(is_exact_mcp_permission_resource("*"));
        assert!(!is_exact_mcp_permission_resource(""));
        assert!(!is_exact_mcp_permission_resource("bad\nresource"));
    }

    #[test]
    fn check_output_preserves_exit_status_streams_and_limits() {
        let output = check_output_from_metadata(&serde_json::json!({
            "exitCode": 2,
            "timedOut": false,
            "truncated": true,
            "stdout": "build output",
            "stderr": "src/main.rs:4: error: broken",
        }));
        assert_eq!(output.exit_code, Some(2));
        assert!(!output.timed_out);
        assert!(output.truncated);
        assert_eq!(output.stdout, "build output");
        assert_eq!(output.stderr, "src/main.rs:4: error: broken");
    }

    #[test]
    fn session_search_rejects_empty_oversized_queries_and_zero_limits() {
        assert!(validate_session_search("  ", 10).is_err());
        assert!(validate_session_search(&"x".repeat(257), 10).is_err());
        assert!(validate_session_search("needle", 0).is_err());
        assert_eq!(validate_session_search(" needle ", 10).unwrap(), "needle");
    }

    #[tokio::test]
    async fn session_check_rejects_empty_and_oversized_commands_before_runtime_lookup() {
        let home = tempfile::tempdir().expect("user home");
        let data = tempfile::tempdir().expect("daemon state");
        let identity = Arc::new(crate::identity::system_user_identity_at(
            home.path().to_path_buf(),
            data.path().to_path_buf(),
        ));
        let state = DaemonState::new_with_identity(identity).expect("daemon state");
        let workspace = "unused workspace";
        assert!(
            session_check_in_daemon(
                &state,
                workspace,
                "terminal",
                "unused-session",
                serde_json::json!({"command": "  "}),
            )
            .await
            .is_err()
        );
        assert!(
            session_check_in_daemon(
                &state,
                workspace,
                "terminal",
                "unused-session",
                serde_json::json!({"command": "x".repeat(8_193)}),
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn session_tool_preflight_rejects_missing_and_oversized_inputs() {
        let home = tempfile::tempdir().expect("user home");
        let data = tempfile::tempdir().expect("daemon state");
        let identity = Arc::new(crate::identity::system_user_identity_at(
            home.path().to_path_buf(),
            data.path().to_path_buf(),
        ));
        let state = DaemonState::new_with_identity(identity).expect("daemon state");
        assert!(
            session_tool_preflight_in_daemon(
                &state,
                "unused workspace",
                "terminal",
                "unused-session",
                serde_json::json!({"name": "edit"}),
            )
            .await
            .is_err()
        );
        assert!(
            session_tool_preflight_in_daemon(
                &state,
                "unused workspace",
                "terminal",
                "unused-session",
                serde_json::json!({"name": "edit", "input": "x".repeat(1024 * 1024 + 1)}),
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn session_export_returns_complete_markdown_and_json_transcripts() {
        let home = tempfile::tempdir().expect("user home");
        let data = tempfile::tempdir().expect("daemon state");
        let workspace = tempfile::tempdir().expect("workspace");
        let identity = Arc::new(crate::identity::system_user_identity_at(
            home.path().to_path_buf(),
            data.path().to_path_buf(),
        ));
        let state = DaemonState::new_with_identity(identity).expect("daemon state");
        let runtime = state
            .runtime(&workspace.path().to_string_lossy(), "terminal")
            .await
            .expect("workspace runtime");
        let session = runtime
            .manager
            .create(neurust::session::CreateOptions::default())
            .await
            .expect("session");

        let markdown = session_export_in_daemon(
            &state,
            &workspace.path().to_string_lossy(),
            "terminal",
            &session.id,
            "markdown",
        )
        .await
        .expect("Markdown export");
        assert!(markdown.contains(&session.id));
        let json = session_export_in_daemon(
            &state,
            &workspace.path().to_string_lossy(),
            "terminal",
            &session.id,
            "json",
        )
        .await
        .expect("JSON export");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&json).unwrap()["session"]["id"],
            session.id
        );
        assert!(
            session_export_in_daemon(
                &state,
                &workspace.path().to_string_lossy(),
                "terminal",
                &session.id,
                "yaml",
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn session_search_rpc_returns_case_insensitive_matches() {
        let home = tempfile::tempdir().expect("user home");
        let data = tempfile::tempdir().expect("daemon state");
        let workspace = tempfile::tempdir().expect("workspace");
        let identity = Arc::new(crate::identity::system_user_identity_at(
            home.path().to_path_buf(),
            data.path().to_path_buf(),
        ));
        let state = Arc::new(DaemonState::new_with_identity(identity).expect("daemon state"));
        let runtime = state
            .runtime(&workspace.path().to_string_lossy(), "terminal")
            .await
            .expect("workspace runtime");
        let session = runtime
            .manager
            .create(neurust::session::CreateOptions::default())
            .await
            .expect("session");
        let message_id = "msg_search_test";
        runtime
            .store
            .insert_message(&neurust_store::Message {
                id: message_id.to_owned(),
                session_id: session.id.clone(),
                role: neurust_store::Role::User,
                created_at: 1,
                completed_at: None,
                agent_id: None,
                model_ref: None,
                finish: None,
                error: None,
                tokens: Default::default(),
                cost: 0.0,
            })
            .expect("insert message");
        runtime
            .store
            .insert_part(&neurust_store::Part {
                id: "part_search_test".to_owned(),
                message_id: message_id.to_owned(),
                session_id: session.id.clone(),
                ordinal: 0,
                kind: neurust_store::PartKind::Text,
                text: Some("needle in workspace transcript".to_owned()),
                tool_call_id: None,
                tool_name: None,
                tool_input: None,
                tool_output: None,
                tool_error: None,
                tool_status: None,
                tool_metadata: None,
                created_at: 1,
                completed_at: None,
            })
            .expect("insert part");

        let response = daemon_rpc(
            Arc::clone(&state),
            Request {
                protocol: PROTOCOL_VERSION,
                operation: "sessions.search".to_owned(),
                workspace: Some(workspace.path().to_string_lossy().into_owned()),
                mode: Some("terminal".to_owned()),
                limit: Some(20),
                session: None,
                after: None,
                data: serde_json::json!({"query": "NEEDLE"}),
                client_config: None,
                client_configs: Vec::new(),
            },
        )
        .await;
        assert_eq!(response.status, "ok");
        assert_eq!(response.data.as_array().unwrap().len(), 1);
        assert_eq!(response.data[0]["session_id"], session.id);
        assert_eq!(response.data[0]["message_id"], message_id);
    }

    #[test]
    fn system_peer_admission_uses_the_startup_membership_snapshot() {
        let members =
            vec![(1001, PathBuf::from("/home/alice")), (1002, PathBuf::from("/home/bob"))];
        let admitted = startup_admitted_uids(&members, 995);

        assert!(admitted.contains(&1001));
        assert!(admitted.contains(&1002));
        assert!(admitted.contains(&995));
        assert!(admitted.contains(&0));
        assert!(!admitted.contains(&1003));
    }

    #[test]
    fn credential_broker_requires_matching_authenticated_uid() {
        assert!(verify_broker_principal(Some(1001), Some(1001)).is_ok());
        assert!(verify_broker_principal(Some(1001), Some(1002)).is_err());
        assert!(verify_broker_principal(Some(1001), None).is_err());
        assert!(verify_broker_principal(None, Some(1001)).is_err());
    }

    #[tokio::test]
    async fn task_reload_activates_client_snapshot_without_reading_config_directory() {
        let home = tempfile::tempdir().expect("user home");
        let data = tempfile::tempdir().expect("daemon state");
        let identity = Arc::new(crate::identity::system_user_identity_at(
            home.path().to_path_buf(),
            data.path().to_path_buf(),
        ));
        let state = DaemonState::new_with_identity(identity).expect("daemon state");

        let (generation, enabled, _) = state.reload_tasks("").await.expect("empty task config");

        assert_eq!(generation, 1);
        assert_eq!(enabled, 0);
        assert!(!state.identity.paths().config_dir.join("tasks.toml").exists());
        assert_eq!(state.store.active_task_generation().expect("active generation").0, 1);
    }

    #[test]
    fn task_ipc_preflight_rejects_snapshots_over_the_config_limit() {
        let source = " ".repeat(1024 * 1024 + 1);
        let data = serde_json::json!({"source": source});

        let error = match client_workspace_configs("schedule.reload", &data) {
            Ok(_) => {
                panic!("oversized task config must be rejected before workspace snapshot reads")
            }
            Err(error) => error,
        };

        assert!(error.contains("1 MiB limit"), "unexpected error: {error}");
    }

    #[tokio::test]
    async fn workspace_revoke_stops_runtime_and_requires_explicit_restore() {
        let home = tempfile::tempdir().expect("user home");
        let data = tempfile::tempdir().expect("daemon state");
        let workspace = tempfile::tempdir().expect("workspace");
        let identity = Arc::new(crate::identity::system_user_identity_at(
            home.path().to_path_buf(),
            data.path().to_path_buf(),
        ));
        let state = DaemonState::new_with_identity(identity).expect("daemon state");
        let path = workspace.path().to_string_lossy().into_owned();
        let original = state.runtime(&path, "terminal").await.expect("runtime");
        original.manager.create(neurust::session::CreateOptions::default()).await.expect("session");

        state.revoke_workspace(&path).await.expect("stop workspace workers");
        assert!(original.manager.create(neurust::session::CreateOptions::default()).await.is_err());
        assert!(state.runtime(&path, "terminal").await.is_err());

        state.restore_workspace(&path).await.expect("restore after ACL grant");
        let restored = state.runtime(&path, "terminal").await.expect("new runtime");
        assert!(!Arc::ptr_eq(&original, &restored));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn session_permission_mode_rpc_persists_future_turn_mode() {
        let home = tempfile::tempdir().expect("user home");
        let data = tempfile::tempdir().expect("daemon state");
        let workspace = tempfile::tempdir().expect("workspace");
        let identity = Arc::new(crate::identity::system_user_identity_at(
            home.path().to_path_buf(),
            data.path().to_path_buf(),
        ));
        let state = Arc::new(DaemonState::new_with_identity(identity).expect("daemon state"));
        let workspace_path = workspace.path().to_string_lossy().into_owned();
        let created = daemon_rpc(
            Arc::clone(&state),
            Request {
                protocol: PROTOCOL_VERSION,
                operation: "session.create".into(),
                workspace: Some(workspace_path.clone()),
                mode: Some("terminal".into()),
                limit: None,
                session: None,
                after: None,
                data: serde_json::to_value(CreateSessionRequest::default()).unwrap(),
                client_config: None,
                client_configs: Vec::new(),
            },
        )
        .await;
        assert_eq!(created.status, "ok", "{}", created.data);
        let session_id = created.data["id"].as_str().expect("session ID").to_owned();
        let response = daemon_rpc(
            Arc::clone(&state),
            Request {
                protocol: PROTOCOL_VERSION,
                operation: "session.permission_mode.set".into(),
                workspace: Some(workspace_path),
                mode: Some("terminal".into()),
                limit: None,
                session: Some(session_id.clone()),
                after: None,
                data: serde_json::json!({"permission_mode": "auto"}),
                client_config: None,
                client_configs: Vec::new(),
            },
        )
        .await;
        assert_eq!(response.status, "ok", "{}", response.data);
        let session =
            state.store.session(&session_id).expect("read session").expect("session exists");
        assert_eq!(session.permission_mode, neurust::permission::Mode::AutoAccept);
        assert_eq!(response.data["permission_mode"], "auto_accept");
        state.shutdown_workspaces().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_prompt_rpc_keeps_each_requests_selected_mode() {
        use neurust::permission::Mode;
        use tokio::task::JoinSet;

        let home = tempfile::tempdir().expect("user home");
        let data = tempfile::tempdir().expect("daemon state");
        let workspace = tempfile::tempdir().expect("workspace");
        let identity = Arc::new(crate::identity::system_user_identity_at(
            home.path().to_path_buf(),
            data.path().to_path_buf(),
        ));
        let state = Arc::new(DaemonState::new_with_identity(identity).expect("daemon state"));
        let workspace_path = workspace.path().to_string_lossy().into_owned();

        let created = daemon_rpc(
            Arc::clone(&state),
            Request {
                protocol: PROTOCOL_VERSION,
                operation: "session.create".into(),
                workspace: Some(workspace_path.clone()),
                mode: Some("terminal".into()),
                limit: None,
                session: None,
                after: None,
                data: serde_json::to_value(CreateSessionRequest::default()).unwrap(),
                client_config: None,
                client_configs: Vec::new(),
            },
        )
        .await;
        assert_eq!(created.status, "ok");
        let session_id = created.data["id"].as_str().expect("created session id").to_owned();

        let mut calls = JoinSet::new();
        for (mode, prefix) in [("terminal", "terminal"), ("auto", "auto"), ("deny", "deny")] {
            for sequence in 0..8 {
                let state = Arc::clone(&state);
                let workspace = workspace_path.clone();
                let session_id = session_id.clone();
                let input = neurust::session::PromptInput {
                    id: Some(format!("rpc_{prefix}_{sequence}")),
                    text: format!("prompt {sequence}"),
                    ..Default::default()
                };
                let data = serde_json::to_value(SessionPromptRequest { input, queue: true })
                    .expect("prompt request data");
                let request = Request {
                    protocol: PROTOCOL_VERSION,
                    operation: "session.prompt".into(),
                    workspace: Some(workspace),
                    mode: Some(mode.into()),
                    limit: None,
                    session: Some(session_id),
                    after: None,
                    data,
                    client_config: None,
                    client_configs: Vec::new(),
                };
                calls.spawn(async move { daemon_rpc(state, request).await });
            }
        }
        while let Some(result) = calls.join_next().await {
            let response = result.expect("prompt RPC task");
            assert_eq!(response.status, "ok", "{}", response.data);
        }

        let items = state.store.inbox_items(&session_id).expect("persisted prompt inbox");
        assert_eq!(items.len(), 24);
        let mut newest_snapshot = None;
        for item in items {
            let prompt: neurust::session::PromptInput =
                serde_json::from_str(&item.payload).expect("persisted prompt");
            let id = prompt.id.as_deref().expect("prompt id");
            let expected_mode = if id.starts_with("rpc_terminal_") {
                Mode::Prompt
            } else if id.starts_with("rpc_auto_") {
                Mode::AutoAccept
            } else if id.starts_with("rpc_deny_") {
                Mode::DenyAll
            } else {
                panic!("unexpected prompt id {id}");
            };
            let mode = prompt.permission_mode.expect("admitted permission mode");
            let generation = prompt.policy_generation.expect("admitted policy generation");
            assert_eq!(mode, expected_mode, "concurrent RPCs crossed permission modes");
            if newest_snapshot.is_none_or(|(newest, _)| generation > newest) {
                newest_snapshot = Some((generation, mode));
            }
        }
        let final_session = state.store.session(&session_id).unwrap().unwrap();
        assert_eq!(
            newest_snapshot,
            Some((final_session.policy_generation, final_session.permission_mode))
        );
        state.shutdown_workspaces().await;
    }

    #[tokio::test]
    async fn client_config_snapshot_survives_daemon_state_reconstruction() {
        let home = tempfile::tempdir().expect("user home");
        let data = tempfile::tempdir().expect("daemon state");
        let workspace = tempfile::tempdir().expect("workspace");
        let config_dir = home.path().join(".config/picogent");
        std::fs::create_dir_all(config_dir.join("agents")).expect("user config directory");
        std::fs::write(
            config_dir.join("picogent.toml"),
            "model = 'provider/model'\ninstructions = ['notes.md']",
        )
        .expect("user config");
        std::fs::write(
            config_dir.join("agents/reviewer.md"),
            "+++\nname = 'Reviewer'\n+++\nReview.",
        )
        .expect("user agent asset");
        std::fs::write(config_dir.join("notes.md"), "User-level instructions.")
            .expect("user instruction asset");
        let identity = Arc::new(crate::identity::system_user_identity_at(
            home.path().to_path_buf(),
            data.path().to_path_buf(),
        ));
        let submitted =
            crate::config_model::ConfigWalk::client_snapshot(&identity, workspace.path())
                .expect("client snapshot");
        std::fs::remove_file(config_dir.join("picogent.toml"))
            .expect("daemon must not need the user's config file");
        std::fs::remove_dir_all(config_dir.join("agents"))
            .expect("daemon must not need the user's agent files");
        std::fs::remove_file(config_dir.join("notes.md"))
            .expect("daemon must not need the user's instruction files");
        let first =
            DaemonState::new_with_identity(Arc::clone(&identity)).expect("first daemon state");
        let path = workspace.path().to_string_lossy().into_owned();
        first
            .cache_workspace_config_snapshot(&path, submitted.clone())
            .await
            .expect("persist client snapshot");

        let restarted =
            DaemonState::new_with_identity(Arc::clone(&identity)).expect("restarted daemon state");
        let restored = restarted
            .client_config_snapshot(workspace.path())
            .await
            .expect("load persisted snapshot")
            .expect("snapshot is present after restart");
        assert_eq!(
            serde_json::to_value(&restored).unwrap(),
            serde_json::to_value(submitted).unwrap()
        );
        let runtime_config = crate::config_model::ConfigWalk::from_client_snapshot(
            restored,
            &identity,
            workspace.path(),
        )
        .expect("restore runtime config assets");
        let user_assets = runtime_config.structured.dirs.get(1).expect("user asset dir");
        assert!(user_assets.join("agents/reviewer.md").is_file());
        assert_eq!(
            std::fs::read_to_string(user_assets.join("notes.md")).unwrap(),
            "User-level instructions."
        );
    }

    #[tokio::test]
    async fn system_daemon_rejects_chatgpt_auth_snapshots_and_legacy_cache() {
        let home = tempfile::tempdir().expect("user home");
        let data = tempfile::tempdir().expect("daemon state");
        let workspace = tempfile::tempdir().expect("workspace");
        let config_dir = home.path().join(".config/picogent");
        std::fs::create_dir_all(&config_dir).expect("user config directory");
        std::fs::write(
            config_dir.join("picogent.toml"),
            "[extensions.picogent.auth]\nopenai = 'chatgpt'\n",
        )
        .expect("user ChatGPT auth config");
        let identity = Arc::new(crate::identity::system_user_identity_at(
            home.path().to_path_buf(),
            data.path().to_path_buf(),
        ));
        let snapshot =
            crate::config_model::ConfigWalk::client_snapshot(&identity, workspace.path())
                .expect("client snapshot");
        let workspace_path = workspace.path().to_string_lossy().into_owned();

        let per_user =
            DaemonState::new_with_identity(Arc::clone(&identity)).expect("per-user daemon state");
        per_user
            .cache_workspace_config_snapshot(&workspace_path, snapshot.clone())
            .await
            .expect("legacy per-user mode snapshot");

        #[cfg(unix)]
        let owner_uid = {
            // SAFETY: geteuid has no pointer arguments and returns the test process UID.
            unsafe { libc::geteuid() }
        };
        #[cfg(not(unix))]
        let owner_uid = 7;
        let system = DaemonState::new_with_principal(Arc::clone(&identity), Some(owner_uid))
            .expect("system daemon user state");
        let error = system
            .cache_workspace_config_snapshot(&workspace_path, snapshot)
            .await
            .expect_err("system daemon must reject newly submitted ChatGPT Plan auth");
        assert!(error.contains("disabled in multi-user system-daemon mode"));

        let error = system
            .client_config_snapshot(workspace.path())
            .await
            .expect_err("system daemon must reject legacy persisted ChatGPT Plan auth");
        assert!(error.contains("disabled in multi-user system-daemon mode"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn system_user_registry_separates_stores_by_authenticated_uid() {
        use std::os::unix::fs::MetadataExt;

        let state_root = tempfile::tempdir().expect("system state root");
        let first_home = tempfile::tempdir().expect("first user home");
        let second_home = tempfile::tempdir().expect("second user home");
        // SAFETY: geteuid takes no pointers and returns the current test user's UID.
        let first_uid = unsafe { libc::geteuid() };
        let second_uid = first_uid.wrapping_add(1);
        let registry = UserStateRegistry::new(state_root.path().to_path_buf());

        let (first, created) = registry
            .state_for(PrincipalId(first_uid), first_home.path().to_path_buf())
            .await
            .expect("first user state");
        assert!(created);
        let (same_first, created) = registry
            .state_for(PrincipalId(first_uid), second_home.path().to_path_buf())
            .await
            .expect("existing state");
        assert!(!created);
        assert!(Arc::ptr_eq(&first, &same_first));

        let (second, created) = registry
            .state_for(PrincipalId(second_uid), second_home.path().to_path_buf())
            .await
            .expect("second user state");
        assert!(created);
        assert_ne!(first.identity.paths().database, second.identity.paths().database);
        assert!(!Arc::ptr_eq(&first.store, &second.store));
        assert_eq!(
            std::fs::metadata(first.identity.paths().data_dir.as_path())
                .expect("first private state directory")
                .mode()
                & 0o777,
            0o700
        );

        let first_project = first
            .store
            .ensure_project(first_home.path().to_str().expect("first home is UTF-8"))
            .expect("first project");
        let second_project = second
            .store
            .ensure_project(second_home.path().to_str().expect("second home is UTF-8"))
            .expect("second project");
        let shared_session_id = "ses_shared";
        let session = |project_id: String, title: &str| neurust_store::Session {
            id: shared_session_id.to_owned(),
            parent_id: None,
            forked_from: None,
            project_id,
            title: Some(title.to_owned()),
            agent_id: None,
            model_ref: None,
            permission_mode: neurust::permission::Mode::DenyAll,
            policy_generation: 0,
            pinned: false,
            created_at: 1,
            updated_at: 1,
            archived_at: None,
            tokens: neurust_store::TokenUsage::default(),
            cost: 0.0,
        };
        first
            .store
            .create_session(&session(first_project, "first user's session"))
            .expect("create first user's session");
        assert!(
            second.store.session(shared_session_id).expect("query second user's store").is_none(),
            "first user's session ID must not resolve in the second user's database"
        );
        second
            .store
            .create_session(&session(second_project, "second user's session"))
            .expect("create second user's session with the same ID");
        assert_eq!(
            first.store.session(shared_session_id).unwrap().unwrap().title.as_deref(),
            Some("first user's session")
        );
        assert_eq!(
            second.store.session(shared_session_id).unwrap().unwrap().title.as_deref(),
            Some("second user's session")
        );

        let definition = |owner: &str| neurust_store::scheduled_tasks::Definition {
            id: "task_shared".to_owned(),
            enabled: true,
            config_json: format!(r#"{{"owner":"{owner}"}}"#),
            next_fire_utc: Some(100),
        };
        first
            .store
            .activate_task_generation(1, vec![definition("first")], 1)
            .expect("activate first user's task generation");
        second
            .store
            .activate_task_generation(1, vec![definition("second")], 1)
            .expect("activate second user's task generation");
        let first_task = first.store.active_task_generation().unwrap().1.remove(0);
        let second_task = second.store.active_task_generation().unwrap().1.remove(0);
        assert_ne!(first_task.config_json, second_task.config_json);

        let run = |owner: &str| neurust_store::scheduled_tasks::Run {
            id: "run_shared".to_owned(),
            task_id: "task_shared".to_owned(),
            generation: 1,
            occurrence_utc: 100,
            state: neurust_store::scheduled_tasks::RunState::Queued,
            created_at: 1,
            session_id: None,
            effective_policy_json: Some(format!(r#"{{"owner":"{owner}"}}"#)),
            error: None,
        };
        assert!(
            first.store.record_task_occurrence(run("first"), Some(200)).unwrap(),
            "first user's scheduled run is stored"
        );
        assert!(
            second.store.task_run("run_shared").unwrap().is_none(),
            "first user's run ID must not resolve in the second user's database"
        );
        assert!(
            second.store.record_task_occurrence(run("second"), Some(200)).unwrap(),
            "second user can use the same run ID"
        );
        assert_ne!(
            first.store.task_run("run_shared").unwrap().unwrap().effective_policy_json,
            second.store.task_run("run_shared").unwrap().unwrap().effective_policy_json
        );
    }

    #[cfg(unix)]
    #[test]
    fn system_workspace_access_requires_the_authenticated_owner() {
        let workspace = tempfile::tempdir().expect("workspace");
        // SAFETY: geteuid takes no pointers and returns the current test user's UID.
        let uid = unsafe { libc::geteuid() };
        assert!(verify_workspace_owner(workspace.path(), uid).is_ok());
        assert!(verify_workspace_owner(workspace.path(), uid.wrapping_add(1)).is_err());
    }

    async fn read_response<R>(reader: &mut R) -> Response
    where
        R: tokio::io::AsyncRead + Unpin,
    {
        use tokio::io::AsyncReadExt;

        let mut length = [0_u8; 4];
        reader.read_exact(&mut length).await.expect("response length");
        let length = u32::from_be_bytes(length) as usize;
        assert!(length <= MAX_RESPONSE_BYTES, "test response is bounded");
        let mut bytes = vec![0; length];
        reader.read_exact(&mut bytes).await.expect("response body");
        serde_json::from_slice(&bytes).expect("valid daemon response")
    }

    async fn daemon_rpc(state: Arc<DaemonState>, request: Request) -> Response {
        daemon_rpc_authenticated(state, request, None).await.expect("daemon RPC")
    }

    async fn daemon_rpc_authenticated(
        state: Arc<DaemonState>,
        request: Request,
        peer_uid: Option<u32>,
    ) -> Result<Response, String> {
        use tokio::io::AsyncWriteExt;

        let (mut client, server) = tokio::io::duplex(64 * 1024);
        let (shutdown, _) = tokio::sync::watch::channel(false);
        let server_task = tokio::spawn(handle_connection(server, shutdown, state, false, peer_uid));
        let bytes = encode_request(request).expect("encode request");
        client.write_all(&(bytes.len() as u32).to_be_bytes()).await.expect("write request length");
        client.write_all(&bytes).await.expect("write request body");
        let response = read_response(&mut client).await;
        server_task.await.expect("daemon RPC task")?;
        Ok(response)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn system_user_rpc_requires_peer_to_match_selected_user_state() {
        let state_root = tempfile::tempdir().expect("system state root");
        let first_home = tempfile::tempdir().expect("first user home");
        let second_home = tempfile::tempdir().expect("second user home");
        let workspace = tempfile::tempdir().expect("first user's workspace");
        // SAFETY: geteuid takes no pointers and returns the current test user's UID.
        let first_uid = unsafe { libc::geteuid() };
        let second_uid = first_uid.wrapping_add(1);
        let registry = UserStateRegistry::new(state_root.path().to_path_buf());
        let (first, _) = registry
            .state_for(PrincipalId(first_uid), first_home.path().to_path_buf())
            .await
            .expect("first user's state");
        let (second, _) = registry
            .state_for(PrincipalId(second_uid), second_home.path().to_path_buf())
            .await
            .expect("second user's state");
        let health = |client_configs| Request {
            protocol: PROTOCOL_VERSION,
            operation: "health".to_owned(),
            workspace: None,
            mode: None,
            limit: None,
            session: None,
            after: None,
            data: serde_json::Value::Null,
            client_config: None,
            client_configs,
        };

        for (state, uid) in [(first.clone(), first_uid), (second.clone(), second_uid)] {
            let response = daemon_rpc_authenticated(state, health(Vec::new()), Some(uid))
                .await
                .expect("authenticated user RPC");
            assert_eq!(response.status, "ok");
            assert_eq!(response.data["system_service"], true);
        }

        let workspace_path = workspace.path().to_string_lossy().into_owned();
        let snapshot =
            crate::config_model::ConfigWalk::client_snapshot(&first.identity, workspace.path())
                .expect("first user's client config snapshot");
        let request = health(vec![ClientWorkspaceConfig {
            workspace: workspace_path.clone(),
            snapshot: snapshot.clone(),
        }]);
        let response = daemon_rpc_authenticated(first.clone(), request, Some(first_uid))
            .await
            .expect("first user's config snapshot RPC");
        assert_eq!(response.status, "ok");
        assert_eq!(
            serde_json::to_value(first.client_config_snapshot(workspace.path()).await.unwrap())
                .unwrap(),
            serde_json::to_value(Some(snapshot.clone())).unwrap()
        );
        assert!(
            second.client_config_snapshot(workspace.path()).await.unwrap().is_none(),
            "a user's config snapshot must not appear in another user's state"
        );

        let request = health(vec![ClientWorkspaceConfig { workspace: workspace_path, snapshot }]);
        let (mut client, server) = tokio::io::duplex(64 * 1024);
        let bytes = encode_request(request).expect("encode cross-user config request");
        use tokio::io::AsyncWriteExt;
        client
            .write_all(&(bytes.len() as u32).to_be_bytes())
            .await
            .expect("write cross-user request length");
        client.write_all(&bytes).await.expect("write cross-user request");
        let (shutdown, _) = tokio::sync::watch::channel(false);
        let mismatch = handle_connection(server, shutdown, second.clone(), false, Some(first_uid))
            .await
            .expect_err("a peer must not use another user's state");
        assert!(mismatch.contains("peer does not match per-user state"));
        assert!(
            second.client_config_snapshot(workspace.path()).await.unwrap().is_none(),
            "rejected cross-user config must not be cached"
        );
    }

    #[test]
    fn daemon_file_lock_is_exclusive_and_released_with_its_handle() {
        let directory = tempfile::tempdir().expect("temporary lock directory");
        let path = directory.path().join("daemon.lock");
        let first = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .expect("first lock handle");
        try_exclusive_file_lock(&first, &path).expect("first owner acquires lock");

        let second = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .expect("second lock handle");
        assert!(try_exclusive_file_lock(&second, &path).is_err());

        drop(first);
        try_exclusive_file_lock(&second, &path).expect("lock releases when owner exits");
    }

    #[cfg(unix)]
    #[test]
    fn daemon_lock_file_is_private_and_refuses_a_second_owner() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().expect("temporary lock directory");
        let first = acquire_daemon_lock(directory.path()).expect("first daemon owns lock");
        let metadata = first.metadata().expect("lock metadata");
        assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
        assert!(acquire_daemon_lock(directory.path()).is_err());
    }

    #[test]
    fn interrupted_scheduled_execution_recovers_as_outcome_unknown() {
        use neurust_store::scheduled_tasks::RunState;

        assert_eq!(
            recovered_task_outcome(neurust::bus::kind::SESSION_EXECUTION_SUCCEEDED),
            RunState::Succeeded,
        );
        assert_eq!(
            recovered_task_outcome(neurust::bus::kind::SESSION_EXECUTION_FAILED),
            RunState::Failed,
        );
        assert_eq!(
            recovered_task_outcome(neurust::bus::kind::SESSION_EXECUTION_INTERRUPTED),
            RunState::OutcomeUnknown,
        );
    }

    #[test]
    fn clean_shutdown_cancels_scheduled_occurrence_for_manual_retry() {
        use neurust_store::scheduled_tasks::RunState;

        let (stopped_state, stopped_reason) = shutdown_task_outcome(true);
        assert_eq!(stopped_state, RunState::Cancelled);
        assert!(stopped_reason.unwrap().contains("retry it manually"));

        let (uncertain_state, uncertain_reason) = shutdown_task_outcome(false);
        assert_eq!(uncertain_state, RunState::Cancelled);
        assert!(uncertain_reason.unwrap().contains("requires inspection"));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn shutdown_before_workspace_runtime_cancels_the_claimed_occurrence() {
        use neurust_store::scheduled_tasks::RunState;

        let workspace = tempfile::tempdir().expect("temporary workspace");
        let store = Arc::new(scheduler_store(workspace.path()));
        assert_eq!(record_due_task_occurrences(&store, 60_000).expect("due occurrence"), 1);
        let claim = store
            .claim_task_run(
                "task_nightly_g1_60000",
                "shutdown-test",
                60_000,
                TASK_RUN_LEASE_SECONDS,
            )
            .expect("claim occurrence")
            .expect("occurrence is claimable");
        let state = Arc::new(DaemonState {
            identity: Arc::new(crate::identity::identity()),
            owner_uid: None,
            store: Arc::clone(&store),
            buses: tokio::sync::Mutex::default(),
            runtimes: tokio::sync::Mutex::default(),
            runtime_gate: tokio::sync::RwLock::default(),
            revoked_workspaces: tokio::sync::Mutex::default(),
            workspace_configs: tokio::sync::Mutex::default(),
            credential_broker: tokio::sync::Mutex::default(),
            tasks: tokio::sync::RwLock::new(TaskSnapshot {
                generation: 1,
                config: crate::scheduled_tasks::TaskFile::default(),
                last_error: None,
            }),
        });
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        shutdown_tx.send(true).expect("shutdown receiver is attached");

        let (terminal, error) = execute_claimed_task(&state, &claim, shutdown_rx)
            .await
            .expect("clean shutdown returns a terminal outcome");
        assert_eq!(terminal, RunState::Cancelled);
        assert!(error.expect("cancellation reason").contains("retry it manually"));
        assert!(
            store
                .finish_task_run(&claim, terminal, 60_001, Some("clean shutdown"))
                .expect("persist cancellation")
        );
        assert_eq!(store.task_run(&claim.run.id).unwrap().unwrap().state, RunState::Cancelled);
        assert!(store.claimable_task_runs(60_001, TASK_RUN_LEASE_SECONDS, 10).unwrap().is_empty());
    }

    fn scheduler_store(workspace: &std::path::Path) -> neurust_store::Store {
        scheduler_store_with_ids(workspace, &["nightly"])
    }

    fn scheduler_store_with_ids(
        workspace: &std::path::Path,
        task_ids: &[&str],
    ) -> neurust_store::Store {
        let definitions = task_ids
            .iter()
            .map(|id| {
                let task = serde_json::json!({
                    "id": id,
                    "enabled": true,
                    "workspace": workspace,
                    "prompt": "Review the project.",
                    "agent": null,
                    "model": null,
                    "session": "new_per_run",
                    "overlap": "skip",
                    "timeout_seconds": 60,
                    "sandbox": "strong",
                    "schedule": {"cron": "* * * * *", "timezone": "UTC"},
                    "policy": {"default": "deny", "network_default": "deny", "tools": []},
                    "misfire": {"policy": "run_once", "grace_seconds": 3600}
                });
                neurust_store::scheduled_tasks::Definition {
                    id: (*id).to_owned(),
                    enabled: true,
                    config_json: task.to_string(),
                    next_fire_utc: Some(0),
                }
            })
            .collect();
        let store = neurust_store::Store::memory().expect("in-memory scheduler store");
        store.activate_task_generation(1, definitions, 0).expect("activate test task");
        store
    }

    #[tokio::test]
    async fn system_scheduler_honors_global_cap_above_per_user_default() {
        use neurust_store::scheduled_tasks::RunState;

        let workspace = tempfile::tempdir().expect("temporary workspace");
        let store = Arc::new(scheduler_store_with_ids(
            workspace.path(),
            &["review-one", "review-two", "review-three"],
        ));
        assert_eq!(record_due_task_occurrences(&store, 60_000).expect("queue runs"), 3);
        let state = Arc::new(DaemonState {
            identity: Arc::new(crate::identity::identity()),
            owner_uid: None,
            store: Arc::clone(&store),
            buses: tokio::sync::Mutex::default(),
            runtimes: tokio::sync::Mutex::default(),
            runtime_gate: tokio::sync::RwLock::default(),
            revoked_workspaces: tokio::sync::Mutex::default(),
            workspace_configs: tokio::sync::Mutex::default(),
            credential_broker: tokio::sync::Mutex::default(),
            tasks: tokio::sync::RwLock::new(TaskSnapshot {
                generation: 1,
                config: crate::scheduled_tasks::TaskFile::default(),
                last_error: None,
            }),
        });
        let global_slots = Arc::new(tokio::sync::Semaphore::new(3));
        let (_shutdown_tx, shutdown) = tokio::sync::watch::channel(false);
        let mut workers = tokio::task::JoinSet::new();

        launch_claimable_task_runs(&state, &mut workers, &shutdown, &global_slots);

        assert_eq!(workers.len(), 3, "one user's runs may fill the global cap");
        for id in ["review-one", "review-two", "review-three"] {
            assert_eq!(
                store
                    .task_run(&task_occurrence_id(id, 1, 60_000))
                    .expect("read run")
                    .expect("claimed run")
                    .state,
                RunState::Running
            );
        }
        workers.abort_all();
    }

    #[tokio::test]
    async fn separate_user_schedulers_share_the_system_run_cap() {
        use neurust_store::scheduled_tasks::RunState;

        let first_workspace = tempfile::tempdir().expect("first workspace");
        let second_workspace = tempfile::tempdir().expect("second workspace");
        let first_store = Arc::new(scheduler_store(first_workspace.path()));
        let second_store = Arc::new(scheduler_store(second_workspace.path()));
        record_due_task_occurrences(&first_store, 60_000).expect("queue first user's run");
        record_due_task_occurrences(&second_store, 60_000).expect("queue second user's run");

        let make_state = |store: Arc<neurust_store::Store>| {
            Arc::new(DaemonState {
                identity: Arc::new(crate::identity::identity()),
                owner_uid: None,
                store,
                buses: tokio::sync::Mutex::default(),
                runtimes: tokio::sync::Mutex::default(),
                runtime_gate: tokio::sync::RwLock::default(),
                revoked_workspaces: tokio::sync::Mutex::default(),
                workspace_configs: tokio::sync::Mutex::default(),
                credential_broker: tokio::sync::Mutex::default(),
                tasks: tokio::sync::RwLock::new(TaskSnapshot {
                    generation: 1,
                    config: crate::scheduled_tasks::TaskFile::default(),
                    last_error: None,
                }),
            })
        };
        let first = make_state(Arc::clone(&first_store));
        let second = make_state(Arc::clone(&second_store));
        let global_slots = Arc::new(tokio::sync::Semaphore::new(1));
        let (_shutdown_tx, shutdown) = tokio::sync::watch::channel(false);
        let mut workers = tokio::task::JoinSet::new();

        launch_claimable_task_runs(&first, &mut workers, &shutdown, &global_slots);
        launch_claimable_task_runs(&second, &mut workers, &shutdown, &global_slots);

        assert_eq!(workers.len(), 1, "the shared cap admits only one user's run");
        assert_eq!(
            first_store.task_run("task_nightly_g1_60000").unwrap().unwrap().state,
            RunState::Running
        );
        assert_eq!(
            second_store.task_run("task_nightly_g1_60000").unwrap().unwrap().state,
            RunState::Queued
        );
        workers.abort_all();
    }

    #[test]
    fn scheduler_records_due_occurrence_once_and_advances_cursor() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        let store = scheduler_store(workspace.path());

        assert_eq!(record_due_task_occurrences(&store, 60_000).expect("scheduler tick"), 1);
        assert_eq!(record_due_task_occurrences(&store, 60_000).expect("repeated tick"), 0);
        let (_, definitions) = store.active_task_generation().expect("active task config");
        assert_eq!(definitions[0].next_fire_utc, Some(120_000));
        let runs = store.claimable_task_runs(60_000, 30, 10).expect("queued runs");
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].state, neurust_store::scheduled_tasks::RunState::Queued);
        let policy: neurust::permission::ToolAccessPolicy = serde_json::from_str(
            runs[0].effective_policy_json.as_deref().expect("persisted run policy"),
        )
        .expect("valid effective run policy");
        assert!(policy.tools.is_empty());
        assert!(policy.egress.is_empty());
        assert!(!policy.allow_hardlink_writes);
    }

    #[test]
    fn scheduler_marks_overlapping_occurrence_skipped() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        let store = scheduler_store(workspace.path());

        assert_eq!(record_due_task_occurrences(&store, 60_000).expect("first tick"), 1);
        assert_eq!(record_due_task_occurrences(&store, 120_000).expect("overlap tick"), 1);
        let runs = store.claimable_task_runs(120_000, 30, 10).expect("queued runs");
        assert_eq!(runs.len(), 1, "the skipped overlap is not claimable");
        assert_eq!(runs[0].state, neurust_store::scheduled_tasks::RunState::Queued);
        let skipped = store
            .task_run("task_nightly_g1_120000")
            .expect("read overlap record")
            .expect("overlap occurrence persisted");
        assert_eq!(skipped.state, neurust_store::scheduled_tasks::RunState::Skipped);
        assert_eq!(skipped.error.as_deref(), Some("overlap policy skipped this occurrence"));
        let (_, definitions) = store.active_task_generation().expect("active task config");
        assert_eq!(definitions[0].next_fire_utc, Some(180_000));
    }

    #[cfg(not(target_os = "linux"))]
    #[tokio::test]
    async fn scheduled_runs_fail_closed_without_the_linux_worker_backend() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        let store = Arc::new(scheduler_store(workspace.path()));
        assert_eq!(record_due_task_occurrences(&store, 60_000).expect("queue occurrence"), 1);
        let claim = store
            .claim_task_run("task_nightly_g1_60000", "test-worker", 60_000, TASK_RUN_LEASE_SECONDS)
            .expect("claim queued task")
            .expect("task was claimable");
        let state = Arc::new(DaemonState {
            identity: Arc::new(crate::identity::identity()),
            owner_uid: None,
            store,
            buses: tokio::sync::Mutex::default(),
            runtimes: tokio::sync::Mutex::default(),
            runtime_gate: tokio::sync::RwLock::default(),
            revoked_workspaces: tokio::sync::Mutex::default(),
            workspace_configs: tokio::sync::Mutex::default(),
            credential_broker: tokio::sync::Mutex::default(),
            tasks: tokio::sync::RwLock::new(TaskSnapshot {
                generation: 1,
                config: crate::scheduled_tasks::TaskFile::default(),
                last_error: None,
            }),
        });
        let (_shutdown_tx, shutdown) = tokio::sync::watch::channel(false);

        let outcome =
            execute_claimed_task(&state, &claim, shutdown).await.expect("terminal result");
        assert_eq!(outcome.0, neurust_store::scheduled_tasks::RunState::Failed);
        assert!(outcome.1.unwrap().contains("scheduled execution is available only"));
    }

    #[tokio::test]
    async fn usage_report_uses_the_daemon_workspace_project_scope() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        let state = Arc::new(DaemonState {
            identity: Arc::new(crate::identity::identity()),
            owner_uid: None,
            store: Arc::new(neurust_store::Store::memory().expect("shared store")),
            buses: tokio::sync::Mutex::default(),
            runtimes: tokio::sync::Mutex::default(),
            runtime_gate: tokio::sync::RwLock::default(),
            revoked_workspaces: tokio::sync::Mutex::default(),
            workspace_configs: tokio::sync::Mutex::default(),
            credential_broker: tokio::sync::Mutex::default(),
            tasks: tokio::sync::RwLock::new(TaskSnapshot {
                generation: 0,
                config: crate::scheduled_tasks::TaskFile::default(),
                last_error: None,
            }),
        });

        let report = usage_report_in_daemon(
            &state,
            Some(&workspace.path().to_string_lossy()),
            "terminal",
            30,
            false,
        )
        .await
        .expect("workspace usage report");
        let runtime = state
            .runtime(&workspace.path().to_string_lossy(), "terminal")
            .await
            .expect("workspace runtime");

        assert_eq!(report["scope"], runtime.project);
        assert_eq!(report["sessions"], 0);
        assert_eq!(report["input"], 0);
    }

    #[tokio::test]
    async fn session_inbox_rejects_sessions_outside_the_workspace() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        let other_workspace = tempfile::tempdir().expect("other workspace");
        let state = Arc::new(DaemonState {
            identity: Arc::new(crate::identity::identity()),
            owner_uid: None,
            store: Arc::new(neurust_store::Store::memory().expect("shared store")),
            buses: tokio::sync::Mutex::default(),
            runtimes: tokio::sync::Mutex::default(),
            runtime_gate: tokio::sync::RwLock::default(),
            revoked_workspaces: tokio::sync::Mutex::default(),
            workspace_configs: tokio::sync::Mutex::default(),
            credential_broker: tokio::sync::Mutex::default(),
            tasks: tokio::sync::RwLock::new(TaskSnapshot {
                generation: 0,
                config: crate::scheduled_tasks::TaskFile::default(),
                last_error: None,
            }),
        });
        let runtime = state
            .runtime(&workspace.path().to_string_lossy(), "terminal")
            .await
            .expect("workspace runtime");
        let session = runtime
            .manager
            .create(neurust::session::CreateOptions::default())
            .await
            .expect("session");

        let inbox = session_inbox_in_daemon(
            &state,
            &workspace.path().to_string_lossy(),
            "terminal",
            &session.id,
        )
        .await
        .expect("workspace inbox");
        assert_eq!(inbox, serde_json::json!([]));
        assert!(
            session_inbox_in_daemon(
                &state,
                &other_workspace.path().to_string_lossy(),
                "terminal",
                &session.id,
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn session_revert_state_is_workspace_scoped_and_reports_empty_state() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        let other_workspace = tempfile::tempdir().expect("other workspace");
        let state = Arc::new(DaemonState {
            identity: Arc::new(crate::identity::identity()),
            owner_uid: None,
            store: Arc::new(neurust_store::Store::memory().expect("shared store")),
            buses: tokio::sync::Mutex::default(),
            runtimes: tokio::sync::Mutex::default(),
            runtime_gate: tokio::sync::RwLock::default(),
            revoked_workspaces: tokio::sync::Mutex::default(),
            workspace_configs: tokio::sync::Mutex::default(),
            credential_broker: tokio::sync::Mutex::default(),
            tasks: tokio::sync::RwLock::new(TaskSnapshot {
                generation: 0,
                config: crate::scheduled_tasks::TaskFile::default(),
                last_error: None,
            }),
        });
        let runtime = state
            .runtime(&workspace.path().to_string_lossy(), "terminal")
            .await
            .expect("workspace runtime");
        let session = runtime
            .manager
            .create(neurust::session::CreateOptions::default())
            .await
            .expect("session");

        let inspected = session_revert_state_in_daemon(
            &state,
            &workspace.path().to_string_lossy(),
            "terminal",
            &session.id,
            Some("missing-message"),
        )
        .await
        .expect("revert state");
        assert_eq!(inspected["revert_guard"]["undoable"], true);
        assert_eq!(inspected["revert_guard"]["previous_reverts"], 0);
        assert!(inspected["undoable_revert"].is_null());
        assert_eq!(inspected["removed_counts"]["messages"], 0);
        assert_eq!(inspected["removed_counts"]["parts"], 0);
        assert!(
            session_revert_state_in_daemon(
                &state,
                &other_workspace.path().to_string_lossy(),
                "terminal",
                &session.id,
                None,
            )
            .await
            .is_err()
        );
    }

    #[test]
    fn closing_an_idle_session_releases_resources_without_deleting_history() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_stack_size(8 * 1024 * 1024)
            .enable_all()
            .build()
            .expect("test runtime");
        runtime.block_on(async {
            let workspace = tempfile::tempdir().expect("temporary workspace");
            let other_workspace = tempfile::tempdir().expect("other workspace");
            let state = Arc::new(DaemonState {
                identity: Arc::new(crate::identity::identity()),
                owner_uid: None,
                store: Arc::new(neurust_store::Store::memory().expect("shared store")),
                buses: tokio::sync::Mutex::default(),
                runtimes: tokio::sync::Mutex::default(),
                runtime_gate: tokio::sync::RwLock::default(),
                revoked_workspaces: tokio::sync::Mutex::default(),
                workspace_configs: tokio::sync::Mutex::default(),
                credential_broker: tokio::sync::Mutex::default(),
                tasks: tokio::sync::RwLock::new(TaskSnapshot {
                    generation: 0,
                    config: crate::scheduled_tasks::TaskFile::default(),
                    last_error: None,
                }),
            });
            let workspace_path = workspace.path().to_string_lossy();
            let runtime = state.runtime(&workspace_path, "terminal").await.expect("runtime");
            let session = runtime
                .manager
                .create(neurust::session::CreateOptions::default())
                .await
                .expect("session");

            let close_request = |workspace: &std::path::Path| Request {
                protocol: PROTOCOL_VERSION,
                operation: "session.close".into(),
                workspace: Some(workspace.to_string_lossy().into_owned()),
                mode: Some("terminal".into()),
                limit: None,
                session: Some(session.id.clone()),
                after: None,
                data: serde_json::Value::Null,
                client_config: None,
                client_configs: Vec::new(),
            };
            let response = daemon_rpc(state.clone(), close_request(workspace.path())).await;
            assert_eq!(response.status, "ok");
            assert_eq!(response.data["closed"], true);
            assert!(
                runtime.store.session(&session.id).expect("session lookup").is_some(),
                "closing releases attached resources but keeps the durable session"
            );
            let rejected = daemon_rpc(state, close_request(other_workspace.path())).await;
            assert_eq!(rejected.status, "error", "closing remains workspace-scoped");
        });
    }

    #[tokio::test]
    async fn coding_plan_is_durable_bounded_and_workspace_scoped() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        let other_workspace = tempfile::tempdir().expect("other workspace");
        let state = Arc::new(DaemonState {
            identity: Arc::new(crate::identity::identity()),
            owner_uid: None,
            store: Arc::new(neurust_store::Store::memory().expect("shared store")),
            buses: tokio::sync::Mutex::default(),
            runtimes: tokio::sync::Mutex::default(),
            runtime_gate: tokio::sync::RwLock::default(),
            revoked_workspaces: tokio::sync::Mutex::default(),
            workspace_configs: tokio::sync::Mutex::default(),
            credential_broker: tokio::sync::Mutex::default(),
            tasks: tokio::sync::RwLock::new(TaskSnapshot {
                generation: 0,
                config: crate::scheduled_tasks::TaskFile::default(),
                last_error: None,
            }),
        });
        let workspace_path = workspace.path().to_string_lossy();
        let runtime = state.runtime(&workspace_path, "terminal").await.expect("runtime");
        let session = runtime
            .manager
            .create(neurust::session::CreateOptions::default())
            .await
            .expect("session");
        let plan = crate::coding_plan::Plan {
            task: "implement persistent plans".into(),
            steps: vec![crate::coding_plan::Step {
                text: "persist the task list".into(),
                complete: true,
                depends_on: Vec::new(),
            }],
            approved: false,
        };
        session_plan_in_daemon(
            &state,
            &workspace_path,
            "terminal",
            &session.id,
            Some(serde_json::to_value(&plan).unwrap()),
        )
        .await
        .expect("save plan");
        assert_eq!(
            session_plan_in_daemon(&state, &workspace_path, "terminal", &session.id, None)
                .await
                .expect("load plan"),
            serde_json::to_value(&plan).unwrap()
        );
        let mut tasks = crate::coding_tasks::TaskList::default();
        let first = tasks.add("inspect the change", Vec::new()).expect("add task");
        tasks.add("implement it", vec![first]).expect("add dependent task");
        session_tasks_in_daemon(
            &state,
            &workspace_path,
            "terminal",
            &session.id,
            Some(serde_json::to_value(&tasks).unwrap()),
        )
        .await
        .expect("save tasks");
        assert_eq!(
            session_tasks_in_daemon(&state, &workspace_path, "terminal", &session.id, None)
                .await
                .expect("load tasks"),
            serde_json::to_value(&tasks).unwrap()
        );
        assert!(
            session_plan_in_daemon(
                &state,
                &other_workspace.path().to_string_lossy(),
                "terminal",
                &session.id,
                None,
            )
            .await
            .is_err()
        );
        assert!(
            session_plan_in_daemon(
                &state,
                &workspace_path,
                "terminal",
                &session.id,
                Some(serde_json::json!({"task": "empty plan", "steps": []})),
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn session_sandbox_modes_are_durable_acknowledged_and_ceiling_checked() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        let state = Arc::new(DaemonState {
            identity: Arc::new(crate::identity::identity()),
            owner_uid: None,
            store: Arc::new(neurust_store::Store::memory().expect("shared store")),
            buses: tokio::sync::Mutex::default(),
            runtimes: tokio::sync::Mutex::default(),
            runtime_gate: tokio::sync::RwLock::default(),
            revoked_workspaces: tokio::sync::Mutex::default(),
            workspace_configs: tokio::sync::Mutex::default(),
            credential_broker: tokio::sync::Mutex::default(),
            tasks: tokio::sync::RwLock::new(TaskSnapshot {
                generation: 0,
                config: crate::scheduled_tasks::TaskFile::default(),
                last_error: None,
            }),
        });
        let workspace = workspace.path().to_string_lossy().into_owned();
        let runtime = state.runtime(&workspace, "terminal").await.expect("workspace runtime");
        let session = runtime
            .manager
            .create(neurust::session::CreateOptions::default())
            .await
            .expect("session");
        let modes = serde_json::json!({
            "modes": {
                "shell": {"mode": "minimal", "acknowledged": true}
            }
        });

        let stored = session_sandbox_modes_in_daemon(
            &state,
            &workspace,
            "terminal",
            &session.id,
            Some(modes),
        )
        .await
        .expect("acknowledged session mode is accepted");
        assert_eq!(stored["shell"]["mode"], "minimal");
        assert_eq!(stored["shell"]["acknowledged"], true);
        assert_eq!(runtime.store.session(&session.id).unwrap().unwrap().policy_generation, 1);

        let error = session_sandbox_modes_in_daemon(
            &state,
            &workspace,
            "terminal",
            &session.id,
            Some(serde_json::json!({
                "modes": {
                    "shell": {"mode": "off", "acknowledged": false}
                }
            })),
        )
        .await
        .expect_err("unacknowledged weaker mode must be rejected");
        assert!(error.contains("acknowledgement"));
        assert_eq!(
            runtime.store.session_sandbox_modes(&session.id).unwrap()["shell"].mode,
            neurust::permission::SandboxMode::Minimal
        );

        runtime.config_walk.lock().unwrap().effective_security_policy.sandbox_mode_max =
            Some(std::collections::BTreeMap::from([(
                crate::security_policy::SandboxCapability::Shell,
                crate::security_policy::SandboxMode::Secure,
            )]));
        let error = session_sandbox_modes_in_daemon(
            &state,
            &workspace,
            "terminal",
            &session.id,
            Some(serde_json::json!({
                "modes": {
                    "shell": {"mode": "minimal", "acknowledged": true}
                }
            })),
        )
        .await
        .expect_err("administrator secure ceiling must reject a weaker choice");
        assert!(error.contains("policy does not allow"), "unexpected ceiling error: {error}");
    }

    #[tokio::test]
    async fn session_mutations_run_on_the_daemon_workspace_manager() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        let state = Arc::new(DaemonState {
            identity: Arc::new(crate::identity::identity()),
            owner_uid: None,
            store: Arc::new(neurust_store::Store::memory().expect("shared store")),
            buses: tokio::sync::Mutex::default(),
            runtimes: tokio::sync::Mutex::default(),
            runtime_gate: tokio::sync::RwLock::default(),
            revoked_workspaces: tokio::sync::Mutex::default(),
            workspace_configs: tokio::sync::Mutex::default(),
            credential_broker: tokio::sync::Mutex::default(),
            tasks: tokio::sync::RwLock::new(TaskSnapshot {
                generation: 0,
                config: crate::scheduled_tasks::TaskFile::default(),
                last_error: None,
            }),
        });
        let runtime = state
            .runtime(&workspace.path().to_string_lossy(), "terminal")
            .await
            .expect("workspace runtime");
        let session = runtime
            .manager
            .create(neurust::session::CreateOptions::default())
            .await
            .expect("session");

        let renamed = mutate_session_in_daemon(
            &state,
            &workspace.path().to_string_lossy(),
            "terminal",
            &session.id,
            serde_json::json!({"action": "rename", "value": {"title": "Review"}}),
        )
        .await
        .expect("rename through daemon");
        assert_eq!(renamed["title"], "Review");

        let pinned = mutate_session_in_daemon(
            &state,
            &workspace.path().to_string_lossy(),
            "terminal",
            &session.id,
            serde_json::json!({"action": "set_pinned", "value": true}),
        )
        .await
        .expect("pin through daemon");
        assert_eq!(pinned["pinned"], true);
        assert!(runtime.store.session(&session.id).expect("read pinned session").unwrap().pinned);

        let unpinned = mutate_session_in_daemon(
            &state,
            &workspace.path().to_string_lossy(),
            "terminal",
            &session.id,
            serde_json::json!({"action": "set_pinned", "value": false}),
        )
        .await
        .expect("unpin through daemon");
        assert_eq!(unpinned["pinned"], false);

        let fork = mutate_session_in_daemon(
            &state,
            &workspace.path().to_string_lossy(),
            "terminal",
            &session.id,
            serde_json::json!({"action": "fork", "value": {}}),
        )
        .await
        .expect("fork through daemon");
        assert_eq!(fork["forked_from"], session.id);

        let reverted = mutate_session_in_daemon(
            &state,
            &workspace.path().to_string_lossy(),
            "terminal",
            &session.id,
            serde_json::json!({"action": "revert", "value": {}}),
        )
        .await
        .expect("revert through daemon");
        assert_eq!(reverted["session"], session.id);
        assert_eq!(reverted["undoable"], true);

        let undone = mutate_session_in_daemon(
            &state,
            &workspace.path().to_string_lossy(),
            "terminal",
            &session.id,
            serde_json::json!({"action": "undo_revert", "value": null}),
        )
        .await
        .expect("undo through daemon");
        assert_eq!(undone["session"], session.id);
    }

    #[tokio::test]
    async fn session_cursor_is_workspace_scoped() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        let other_workspace = tempfile::tempdir().expect("other workspace");
        let state = Arc::new(DaemonState {
            identity: Arc::new(crate::identity::identity()),
            owner_uid: None,
            store: Arc::new(neurust_store::Store::memory().expect("shared store")),
            buses: tokio::sync::Mutex::default(),
            runtimes: tokio::sync::Mutex::default(),
            runtime_gate: tokio::sync::RwLock::default(),
            revoked_workspaces: tokio::sync::Mutex::default(),
            workspace_configs: tokio::sync::Mutex::default(),
            credential_broker: tokio::sync::Mutex::default(),
            tasks: tokio::sync::RwLock::new(TaskSnapshot {
                generation: 0,
                config: crate::scheduled_tasks::TaskFile::default(),
                last_error: None,
            }),
        });
        let runtime = state
            .runtime(&workspace.path().to_string_lossy(), "terminal")
            .await
            .expect("workspace runtime");
        let session = runtime
            .manager
            .create(neurust::session::CreateOptions::default())
            .await
            .expect("session");

        assert_eq!(
            session_cursor_in_daemon(
                &state,
                &workspace.path().to_string_lossy(),
                "terminal",
                &session.id,
            )
            .await
            .expect("cursor"),
            1
        );
        assert!(
            session_cursor_in_daemon(
                &state,
                &other_workspace.path().to_string_lossy(),
                "terminal",
                &session.id,
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn shell_jobs_require_a_session_in_the_requested_workspace() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        let other_workspace = tempfile::tempdir().expect("other workspace");
        let state = Arc::new(DaemonState {
            identity: Arc::new(crate::identity::identity()),
            owner_uid: None,
            store: Arc::new(neurust_store::Store::memory().expect("shared store")),
            buses: tokio::sync::Mutex::default(),
            runtimes: tokio::sync::Mutex::default(),
            runtime_gate: tokio::sync::RwLock::default(),
            revoked_workspaces: tokio::sync::Mutex::default(),
            workspace_configs: tokio::sync::Mutex::default(),
            credential_broker: tokio::sync::Mutex::default(),
            tasks: tokio::sync::RwLock::new(TaskSnapshot {
                generation: 0,
                config: crate::scheduled_tasks::TaskFile::default(),
                last_error: None,
            }),
        });
        let runtime = state
            .runtime(&workspace.path().to_string_lossy(), "terminal")
            .await
            .expect("workspace runtime");
        let session = runtime
            .manager
            .create(neurust::session::CreateOptions::default())
            .await
            .expect("session");

        let jobs = session_shell_jobs_in_daemon(
            &state,
            &workspace.path().to_string_lossy(),
            "terminal",
            &session.id,
        )
        .await
        .expect("session jobs");
        assert!(jobs.is_empty());
        assert!(
            session_shell_jobs_in_daemon(
                &state,
                &other_workspace.path().to_string_lossy(),
                "terminal",
                &session.id,
            )
            .await
            .is_err()
        );
    }

    #[test]
    fn task_status_lists_schedule_without_exposing_prompt_or_grants() {
        let definition = neurust_store::scheduled_tasks::Definition {
            id: "nightly".into(),
            enabled: true,
            config_json: serde_json::json!({
                "id": "nightly",
                "enabled": true,
                "workspace": "C:/work/project",
                "prompt": "private task prompt",
                "session": "new_per_run",
                "overlap": "skip",
                "timeout_seconds": 600,
                "sandbox": "strong",
                "schedule": {"cron": "0 9 * * 1-5", "timezone": "UTC"},
                "policy": {"default": "deny", "network_default": "deny"},
                "misfire": {"policy": "run_once", "grace_seconds": 300}
            })
            .to_string(),
            next_fire_utc: Some(1_800_000_000_000),
        };

        let rows = task_status_rows(&[definition]).expect("valid stored task");
        assert_eq!(rows[0]["id"], "nightly");
        assert_eq!(rows[0]["next_fire_utc_ms"], 1_800_000_000_000_i64);
        assert_eq!(rows[0]["cron"], "0 9 * * 1-5");
        assert!(rows[0].get("prompt").is_none());
        assert!(rows[0].get("policy").is_none());
    }

    #[test]
    fn task_generation_persists_exact_paths_and_runs_read_live_contents() {
        let workspace = tempfile::tempdir().expect("workspace");
        let file = tempfile::NamedTempFile::new().expect("instruction file");
        std::fs::write(file.path(), "initial task instructions").expect("write initial file");
        let path =
            canonical_workspace_path(&file.path().to_string_lossy()).expect("canonical path");
        let path_text = path.to_string_lossy().replace('\\', "/");
        let task = crate::scheduled_tasks::TaskDefinition {
            id: "daily".into(),
            enabled: true,
            workspace: workspace.path().to_string_lossy().into_owned(),
            prompt: "Summarize changes".into(),
            agent: None,
            model: None,
            session: crate::scheduled_tasks::SessionMode::NewPerRun,
            overlap: crate::scheduled_tasks::OverlapPolicy::Skip,
            timeout_seconds: 60,
            sandbox: crate::scheduled_tasks::SandboxProfile::Strong,
            schedule: crate::scheduled_tasks::Schedule {
                cron: "0 9 * * *".into(),
                timezone: "UTC".into(),
            },
            policy: crate::scheduled_tasks::TaskPolicy {
                default: crate::scheduled_tasks::DefaultPolicy::Deny,
                network_default: crate::scheduled_tasks::DefaultPolicy::Deny,
                allow_hardlink_writes: false,
                instruction_files: vec![path_text.clone()],
                sandbox_modes: Default::default(),
                tools: Vec::new(),
            },
            misfire: crate::scheduled_tasks::MisfirePolicy {
                policy: crate::scheduled_tasks::MisfireMode::RunOnce,
                grace_seconds: 60,
                overdue: crate::scheduled_tasks::SkipOverduePolicy::WithinGrace,
            },
        };
        let config = crate::scheduled_tasks::TaskFile { tasks: vec![task] };
        let definitions = task_definitions(&config, 0).expect("definitions have daemon access");
        let stored = stored_task_from_json(&definitions[0].config_json).expect("stored task");
        assert_eq!(stored.task.policy.instruction_files, vec![path_text]);
        assert!(stored.instruction_files.is_empty());

        std::fs::write(file.path(), "updated instructions are read at run time")
            .expect("update live file");
        let instructions = load_live_task_instructions(&stored.task).expect("read live file");
        assert_eq!(instructions[0].content, "updated instructions are read at run time");
    }

    #[test]
    fn live_task_instruction_read_fails_when_a_granted_path_disappears() {
        let workspace = tempfile::tempdir().expect("workspace");
        let instructions = tempfile::tempdir().expect("instructions");
        let file = instructions.path().join("rules.md");
        std::fs::write(&file, "Task rules from reload.").expect("write file");
        let canonical = canonical_workspace_path(&file.to_string_lossy()).expect("canonical file");
        let task = crate::scheduled_tasks::TaskDefinition {
            id: "daily".into(),
            enabled: true,
            workspace: workspace.path().to_string_lossy().into_owned(),
            prompt: "Summarize changes".into(),
            agent: None,
            model: None,
            session: crate::scheduled_tasks::SessionMode::NewPerRun,
            overlap: crate::scheduled_tasks::OverlapPolicy::Skip,
            timeout_seconds: 60,
            sandbox: crate::scheduled_tasks::SandboxProfile::Strong,
            schedule: crate::scheduled_tasks::Schedule {
                cron: "0 9 * * *".into(),
                timezone: "UTC".into(),
            },
            policy: crate::scheduled_tasks::TaskPolicy {
                default: crate::scheduled_tasks::DefaultPolicy::Deny,
                network_default: crate::scheduled_tasks::DefaultPolicy::Deny,
                allow_hardlink_writes: false,
                instruction_files: vec![canonical.to_string_lossy().replace('\\', "/")],
                sandbox_modes: Default::default(),
                tools: Vec::new(),
            },
            misfire: crate::scheduled_tasks::MisfirePolicy {
                policy: crate::scheduled_tasks::MisfireMode::RunOnce,
                grace_seconds: 60,
                overdue: crate::scheduled_tasks::SkipOverduePolicy::WithinGrace,
            },
        };
        std::fs::remove_file(&file).expect("remove granted file");
        assert!(load_live_task_instructions(&task).is_err());
    }

    #[test]
    fn task_run_status_rows_omit_session_and_policy_details() {
        let rows = task_run_status_rows(vec![neurust_store::scheduled_tasks::Run {
            id: "task_daily_g1_100".into(),
            task_id: "daily".into(),
            generation: 1,
            occurrence_utc: 100,
            state: neurust_store::scheduled_tasks::RunState::Failed,
            created_at: 101,
            session_id: Some("ses_private".into()),
            effective_policy_json: Some("secret grants".into()),
            error: Some("worker failed".into()),
        }]);

        assert_eq!(rows[0]["state"], "failed");
        assert_eq!(rows[0]["error"], "worker failed");
        assert!(rows[0].get("session_id").is_none());
        assert!(rows[0].get("effective_policy_json").is_none());
    }

    #[test]
    fn hardlink_override_warning_names_enabled_tasks() {
        let warning = hardlink_override_warning(&serde_json::json!(["nightly-review"]));

        assert_eq!(
            warning.as_deref(),
            Some(
                "warning: tasks [\"nightly-review\"] allow writes through workspace hard links; they may modify data reachable outside their workspace"
            )
        );
        assert!(hardlink_override_warning(&serde_json::json!([])).is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_peer_uid_must_match_the_socket_owner() {
        let (server, client) = tokio::net::UnixStream::pair().expect("socket pair");
        let server_peer = server.peer_cred().expect("server peer credentials");
        let client_peer = client.peer_cred().expect("client peer credentials");

        assert_eq!(server_peer.uid(), client_peer.uid());
        verify_unix_peer_uid(server_peer.uid(), client_peer.uid()).expect("matching uid accepted");
        assert!(
            verify_unix_peer_uid(server_peer.uid(), client_peer.uid().wrapping_add(1)).is_err()
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn user_restricted_pipe_accepts_the_current_user() {
        use tokio::net::windows::named_pipe::ClientOptions;

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock")
            .as_nanos();
        let name = format!(r"\\.\pipe\picogent-test-{}-{nonce}", std::process::id());
        let server = create_user_pipe(&name, true).expect("restricted pipe");
        assert!(
            create_user_pipe(&name, true).is_err(),
            "a second daemon cannot claim first-instance ownership"
        );
        let _concurrent_instance = create_user_pipe(&name, false)
            .expect("the owning daemon may create additional concurrent instances");
        let _client = ClientOptions::new().open(&name).expect("same-user pipe client");
        server.connect().await.expect("client connects");
    }

    #[tokio::test]
    async fn follower_replays_and_returns_the_last_durable_cursor() {
        use tokio::io::AsyncReadExt;

        let (client, mut server) = tokio::io::duplex(16 * 1024);
        let server_task = tokio::spawn(async move {
            let mut length = [0_u8; 4];
            server.read_exact(&mut length).await.unwrap();
            let length = u32::from_be_bytes(length) as usize;
            let mut request = vec![0; length];
            server.read_exact(&mut request).await.unwrap();
            let request: Request = serde_json::from_slice(&request).unwrap();
            assert_eq!(request.operation, "session.follow");
            assert_eq!(request.after, Some(5));

            for (status, data) in [
                ("attached", serde_json::json!({"cursor": 5})),
                ("replay_event", serde_json::json!({"seq": 7, "type": "first"})),
                ("live_event", serde_json::json!({"seq": 8, "type": "second"})),
            ] {
                write_frame(
                    &mut server,
                    &Response {
                        protocol: PROTOCOL_VERSION,
                        status: status.to_string(),
                        version: "test".to_string(),
                        pid: 1,
                        data,
                    },
                )
                .await
                .unwrap();
            }
        });

        let mut seen = Vec::new();
        let cursor = follow_on_stream(
            client,
            std::path::Path::new("."),
            "terminal",
            "ses_test",
            5,
            |status, data| {
                seen.push((status.to_string(), data.clone()));
                status != "live_event"
            },
        )
        .await
        .unwrap();
        server_task.await.unwrap();

        assert_eq!(cursor, 8);
        assert_eq!(seen.len(), 3);
        assert_eq!(seen[1].1["seq"], 7);
        assert_eq!(seen[2].1["seq"], 8);
    }

    #[tokio::test]
    async fn every_attached_follower_sees_and_can_answer_the_pending_question() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        let state = Arc::new(DaemonState {
            identity: Arc::new(crate::identity::identity()),
            owner_uid: None,
            store: Arc::new(neurust_store::Store::memory().expect("shared store")),
            buses: tokio::sync::Mutex::default(),
            runtimes: tokio::sync::Mutex::default(),
            runtime_gate: tokio::sync::RwLock::default(),
            revoked_workspaces: tokio::sync::Mutex::default(),
            workspace_configs: tokio::sync::Mutex::default(),
            credential_broker: tokio::sync::Mutex::default(),
            tasks: tokio::sync::RwLock::new(TaskSnapshot {
                generation: 0,
                config: crate::scheduled_tasks::TaskFile::default(),
                last_error: None,
            }),
        });
        let workspace_path = workspace.path().to_string_lossy().into_owned();
        let runtime = state.runtime(&workspace_path, "terminal").await.expect("workspace runtime");
        let session = runtime
            .manager
            .create(neurust::session::CreateOptions::default())
            .await
            .expect("session");
        let interaction = runtime.manager.interaction.clone();
        interaction.set_answerable(true);
        let asker = {
            let interaction = interaction.clone();
            let session_id = session.id.clone();
            tokio::spawn(async move {
                interaction
                    .ask(
                        neurust::interaction::Asked {
                            id: "question_shared".into(),
                            session_id,
                            call_id: "call_shared".into(),
                            message_id: "message_shared".into(),
                            questions: vec![neurust::interaction::Prompt {
                                question: "Choose a deployment target".into(),
                                header: None,
                                options: Vec::new(),
                                multiple: false,
                            }],
                            metadata: None,
                        },
                        None,
                    )
                    .await
            })
        };
        for _ in 0..50 {
            if !interaction.list().await.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(interaction.list().await.len(), 1, "question should be pending");

        let mut followers = Vec::new();
        for _ in 0..2 {
            let (mut client, server) = tokio::io::duplex(64 * 1024);
            let request = Request {
                protocol: PROTOCOL_VERSION,
                operation: "session.follow".into(),
                workspace: Some(workspace_path.clone()),
                mode: Some("terminal".into()),
                limit: None,
                session: Some(session.id.clone()),
                after: Some(0),
                data: serde_json::Value::Null,
                client_config: None,
                client_configs: Vec::new(),
            };
            let follower =
                tokio::spawn(handle_follow_connection(server, request, Arc::clone(&state)));
            let attached = read_response(&mut client).await;
            assert_eq!(attached.status, "attached");
            assert!(
                attached.data["questions"]
                    .as_array()
                    .expect("attached question list")
                    .iter()
                    .any(|question| question["id"] == "question_shared")
            );
            followers.push(follower);
        }
        for follower in followers {
            follower.abort();
        }

        let (first, second) = tokio::join!(
            interaction_answer(
                &state,
                &workspace_path,
                serde_json::json!({
                    "id": "question_shared",
                    "outcome": { "kind": "answered", "answers": ["first UI"] }
                }),
            ),
            interaction_answer(
                &state,
                &workspace_path,
                serde_json::json!({
                    "id": "question_shared",
                    "outcome": { "kind": "answered", "answers": ["second UI"] }
                }),
            ),
        );
        let first = first.expect("first UI answer");
        let second = second.expect("second UI answer");
        assert_ne!(first, second, "exactly one UI answer is accepted");
        let winning_answer = if first { "first UI" } else { "second UI" };
        assert_eq!(
            asker.await.expect("waiting question"),
            neurust::interaction::Outcome::Answered(vec![winning_answer.into()]),
        );
    }

    #[test]
    fn request_frames_preserve_interaction_payloads() {
        let payload = serde_json::json!({
            "id": "question-1",
            "outcome": InteractionAnswer::Answered { answers: vec!["yes".to_string()] },
        });
        let bytes = encode_request(Request {
            protocol: PROTOCOL_VERSION,
            operation: "interaction.answer".into(),
            workspace: Some("/workspace".into()),
            mode: None,
            limit: None,
            session: None,
            after: None,
            data: payload.clone(),
            client_config: None,
            client_configs: Vec::new(),
        })
        .unwrap();
        let request: Request = serde_json::from_slice(&bytes).unwrap();

        assert_eq!(request.operation, "interaction.answer");
        assert_eq!(request.workspace.as_deref(), Some("/workspace"));
        assert_eq!(request.data, payload);
    }

    #[test]
    fn requests_cannot_supply_an_os_principal() {
        let request = serde_json::json!({
            "protocol": PROTOCOL_VERSION,
            "operation": "health",
            "uid": 0,
            "user_id": 0,
            "home": "/root"
        });
        assert!(serde_json::from_value::<Request>(request).is_err());
    }

    #[test]
    fn interaction_answers_reject_unrecognized_outcomes() {
        let result = serde_json::from_value::<InteractionAnswer>(serde_json::json!({
            "kind": "unanswered",
            "reason": "no UI attached",
        }));

        assert!(result.is_err());
    }

    #[test]
    fn session_mutations_reject_ids_from_another_workspace() {
        let session = neurust_store::Session {
            id: "ses_other".to_string(),
            parent_id: None,
            forked_from: None,
            project_id: "project_other".to_string(),
            title: None,
            agent_id: None,
            model_ref: None,
            permission_mode: neurust::permission::Mode::DenyAll,
            policy_generation: 0,
            pinned: false,
            created_at: 0,
            updated_at: 0,
            archived_at: None,
            tokens: neurust_store::TokenUsage::default(),
            cost: 0.0,
        };

        let result = project_session(Some(session), "project_current", "ses_other");

        assert!(result.is_err());
    }

    #[test]
    fn daemon_task_snapshot_uses_only_the_activated_generation() {
        let definition = neurust_store::scheduled_tasks::Definition {
            id: "approved".to_string(),
            enabled: false,
            config_json: serde_json::json!({
                "id": "approved",
                "enabled": false,
                "workspace": "/tmp/workspace",
                "prompt": "summarize",
                "agent": null,
                "model": null,
                "session": "new_per_run",
                "overlap": "skip",
                "timeout_seconds": 1800,
                "sandbox": "strong",
                "schedule": { "cron": "0 9 * * 1-5", "timezone": "UTC" },
                "policy": { "default": "deny", "network_default": "deny", "tools": [] },
                "misfire": { "policy": "run_once", "grace_seconds": 3600 }
            })
            .to_string(),
            next_fire_utc: None,
        };

        let snapshot = task_snapshot_from_generation(7, vec![definition]);

        assert_eq!(snapshot.generation, 7);
        assert_eq!(snapshot.config.tasks.len(), 1);
        assert_eq!(snapshot.config.tasks[0].id, "approved");
        assert!(snapshot.last_error.is_none());
    }

    #[test]
    fn task_configuration_comparison_ignores_the_schedule_cursor() {
        let active = neurust_store::scheduled_tasks::Definition {
            id: "daily".to_string(),
            enabled: true,
            config_json: "{\"id\":\"daily\"}".to_string(),
            next_fire_utc: Some(10),
        };
        let candidate = neurust_store::scheduled_tasks::Definition {
            next_fire_utc: Some(20),
            ..active.clone()
        };

        assert!(same_task_configuration(&[active], &[candidate]));
    }

    #[test]
    fn invalid_stored_task_generation_disables_restored_tasks() {
        let definition = neurust_store::scheduled_tasks::Definition {
            id: "corrupt".to_string(),
            enabled: true,
            config_json: "not json".to_string(),
            next_fire_utc: Some(10),
        };

        let snapshot = task_snapshot_from_generation(3, vec![definition]);

        assert_eq!(snapshot.generation, 3);
        assert!(snapshot.config.tasks.is_empty());
        assert!(snapshot.last_error.as_deref().unwrap().contains("stored task"));
    }

    #[test]
    fn session_mutation_inputs_round_trip_over_the_wire() {
        let create = CreateSessionRequest {
            title: Some("Review".to_string()),
            agent: Some("build".to_string()),
            model: Some("provider/model".to_string()),
            parent_id: None,
            forked_from: None,
            permission_mode: Some(neurust::permission::Mode::Prompt),
        };
        let create =
            serde_json::from_value::<CreateSessionRequest>(serde_json::to_value(create).unwrap())
                .unwrap();
        assert_eq!(create.title.as_deref(), Some("Review"));
        assert_eq!(create.agent.as_deref(), Some("build"));
        assert_eq!(create.permission_mode, Some(neurust::permission::Mode::Prompt));

        let prompt = SessionPromptRequest {
            input: neurust::session::PromptInput::new("inspect the changes"),
            queue: true,
        };
        let prompt =
            serde_json::from_value::<SessionPromptRequest>(serde_json::to_value(prompt).unwrap())
                .unwrap();
        assert_eq!(prompt.input.text, "inspect the changes");
        assert!(prompt.queue);

        let bytes = encode_request(Request {
            protocol: PROTOCOL_VERSION,
            operation: "session.mutate".into(),
            workspace: Some("/workspace".into()),
            mode: Some("terminal".into()),
            limit: None,
            session: Some("ses_1".into()),
            after: None,
            data: serde_json::json!({"action": "rename", "value": {"title": "Review"}}),
            client_config: None,
            client_configs: Vec::new(),
        })
        .unwrap();
        let request: Request = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(request.operation, "session.mutate");
        assert_eq!(request.session.as_deref(), Some("ses_1"));
        assert_eq!(request.data["action"], "rename");
        assert_eq!(request.data["value"]["title"], "Review");
    }
}

#[cfg(unix)]
pub async fn status() -> Result<(), String> {
    let response = probe().await?;
    print_capability_notice(&response);
    print_status(response);
    Ok(())
}

/// Builds a read-only diagnostic report for one workspace.
pub async fn doctor_report(workspace: &std::path::Path) -> serde_json::Value {
    let mut checks = Vec::new();
    let canonical_workspace = match std::fs::canonicalize(workspace) {
        Ok(path) if path.is_dir() => {
            checks.push(serde_json::json!({
                "name": "workspace",
                "status": "ok",
                "detail": path.display().to_string(),
            }));
            Some(path)
        }
        Ok(path) => {
            checks.push(serde_json::json!({
                "name": "workspace",
                "status": "error",
                "detail": format!("{} is not a directory", path.display()),
            }));
            None
        }
        Err(error) => {
            checks.push(serde_json::json!({
                "name": "workspace",
                "status": "error",
                "detail": format!("cannot resolve workspace: {error}"),
            }));
            None
        }
    };

    if let Some(workspace) = canonical_workspace.as_deref() {
        match crate::config_model::ConfigWalk::load_client(&crate::identity::identity(), workspace)
        {
            Ok(config) => checks.push(serde_json::json!({
                "name": "config",
                "status": "ok",
                "detail": format!(
                    "{} config layers; credential backend: {:?}",
                    config.layers.len(), config.credential_backend
                ),
            })),
            Err(error) => checks.push(serde_json::json!({
                "name": "config",
                "status": "error",
                "detail": error,
            })),
        }
    }

    match probe().await {
        Ok(response) if response.status == "ok" => {
            checks.push(serde_json::json!({
                "name": "daemon",
                "status": "ok",
                "detail": format!("{} daemon reachable (pid {})", if response.data["system_service"].as_bool() == Some(true) { "system" } else { "per-user" }, response.pid),
            }));
            if response.data["worker_sandbox_available"].as_bool() == Some(true) {
                checks.push(serde_json::json!({
                    "name": "worker_sandbox",
                    "status": "ok",
                    "detail": "verified worker sandbox is available",
                }));
            } else {
                checks.push(serde_json::json!({
                    "name": "worker_sandbox",
                    "status": "warning",
                    "detail": response.data["worker_sandbox_warning"]
                        .as_str()
                        .unwrap_or("verified worker sandbox is unavailable"),
                }));
            }
        }
        Ok(response) => checks.push(serde_json::json!({
            "name": "daemon",
            "status": "error",
            "detail": format!("daemon returned status `{}`", response.status),
        })),
        Err(error) => checks.push(serde_json::json!({
            "name": "daemon",
            "status": "error",
            "detail": error,
        })),
    }

    let ok = checks.iter().all(|check| check["status"] != "error");
    serde_json::json!({ "ok": ok, "checks": checks })
}

#[cfg(unix)]
pub async fn stop() -> Result<(), String> {
    let response =
        request("shutdown", None, None, None, None, None, serde_json::Value::Null).await?;
    if response.protocol != PROTOCOL_VERSION || response.status != "stopping" {
        return Err(format!("daemon refused shutdown (status {})", response.status));
    }
    println!("picogent daemon is stopping (pid {})", response.pid);
    Ok(())
}

#[cfg(unix)]
async fn probe() -> Result<Response, String> {
    request("health", None, None, None, None, None, serde_json::Value::Null).await
}

#[cfg(unix)]
async fn request(
    operation: &str,
    workspace: Option<&str>,
    mode: Option<&str>,
    limit: Option<usize>,
    session: Option<&str>,
    after: Option<i64>,
    data: serde_json::Value,
) -> Result<Response, String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixStream;

    let system_path = crate::paths::system_socket_path();
    let mut stream = match UnixStream::connect(&system_path).await {
        Ok(stream) => stream,
        Err(_) => {
            let path = socket_path();
            UnixStream::connect(&path).await.map_err(|err| {
                format!("picogent daemon is not available at {}: {err}", path.display())
            })?
        }
    };
    let client_config = match workspace {
        Some(workspace) if !matches!(operation, "workspace.revoke" | "workspace.restore") => {
            Some(crate::config_model::ConfigWalk::client_snapshot(
                &crate::identity::identity(),
                std::path::Path::new(workspace),
            )?)
        }
        _ => None,
    };
    let client_configs = client_workspace_configs(operation, &data)?;
    let bytes = encode_request(Request {
        protocol: PROTOCOL_VERSION,
        operation: operation.to_string(),
        workspace: workspace.map(str::to_string),
        mode: mode.map(str::to_string),
        limit,
        session: session.map(str::to_string),
        after,
        data,
        client_config,
        client_configs,
    })?;
    stream.write_all(&(bytes.len() as u32).to_be_bytes()).await.map_err(|err| err.to_string())?;
    stream.write_all(&bytes).await.map_err(|err| err.to_string())?;
    let mut length = [0_u8; 4];
    stream.read_exact(&mut length).await.map_err(|err| err.to_string())?;
    let length = u32::from_be_bytes(length) as usize;
    if length == 0 || length > MAX_RESPONSE_BYTES {
        return Err(format!("invalid daemon response frame size {length}"));
    }
    let mut bytes = vec![0; length];
    stream.read_exact(&mut bytes).await.map_err(|err| err.to_string())?;
    let response: Response = serde_json::from_slice(&bytes).map_err(|err| err.to_string())?;
    if response.protocol != PROTOCOL_VERSION {
        return Err(format!("daemon protocol mismatch (server protocol {})", response.protocol));
    }
    Ok(response)
}

fn encode_request(request: Request) -> Result<Vec<u8>, String> {
    let bytes = serde_json::to_vec(&request).map_err(|err| err.to_string())?;
    if bytes.len() > MAX_REQUEST_BYTES {
        return Err(format!("daemon request exceeds the {} byte limit", MAX_REQUEST_BYTES));
    }
    Ok(bytes)
}

fn client_workspace_configs(
    operation: &str,
    data: &serde_json::Value,
) -> Result<Vec<ClientWorkspaceConfig>, String> {
    if !matches!(operation, "schedule.reload" | "schedule.status") {
        return Ok(Vec::new());
    }
    let source = data
        .get("source")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "schedule reload requires a client tasks.toml snapshot".to_owned())?;
    let tasks = crate::scheduled_tasks::from_source("tasks.toml".into(), source)?.config;
    let mut workspaces = std::collections::BTreeSet::new();
    for task in tasks.tasks.iter().filter(|task| task.enabled) {
        workspaces.insert(task.workspace.clone());
    }
    workspaces
        .into_iter()
        .map(|workspace| {
            let snapshot = crate::config_model::ConfigWalk::client_snapshot(
                &crate::identity::identity(),
                std::path::Path::new(&workspace),
            )?;
            Ok(ClientWorkspaceConfig { workspace, snapshot })
        })
        .collect()
}

#[cfg(windows)]
fn pipe_name() -> String {
    use std::hash::{Hash, Hasher};

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    crate::paths::state_dir().hash(&mut hasher);
    format!(r"\\.\pipe\picogent-{:016x}", hasher.finish())
}

#[cfg(windows)]
pub async fn serve_owned(exit_on_stdin_close: bool) -> Result<(), String> {
    let name = pipe_name();
    let state = Arc::new(DaemonState::new()?);
    let mut server = create_user_pipe(&name, true)?;
    tracing::info!(pipe = %name, "daemon listening");
    let (shutdown, mut stopped) = tokio::sync::watch::channel(false);
    let global_slots =
        Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_TASK_RUNS_PER_USER_DAEMON));
    let scheduler =
        tokio::spawn(scheduler_loop(Arc::clone(&state), shutdown.subscribe(), global_slots));
    if exit_on_stdin_close {
        watch_owner_pipe(shutdown.clone())?;
    }
    loop {
        tokio::select! {
            changed = stopped.changed() => {
                if changed.is_err() || *stopped.borrow() {
                    break;
                }
            }
            connected = server.connect() => {
                connected.map_err(|err| format!("daemon pipe accept failed: {err}"))?;
                let shutdown = shutdown.clone();
                let state = Arc::clone(&state);
                let connected = server;
                tokio::spawn(async move {
                    if let Err(err) = handle_connection(connected, shutdown, state, true, None).await {
                        tracing::debug!(error = %err, "daemon client disconnected with an error");
                    }
                });
                server = create_user_pipe(&name, false)?;
            }
        }
    }
    if let Err(error) = scheduler.await {
        tracing::warn!(target: "picogent::scheduler", %error, "scheduler task did not stop cleanly");
    }
    state.shutdown_workspaces().await;
    Ok(())
}

#[cfg(windows)]
fn create_user_pipe(
    name: &str,
    first_instance: bool,
) -> Result<tokio::net::windows::named_pipe::NamedPipeServer, String> {
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::ptr::{self, NonNull};
    use tokio::net::windows::named_pipe::ServerOptions;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;

    struct SecurityDescriptor(NonNull<c_void>);

    impl Drop for SecurityDescriptor {
        fn drop(&mut self) {
            // SAFETY: ConvertStringSecurityDescriptorToSecurityDescriptorW allocated this
            // descriptor with LocalAlloc, and this owner frees it exactly once after pipe
            // creation has synchronously consumed the SECURITY_ATTRIBUTES pointer.
            unsafe { LocalFree(self.0.as_ptr()) };
        }
    }

    // A protected DACL granting generic access only to the pipe object's owner.
    // The pipe owner is the daemon's token owner, so other OS users have no ACE.
    let sddl: Vec<u16> = "D:P(A;;GA;;;OW)\0".encode_utf16().collect();
    let mut descriptor_ptr = ptr::null_mut();
    // SAFETY: `sddl` is NUL-terminated and remains alive for the call; the API
    // writes an allocated security descriptor pointer to `descriptor_ptr`.
    let converted = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor_ptr,
            ptr::null_mut(),
        )
    };
    if converted == 0 {
        return Err(format!(
            "cannot build daemon pipe security descriptor: {}",
            std::io::Error::last_os_error()
        ));
    }
    let descriptor = NonNull::new(descriptor_ptr)
        .map(SecurityDescriptor)
        .ok_or_else(|| "Windows returned an empty daemon pipe security descriptor".to_string())?;
    let mut attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0.as_ptr(),
        bInheritHandle: 0,
    };
    let mut options = ServerOptions::new();
    options.first_pipe_instance(first_instance).reject_remote_clients(true);
    // SAFETY: `attributes` and its descriptor remain valid through the synchronous
    // CreateNamedPipe call made by Tokio; neither pointer escapes this function.
    unsafe {
        options
            .create_with_security_attributes_raw(
                name,
                (&mut attributes as *mut SECURITY_ATTRIBUTES).cast(),
            )
            .map_err(|err| format!("cannot create user-restricted daemon pipe: {err}"))
    }
}

#[cfg(windows)]
pub async fn status() -> Result<(), String> {
    let response = probe().await?;
    print_capability_notice(&response);
    print_status(response);
    Ok(())
}

#[cfg(windows)]
pub async fn stop() -> Result<(), String> {
    let response =
        request("shutdown", None, None, None, None, None, serde_json::Value::Null).await?;
    if response.protocol != PROTOCOL_VERSION || response.status != "stopping" {
        return Err(format!("daemon refused shutdown (status {})", response.status));
    }
    println!("picogent daemon is stopping (pid {})", response.pid);
    Ok(())
}

#[cfg(windows)]
async fn probe() -> Result<Response, String> {
    request("health", None, None, None, None, None, serde_json::Value::Null).await
}

#[cfg(windows)]
async fn request(
    operation: &str,
    workspace: Option<&str>,
    mode: Option<&str>,
    limit: Option<usize>,
    session: Option<&str>,
    after: Option<i64>,
    data: serde_json::Value,
) -> Result<Response, String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::windows::named_pipe::ClientOptions;

    let name = pipe_name();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut stream = loop {
        match ClientOptions::new().open(&name) {
            Ok(stream) => break stream,
            Err(error)
                if error.raw_os_error() == Some(231) && tokio::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            Err(error) => {
                return Err(format!("picogent daemon is not available at {name}: {error}"));
            }
        }
    };
    let client_config = match workspace {
        Some(workspace) if !matches!(operation, "workspace.revoke" | "workspace.restore") => {
            Some(crate::config_model::ConfigWalk::client_snapshot(
                &crate::identity::identity(),
                std::path::Path::new(workspace),
            )?)
        }
        _ => None,
    };
    let client_configs = client_workspace_configs(operation, &data)?;
    let bytes = encode_request(Request {
        protocol: PROTOCOL_VERSION,
        operation: operation.to_string(),
        workspace: workspace.map(str::to_string),
        mode: mode.map(str::to_string),
        limit,
        session: session.map(str::to_string),
        after,
        data,
        client_config,
        client_configs,
    })?;
    stream.write_all(&(bytes.len() as u32).to_be_bytes()).await.map_err(|err| err.to_string())?;
    stream.write_all(&bytes).await.map_err(|err| err.to_string())?;
    let mut length = [0_u8; 4];
    stream.read_exact(&mut length).await.map_err(|err| err.to_string())?;
    let length = u32::from_be_bytes(length) as usize;
    if length == 0 || length > MAX_RESPONSE_BYTES {
        return Err(format!("invalid daemon response frame size {length}"));
    }
    let mut bytes = vec![0; length];
    stream.read_exact(&mut bytes).await.map_err(|err| err.to_string())?;
    let response: Response = serde_json::from_slice(&bytes).map_err(|err| err.to_string())?;
    if response.protocol != PROTOCOL_VERSION {
        return Err(format!("daemon protocol mismatch (server protocol {})", response.protocol));
    }
    Ok(response)
}

fn print_capability_notice(response: &Response) {
    #[cfg(any(target_os = "freebsd", target_os = "openbsd"))]
    if response.data.get("worker_sandbox_available").and_then(serde_json::Value::as_bool)
        != Some(true)
    {
        let system_service = response
            .data
            .get("system_service")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        #[cfg(target_os = "freebsd")]
        let platform_profile = "FreeBSD Capsicum";
        #[cfg(target_os = "openbsd")]
        let platform_profile = "OpenBSD pledge/unveil";
        if system_service {
            eprintln!(
                "warning: the system daemon is active, but this Picogent build has no verified {platform_profile} worker backend; tools and scheduled tasks requiring OS sandboxing are unavailable"
            );
        } else {
            eprintln!(
                "warning: using the per-user daemon; this Picogent build has no verified {platform_profile} worker backend, so tools and scheduled tasks requiring OS sandboxing are unavailable"
            );
        }
    }
    #[cfg(any(target_os = "freebsd", target_os = "openbsd"))]
    if let Some(warning) =
        response.data.get("worker_sandbox_warning").and_then(serde_json::Value::as_str)
    {
        eprintln!("warning: {warning}");
    }
    #[cfg(not(any(target_os = "freebsd", target_os = "openbsd")))]
    let _ = response;
    #[cfg(windows)]
    if let Some(warning) =
        response.data.get("worker_sandbox_warning").and_then(serde_json::Value::as_str)
    {
        eprintln!("warning: {warning}");
    }
}

fn worker_sandbox_warning() -> Option<&'static str> {
    #[cfg(target_os = "freebsd")]
    {
        Some(
            "FreeBSD is using the limited Capsicum-only profile: read, glob, grep, write, edit, and patch workers are confined to one workspace capability; hard-link writes require approval. Scheduled runs are limited to those filesystem tools. Worker-created network sockets are not blocked, brokered egress is unavailable, and per-worker PID ceilings are unavailable.",
        )
    }
    #[cfg(target_os = "openbsd")]
    {
        Some(
            "OpenBSD pledge/unveil supports workspace-only read, glob, grep, write, edit, and patch workers, including scheduled filesystem-only tasks. Hard-linked writes require approval. Network and process creation are blocked; memory is bounded with per-process RLIMIT_DATA and RLIMIT_STACK. Other worker types fail closed.",
        )
    }
    #[cfg(not(any(target_os = "freebsd", target_os = "openbsd")))]
    {
        #[cfg(windows)]
        {
            Some(
                "Windows uses brokered WorkspaceFs for built-in file tools. Interactive shell uses a degraded AppContainer profile with pre-granted workspace ACLs: shell can read or change workspace secrets, and workspace path restrictions are not enforced by the broker. This profile can also access other resources whose ACL grants ALL APPLICATION PACKAGES. PowerShell may not honor the workspace as its relative location; use absolute workspace paths. Shell networking and background jobs are unavailable. Register the AppContainer profile and grant its SID only the intended workspace access.",
            )
        }
        #[cfg(not(windows))]
        {
            None
        }
    }
}

fn print_status(response: Response) {
    println!("picogent daemon {} is running (pid {})", response.version, response.pid);
}

#[cfg(any(unix, windows))]
pub async fn workspace_reload(workspace: &std::path::Path) -> Result<serde_json::Value, String> {
    let response = request(
        "workspace.reload",
        Some(&workspace.to_string_lossy()),
        Some("terminal"),
        None,
        None,
        None,
        serde_json::Value::Null,
    )
    .await?;
    if response.status != "ok" {
        return Err(response
            .data
            .get("error")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("daemon rejected workspace.reload: {}", response.status)));
    }
    Ok(response.data)
}

#[cfg(any(unix, windows))]
pub async fn workspace_config_snapshot(
    workspace: &std::path::Path,
) -> Result<crate::config_model::ConfigSnapshot, String> {
    let response = request(
        "workspace.config.snapshot",
        Some(&workspace.to_string_lossy()),
        Some("terminal"),
        None,
        None,
        None,
        serde_json::Value::Null,
    )
    .await?;
    if response.status != "ok" {
        return Err(response
            .data
            .get("error")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| {
                format!("daemon rejected workspace.config.snapshot: {}", response.status)
            }));
    }
    serde_json::from_value(response.data).map_err(|error| error.to_string())
}

/// Returns the validated effective Picogent prompt overlays for a workspace.
pub async fn workspace_prompt_layers(
    workspace: &std::path::Path,
) -> Result<serde_json::Value, String> {
    let response = request(
        "workspace.prompt_layers",
        Some(&workspace.to_string_lossy()),
        Some("terminal"),
        None,
        None,
        None,
        serde_json::Value::Null,
    )
    .await?;
    successful_data(response, "workspace.prompt_layers")
}

#[cfg(any(unix, windows))]
pub async fn workspace_config_set(
    workspace: &std::path::Path,
    area: crate::config_model::ConfigArea,
    key: &str,
    value: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let mut walk =
        crate::config_model::ConfigWalk::load_client(&crate::identity::identity(), workspace)?;
    if let Some(provider_id) = key.strip_prefix("provider.") {
        if provider_id.is_empty() || provider_id.contains('.') {
            return Err("provider config update requires a provider id".into());
        }
        walk.set_provider(area, provider_id, value).map_err(|error| error.to_string())?;
    } else {
        walk.set(area, key, value).map_err(|error| error.to_string())?;
    }
    activate_client_config(workspace).await
}

#[cfg(any(unix, windows))]
pub async fn workspace_config_restore(
    workspace: &std::path::Path,
    area: crate::config_model::ConfigArea,
    key: &str,
    value: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    let identity = crate::identity::identity();
    let mut walk = crate::config_model::ConfigWalk::load_client(&identity, workspace)?;
    if let Some(value) = value {
        walk.set(area, key, value).map_err(|error| error.to_string())?;
    } else {
        walk.remove(area, key).map_err(|error| error.to_string())?;
    }
    activate_client_config(workspace).await
}

#[cfg(any(unix, windows))]
pub async fn workspace_config_set_many(
    workspace: &std::path::Path,
    area: crate::config_model::ConfigArea,
    updates: Vec<(String, serde_json::Value)>,
) -> Result<serde_json::Value, String> {
    let mut walk =
        crate::config_model::ConfigWalk::load_client(&crate::identity::identity(), workspace)?;
    walk.set_many(area, &updates).map_err(|error| error.to_string())?;
    activate_client_config(workspace).await
}

/// Explicitly enables or disables a server already present in the active MCP config.
/// The client applies both the `enabled` and legacy `disabled` flags, then asks
/// the daemon to activate the resulting workspace snapshot.
pub async fn workspace_mcp_set_enabled(
    workspace: &std::path::Path,
    server: &str,
    area: crate::config_model::ConfigArea,
    enabled: bool,
) -> Result<serde_json::Value, String> {
    let status = workspace_mcp_status(workspace).await?;
    let configured = status["configured_servers"]
        .as_array()
        .ok_or_else(|| "daemon returned invalid configured MCP server status".to_string())?;
    if !configured.iter().any(|entry| entry["name"].as_str() == Some(server)) {
        return Err(format!("MCP server `{server}` is not present in the active config"));
    }
    let updates = crate::config_model::mcp_server_enabled_updates(server, enabled)?;
    let activation = workspace_config_set_many(workspace, area, updates).await?;
    Ok(serde_json::json!({
        "server": server,
        "enabled": enabled,
        "activation": activation,
    }))
}

/// Adds a local stdio MCP entry in the disabled state. Config remains client-owned;
/// this validates the current merged config and activates it through the client RPC.
pub async fn workspace_mcp_add_stdio(
    workspace: &std::path::Path,
    server: &str,
    command: &[String],
    cwd: Option<&str>,
    area: crate::config_model::ConfigArea,
) -> Result<serde_json::Value, String> {
    crate::config_model::mcp_server_enabled_updates(server, false)?;
    let config =
        crate::config_model::ConfigWalk::load_client(&crate::identity::identity(), workspace)?;
    if config.structured.mcp.contains_key(server) {
        return Err(format!("MCP server `{server}` is already configured"));
    }
    let cwd = cwd.map(|cwd| crate::config_model::validate_mcp_cwd(workspace, cwd)).transpose()?;
    let value = crate::config_model::mcp_stdio_server_config(command, cwd.as_deref())?;
    workspace_config_set(workspace, area, &format!("mcp.{server}"), value).await
}

/// Adds a remote HTTP MCP entry in the disabled state and activates its saved
/// client-owned configuration snapshot.
pub async fn workspace_mcp_add_http(
    workspace: &std::path::Path,
    server: &str,
    endpoint: &str,
    client_metadata_url: Option<&str>,
    area: crate::config_model::ConfigArea,
) -> Result<serde_json::Value, String> {
    crate::config_model::mcp_server_enabled_updates(server, false)?;
    let config =
        crate::config_model::ConfigWalk::load_client(&crate::identity::identity(), workspace)?;
    if config.structured.mcp.contains_key(server) {
        return Err(format!("MCP server `{server}` is already configured"));
    }
    let value = crate::config_model::mcp_http_server_config_with_client_metadata(
        endpoint,
        client_metadata_url,
    )?;
    workspace_config_set(workspace, area, &format!("mcp.{server}"), value).await
}

/// Removes a configured MCP server and activates the new workspace snapshot.
pub async fn workspace_mcp_remove(
    workspace: &std::path::Path,
    server: &str,
    area: crate::config_model::ConfigArea,
) -> Result<serde_json::Value, String> {
    crate::config_model::mcp_server_enabled_updates(server, false)?;
    let status = workspace_mcp_status(workspace).await?;
    let configured = status["configured_servers"]
        .as_array()
        .ok_or_else(|| "daemon returned invalid configured MCP server status".to_string())?;
    if !configured.iter().any(|entry| entry["name"].as_str() == Some(server)) {
        return Err(format!("MCP server `{server}` is not present in the active config"));
    }
    workspace_config_remove(workspace, area, &format!("mcp.{server}")).await
}

/// Replaces or clears a configured MCP tool's daemon-brokered destinations.
pub async fn workspace_mcp_tool_egress_set(
    workspace: &std::path::Path,
    server: &str,
    tool: &str,
    destinations: Option<&[neurust::tool::NetworkDestination]>,
    area: crate::config_model::ConfigArea,
) -> Result<serde_json::Value, String> {
    let config =
        crate::config_model::ConfigWalk::load_client(&crate::identity::identity(), workspace)?;
    let server_config = config
        .structured
        .mcp
        .get(server)
        .ok_or_else(|| format!("MCP server `{server}` is not configured"))?;
    let target = config.target_for(area);
    let current_egress: std::collections::HashMap<String, Vec<neurust::tool::NetworkDestination>> =
        config
            .layers
            .iter()
            .find(|layer| layer.path == target)
            .and_then(|layer| layer.values.get("mcp"))
            .and_then(|servers| servers.get(server))
            .and_then(|server| server.get("tool_egress"))
            .cloned()
            .map(toml::Value::try_into)
            .transpose()
            .map_err(|error| format!("invalid MCP egress config: {error}"))?
            .unwrap_or_default();
    let (key, value) = crate::config_model::mcp_tool_egress_update(
        server_config,
        &current_egress,
        server,
        tool,
        destinations,
    )?;
    workspace_config_set(workspace, area, &key, value).await
}

async fn activate_client_config(workspace: &std::path::Path) -> Result<serde_json::Value, String> {
    let response = request(
        "workspace.config.activate",
        Some(&workspace.to_string_lossy()),
        Some("terminal"),
        None,
        None,
        None,
        serde_json::Value::Null,
    )
    .await?;
    successful_data(response, "workspace.config.activate")
}

#[cfg(any(unix, windows))]
pub async fn workspace_config_reload(
    workspace: &std::path::Path,
) -> Result<serde_json::Value, String> {
    activate_client_config(workspace).await
}

#[cfg(any(unix, windows))]
pub async fn provider_secrets_set(
    workspace: &std::path::Path,
    area: crate::config_model::ConfigArea,
    provider: &str,
    secrets: &[(String, String)],
) -> Result<serde_json::Value, String> {
    let identity = crate::identity::identity();
    let mut walk = crate::config_model::ConfigWalk::load_client(&identity, workspace)?;
    if walk.credential_backend == crate::credential_store::Backend::Config {
        for (field, value) in secrets {
            walk.set_provider_secret(area, provider, field, value)
                .map_err(|error| error.to_string())?;
        }
        return activate_client_config(workspace).await;
    }

    let response = request(
        "provider.secrets.set",
        Some(&workspace.to_string_lossy()),
        Some("terminal"),
        None,
        None,
        None,
        serde_json::json!({
            "area": area,
            "provider": provider,
            "secrets": secrets.iter().map(|(field, value)| serde_json::json!({
                "field": field,
                "value": value,
            })).collect::<Vec<_>>(),
        }),
    )
    .await?;
    if response.status != "ok" {
        return Err(response
            .data
            .get("error")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| {
                format!("daemon rejected provider.secrets.set: {}", response.status)
            }));
    }
    // Store an empty marker only after the helper confirms the keyring write.
    // The marker preserves field/source identity in future redacted snapshots.
    for (field, _) in secrets {
        walk.set_provider_secret(area, provider, field, "").map_err(|error| error.to_string())?;
    }
    activate_client_config(workspace).await
}

#[cfg(any(unix, windows))]
pub async fn credential_backend_status() -> Result<(), String> {
    let backend =
        crate::credential_store::backend(&crate::identity::identity().paths().config_dir)?;
    let response = request(
        "credentials.backend.status",
        None,
        None,
        None,
        None,
        None,
        serde_json::json!({"backend": backend}),
    )
    .await?;
    if response.status != "ok" {
        return Err(response
            .data
            .get("error")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| {
                format!("daemon rejected credentials status: {}", response.status)
            }));
    }
    println!(
        "provider credential backend: {}",
        response.data["backend"].as_str().unwrap_or("unknown")
    );
    Ok(())
}

#[cfg(any(unix, windows))]
pub async fn credential_backend_set(
    backend: crate::credential_store::Backend,
) -> Result<(), String> {
    let config_dir = crate::identity::identity().paths().config_dir.clone();
    let previous = crate::credential_store::backend(&config_dir)?;
    if previous == backend {
        return credential_backend_status().await;
    }
    crate::credential_store::set_backend(&config_dir, backend)?;
    let response = match request(
        "credentials.backend.status",
        None,
        None,
        None,
        None,
        None,
        serde_json::json!({ "backend": backend }),
    )
    .await
    {
        Ok(response) => response,
        Err(error) => {
            if let Err(rollback_error) = crate::credential_store::set_backend(&config_dir, previous)
            {
                return Err(format!(
                    "credential backend validation failed ({error}) and selection rollback failed: {rollback_error}"
                ));
            }
            return Err(error);
        }
    };
    if response.status != "ok" {
        if let Err(rollback_error) = crate::credential_store::set_backend(&config_dir, previous) {
            return Err(format!(
                "credential backend validation failed and selection rollback failed: {}; {rollback_error}",
                response
                    .data
                    .get("error")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("daemon rejected credential backend")
            ));
        }
        return Err(response
            .data
            .get("error")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| {
                format!("daemon rejected credential backend change: {}", response.status)
            }));
    }
    println!(
        "provider credential backend: {}",
        response.data["backend"].as_str().unwrap_or("unknown")
    );
    Ok(())
}

#[cfg(any(unix, windows))]
pub async fn credential_migrate(workspace: &std::path::Path) -> Result<(), String> {
    let identity = crate::identity::identity();
    let mut walk = crate::config_model::ConfigWalk::load_client(&identity, workspace)?;
    let secrets = walk.provider_secrets();
    for (source, provider, field, value) in &secrets {
        let response = request(
            "credentials.migrate.store",
            Some(&workspace.to_string_lossy()),
            Some("terminal"),
            None,
            None,
            None,
            serde_json::json!({
                "source": source,
                "provider": provider,
                "field": field,
                "value": value,
            }),
        )
        .await?;
        if response.status != "ok" {
            return Err(response
                .data
                .get("error")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| {
                    format!("daemon rejected credential migration: {}", response.status)
                }));
        }
    }

    // Select the keyring only after every source value has a verified keyring
    // copy. The config files remain intact if any store operation fails.
    credential_backend_set(crate::credential_store::Backend::Keyring).await?;
    for (source, provider, field, _) in &secrets {
        walk.remove_provider_secret_at(source, provider, field)
            .map_err(|error| error.to_string())?;
    }
    activate_client_config(workspace).await?;
    println!("migrated {} provider credential(s) to the OS keyring", secrets.len());
    Ok(())
}

#[cfg(any(unix, windows))]
pub async fn workspace_config_remove(
    workspace: &std::path::Path,
    area: crate::config_model::ConfigArea,
    key: &str,
) -> Result<serde_json::Value, String> {
    let mut walk =
        crate::config_model::ConfigWalk::load_client(&crate::identity::identity(), workspace)?;
    if !walk.contains_in(area, key) {
        return Ok(serde_json::json!({"removed": false}));
    }
    walk.remove(area, key).map_err(|error| error.to_string())?;
    activate_client_config(workspace).await
}

#[cfg(any(unix, windows))]
/// Activates the current user's `tasks.toml` and returns the daemon result.
pub async fn schedule_reload_data() -> Result<serde_json::Value, String> {
    ensure_running().await?;
    let source = read_client_task_config()?;
    let response = request(
        "schedule.reload",
        None,
        None,
        None,
        None,
        None,
        serde_json::json!({"source": source}),
    )
    .await?;
    if response.status != "ok" {
        return Err(response
            .data
            .get("error")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("daemon rejected schedule reload: {}", response.status)));
    }
    Ok(response.data)
}

#[cfg(any(unix, windows))]
pub async fn schedule_reload() -> Result<(), String> {
    let data = schedule_reload_data().await?;
    println!(
        "activated task configuration generation {} ({} enabled tasks)",
        data["generation"].as_u64().unwrap_or_default(),
        data["enabled_tasks"].as_u64().unwrap_or_default()
    );
    print_hardlink_override_warning(&data["hardlink_override_tasks"]);
    Ok(())
}

#[cfg(any(unix, windows))]
/// Reads active scheduled-task state using the current user's config snapshot.
pub async fn schedule_status_data() -> Result<serde_json::Value, String> {
    ensure_running().await?;
    let source = read_client_task_config()?;
    let response = request(
        "schedule.status",
        None,
        None,
        None,
        None,
        None,
        serde_json::json!({"source": source}),
    )
    .await?;
    if response.status != "ok" {
        return Err(format!("daemon rejected schedule status: {}", response.status));
    }
    Ok(response.data)
}

#[cfg(any(unix, windows))]
pub async fn schedule_status() -> Result<(), String> {
    let data = schedule_status_data().await?;
    println!(
        "task configuration generation {} ({} enabled tasks)",
        data["generation"].as_u64().unwrap_or_default(),
        data["enabled_tasks"].as_u64().unwrap_or_default()
    );
    if !data["verified_worker_backend_available"].as_bool().unwrap_or(false) {
        let reason = data["worker_backend_error"]
            .as_str()
            .unwrap_or("required sandbox controls are unavailable");
        println!("warning: scheduled AI execution is unavailable; runs fail closed ({reason})");
    }
    if data["reload_required"].as_bool().unwrap_or(false) {
        println!(
            "tasks.toml has unapplied changes; run `picogent schedule reload` to activate them"
        );
    }
    if let Some(tasks) = data["tasks"].as_array() {
        for task in tasks {
            let id = task["id"].as_str().unwrap_or("<invalid task>");
            let enabled =
                if task["enabled"].as_bool().unwrap_or(false) { "enabled" } else { "disabled" };
            let cron = task["cron"].as_str().unwrap_or("<invalid schedule>");
            let timezone = task["timezone"].as_str().unwrap_or("unknown timezone");
            let next = task["next_fire_utc_ms"]
                .as_i64()
                .and_then(chrono::DateTime::<chrono::Utc>::from_timestamp_millis)
                .map(|time| time.to_rfc3339())
                .unwrap_or_else(|| "none".to_owned());
            println!("  {id}: {enabled}; {cron} ({timezone}); next {next}");
            if let Some(warning) = task["platform_profile_warning"].as_str() {
                println!("    warning: {warning}");
            }
            if let Some(warning) = task["openbsd_profile_warning"].as_str() {
                println!("    warning: {warning}");
            }
        }
    }
    if let Some(runs) = data["recent_runs"].as_array() {
        for run in runs {
            let task = run["task_id"].as_str().unwrap_or("<unknown>");
            let state = run["state"].as_str().unwrap_or("unknown");
            let occurrence = run["occurrence_utc_ms"]
                .as_i64()
                .and_then(chrono::DateTime::<chrono::Utc>::from_timestamp_millis)
                .map(|time| time.to_rfc3339())
                .unwrap_or_else(|| "unknown time".to_owned());
            println!("  run {task}: {state} at {occurrence}");
            if let Some(error) = run["error"].as_str() {
                println!("    {error}");
            }
        }
    }
    print_hardlink_override_warning(&data["hardlink_override_tasks"]);
    if let Some(error) = data["candidate_error"].as_str() {
        return Err(format!("task configuration candidate: {error}"));
    }
    if let Some(error) = data["last_error"].as_str() {
        return Err(format!("task configuration error: {error}"));
    }
    Ok(())
}

/// Read the caller's task file before IPC. A system daemon intentionally has
/// no need for read access to the peer's private configuration directory.
fn read_client_task_config() -> Result<String, String> {
    let path = crate::identity::identity().paths().config_dir.join("tasks.toml");
    crate::scheduled_tasks::read_source(&path)
}

fn hardlink_override_warning(task_ids: &serde_json::Value) -> Option<String> {
    let task_ids = task_ids.as_array().filter(|ids| !ids.is_empty())?;
    let task_ids = task_ids.iter().filter_map(serde_json::Value::as_str).collect::<Vec<_>>();
    if !task_ids.is_empty() {
        Some(format!(
            "warning: tasks {task_ids:?} allow writes through workspace hard links; they may modify data reachable outside their workspace"
        ))
    } else {
        None
    }
}

fn print_hardlink_override_warning(task_ids: &serde_json::Value) {
    if let Some(warning) = hardlink_override_warning(task_ids) {
        eprintln!("{warning}");
    }
}

/// Starts a detached daemon and waits for its protocol handshake.
pub async fn start() -> Result<(), String> {
    ensure_running().await?;
    let response = probe().await?;
    print_status(response);
    Ok(())
}

/// Connects to the daemon, launching it on first use.
pub async fn ensure_running() -> Result<(), String> {
    if let Ok(response) = probe().await {
        print_capability_notice(&response);
        return Ok(());
    }

    let executable = std::env::current_exe()
        .map_err(|err| format!("cannot find the picogent executable: {err}"))?;
    let mut command = std::process::Command::new(executable);
    command
        .arg("__daemon")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    let capture_handles = prevent_inheriting_standard_handles()?;

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // A new process group does not detach the daemon from the launching
        // terminal's session. `setsid` gives the long-lived daemon its own
        // session so a shell logout or terminal hangup cannot stop it.
        // SAFETY: `pre_exec` runs in the child before exec; `setsid` has no
        // pointer arguments or parent-state invariants and reports failure via errno.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // `Command::output()` gives this client inheritable pipe handles. A
        // detached daemon must not retain those handles, or the caller waits
        // for EOF until the daemon exits even after the CLI process has exited.
        command.creation_flags(
            windows_sys::Win32::System::Threading::CREATE_NO_WINDOW
                | windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP,
        );
    }

    let child = command.spawn();
    #[cfg(windows)]
    drop(capture_handles);
    let _child = child.map_err(|err| format!("cannot start picogent daemon: {err}"))?;

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        match probe().await {
            Ok(response) => {
                print_capability_notice(&response);
                return Ok(());
            }
            Err(error) if tokio::time::Instant::now() >= deadline => {
                return Err(format!("picogent daemon did not become ready: {error}"));
            }
            Err(_) => tokio::time::sleep(std::time::Duration::from_millis(50)).await,
        }
    }
}

/// Starts or connects to Picogent and refuses operations that would put a
/// user's ChatGPT Plan credentials behind the shared system daemon.
#[cfg(any(unix, windows))]
pub async fn require_per_user_daemon_for_chatgpt() -> Result<(), String> {
    ensure_running().await?;
    let response = probe().await?;
    if response.data.get("system_service").and_then(serde_json::Value::as_bool) == Some(true) {
        return Err(
            "ChatGPT Plan sign-in is disabled in shared system-daemon mode; use a per-user daemon"
                .into(),
        );
    }
    if response.status != "ok" {
        return Err(format!("Picogent daemon health check failed: {}", response.status));
    }
    Ok(())
}

/// Requires credentials and browser authorization to stay in a daemon owned
/// by the current OS user, rather than the shared multi-user service.
#[cfg(any(unix, windows))]
pub async fn require_per_user_daemon_for_mcp_oauth() -> Result<(), String> {
    ensure_running().await?;
    let response = probe().await?;
    if response.data.get("system_service").and_then(serde_json::Value::as_bool) == Some(true) {
        return Err(
            "remote MCP OAuth is disabled in shared system-daemon mode; use a per-user daemon"
                .into(),
        );
    }
    if response.status != "ok" {
        return Err(format!("Picogent daemon health check failed: {}", response.status));
    }
    Ok(())
}

#[cfg(windows)]
struct StandardHandleInheritance(Vec<(windows_sys::Win32::Foundation::HANDLE, u32)>);

#[cfg(windows)]
impl Drop for StandardHandleInheritance {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};

        for &(handle, flags) in &self.0 {
            // SAFETY: each handle was returned by GetStdHandle and its original
            // inheritance flags were recorded before the guard was created.
            unsafe {
                SetHandleInformation(handle, HANDLE_FLAG_INHERIT, flags & HANDLE_FLAG_INHERIT);
            }
        }
    }
}

#[cfg(windows)]
fn prevent_inheriting_standard_handles() -> Result<StandardHandleInheritance, String> {
    use windows_sys::Win32::Foundation::{
        GetHandleInformation, HANDLE_FLAG_INHERIT, SetHandleInformation,
    };
    use windows_sys::Win32::System::Console::{
        GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    };

    let mut changed = StandardHandleInheritance(Vec::new());
    for standard in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: GetStdHandle accepts these documented standard-handle IDs.
        let handle = unsafe { GetStdHandle(standard) };
        if handle.is_null() || handle as isize == -1 {
            continue;
        }

        let mut flags = 0;
        // SAFETY: `handle` is a non-null standard handle and `flags` is writable.
        if unsafe { GetHandleInformation(handle, &mut flags) } == 0 {
            return Err(format!(
                "cannot inspect a standard handle before daemon startup: {}",
                std::io::Error::last_os_error()
            ));
        }
        if flags & HANDLE_FLAG_INHERIT == 0 {
            continue;
        }

        // SAFETY: this only changes the inheritance bit on the current process's
        // standard handle. The guard restores its original bit after spawn.
        if unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) } == 0 {
            return Err(format!(
                "cannot prevent a standard handle from reaching the daemon: {}",
                std::io::Error::last_os_error()
            ));
        }
        changed.0.push((handle, flags));
    }
    Ok(changed)
}

/// Reads the sessions for one workspace through the daemon's shared store.
pub async fn sessions(
    workspace: &std::path::Path,
    limit: usize,
) -> Result<Vec<neurust_store::Session>, String> {
    sessions_page(workspace, limit, 0).await
}

/// Reads one bounded page of sessions for a workspace through the daemon.
pub async fn sessions_page(
    workspace: &std::path::Path,
    limit: usize,
    offset: usize,
) -> Result<Vec<neurust_store::Session>, String> {
    let response = request(
        "sessions.list",
        Some(&workspace.to_string_lossy()),
        Some("terminal"),
        Some(limit),
        None,
        None,
        serde_json::json!({"offset": offset}),
    )
    .await?;
    if response.protocol != PROTOCOL_VERSION || response.status != "ok" {
        return Err(response
            .data
            .get("error")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("daemon rejected sessions.list: {}", response.status)));
    }
    serde_json::from_value(response.data).map_err(|err| format!("invalid sessions response: {err}"))
}

/// Searches visible transcript text in one workspace through the daemon.
pub async fn search_sessions(
    workspace: &std::path::Path,
    query: &str,
    limit: usize,
) -> Result<Vec<SessionSearchHit>, String> {
    let response = request(
        "sessions.search",
        Some(&workspace.to_string_lossy()),
        Some("terminal"),
        Some(limit),
        None,
        None,
        serde_json::json!({"query": query}),
    )
    .await?;
    if response.protocol != PROTOCOL_VERSION || response.status != "ok" {
        return Err(response
            .data
            .get("error")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("daemon rejected sessions.search: {}", response.status)));
    }
    serde_json::from_value(response.data)
        .map_err(|error| format!("invalid session search response: {error}"))
}

/// Opens a workspace runtime and returns its canonical path and project ID.
pub async fn workspace_open(workspace: &std::path::Path) -> Result<serde_json::Value, String> {
    let response = request(
        "workspace.open",
        Some(&workspace.to_string_lossy()),
        Some("terminal"),
        None,
        None,
        None,
        serde_json::Value::Null,
    )
    .await?;
    if response.protocol != PROTOCOL_VERSION || response.status != "ok" {
        return Err(response
            .data
            .get("error")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("daemon rejected workspace.open: {}", response.status)));
    }
    Ok(response.data)
}

/// Generates a text-only project `AGENTS.md` draft using the daemon's provider configuration.
pub async fn project_init_draft(workspace: &std::path::Path) -> Result<String, String> {
    let response = request(
        "project.init.draft",
        Some(&workspace.to_string_lossy()),
        Some("terminal"),
        None,
        None,
        None,
        serde_json::Value::Null,
    )
    .await?;
    successful_data(response, "project.init.draft")?
        .get("draft")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| "daemon returned an invalid project instruction draft".to_owned())
}

/// Read the deterministic, bounded project manifest through the daemon.
pub async fn project_manifest(workspace: &std::path::Path) -> Result<serde_json::Value, String> {
    let response = request(
        "project.manifest",
        Some(&workspace.to_string_lossy()),
        Some("deny"),
        None,
        None,
        None,
        serde_json::Value::Null,
    )
    .await?;
    successful_data(response, "project.manifest")
}

/// Stop workspace-owned workers and fence future calls until explicit restore.
pub async fn workspace_revoke(workspace: &std::path::Path) -> Result<serde_json::Value, String> {
    workspace_access_operation("workspace.revoke", workspace).await
}

/// Re-enable a revoked workspace after its service-account ACL is restored.
pub async fn workspace_restore(workspace: &std::path::Path) -> Result<serde_json::Value, String> {
    workspace_access_operation("workspace.restore", workspace).await
}

async fn workspace_access_operation(
    operation: &str,
    workspace: &std::path::Path,
) -> Result<serde_json::Value, String> {
    let response = request(
        operation,
        Some(&workspace.to_string_lossy()),
        None,
        None,
        None,
        None,
        serde_json::Value::Null,
    )
    .await?;
    if response.protocol != PROTOCOL_VERSION || response.status != "ok" {
        return Err(response
            .data
            .get("error")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("daemon rejected {operation}: {}", response.status)));
    }
    Ok(response.data)
}

/// Reads a bounded usage report for one workspace through the daemon.
pub async fn usage_report(
    workspace: &std::path::Path,
    days: usize,
    all: bool,
) -> Result<serde_json::Value, String> {
    let workspace = workspace.to_string_lossy();
    let response = request(
        "usage.report",
        if all { None } else { Some(&workspace) },
        Some("terminal"),
        Some(days),
        None,
        None,
        serde_json::json!({"all": all}),
    )
    .await?;
    if response.protocol != PROTOCOL_VERSION || response.status != "ok" {
        return Err(response
            .data
            .get("error")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("daemon rejected usage.report: {}", response.status)));
    }
    Ok(response.data)
}

pub async fn session_children(
    workspace: &std::path::Path,
    session_id: &str,
) -> Result<Vec<neurust_store::Session>, String> {
    let workspace = workspace.to_string_lossy();
    let response = request(
        "session.children",
        Some(&workspace),
        Some("terminal"),
        None,
        Some(session_id),
        None,
        serde_json::Value::Null,
    )
    .await?;
    successful_data(response, "session.children")
        .and_then(|data| serde_json::from_value(data).map_err(|error| error.to_string()))
}

pub async fn session_delegations(
    workspace: &std::path::Path,
    session_id: &str,
) -> Result<Vec<DelegationSummary>, String> {
    let workspace = workspace.to_string_lossy();
    let response = request(
        "session.delegations",
        Some(&workspace),
        Some("terminal"),
        None,
        Some(session_id),
        None,
        serde_json::Value::Null,
    )
    .await?;
    successful_data(response, "session.delegations")
        .and_then(|data| serde_json::from_value(data).map_err(|error| error.to_string()))
}

pub async fn session(workspace: &std::path::Path, id: &str) -> Result<serde_json::Value, String> {
    let response = request(
        "session.read",
        Some(&workspace.to_string_lossy()),
        Some("terminal"),
        None,
        Some(id),
        None,
        serde_json::Value::Null,
    )
    .await?;
    if response.protocol != PROTOCOL_VERSION || response.status != "ok" {
        return Err(response
            .data
            .get("error")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("daemon rejected session.read: {}", response.status)));
    }
    Ok(response.data)
}

/// Reads a bounded session transcript and its total counts through the daemon.
pub async fn session_transcript(
    workspace: &std::path::Path,
    id: &str,
    limit: usize,
) -> Result<serde_json::Value, String> {
    let response = request(
        "session.transcript",
        Some(&workspace.to_string_lossy()),
        Some("terminal"),
        Some(limit),
        Some(id),
        None,
        serde_json::Value::Null,
    )
    .await?;
    if response.protocol != PROTOCOL_VERSION || response.status != "ok" {
        return Err(response
            .data
            .get("error")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| {
                format!("daemon rejected session.transcript: {}", response.status)
            }));
    }
    Ok(response.data)
}

/// Reads one oldest-first page of a workspace-scoped session transcript.
pub async fn session_transcript_page(
    workspace: &std::path::Path,
    id: &str,
    offset: usize,
    limit: usize,
) -> Result<serde_json::Value, String> {
    let response = request(
        "session.transcript",
        Some(&workspace.to_string_lossy()),
        Some("terminal"),
        Some(limit.min(1000)),
        Some(id),
        None,
        serde_json::json!({"offset": offset}),
    )
    .await?;
    if response.protocol != PROTOCOL_VERSION || response.status != "ok" {
        return Err(response
            .data
            .get("error")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| {
                format!("daemon rejected session transcript page: {}", response.status)
            }));
    }
    Ok(response.data)
}

/// Exports a complete workspace-scoped transcript through the daemon.
pub async fn session_export(
    workspace: &std::path::Path,
    id: &str,
    format: &str,
) -> Result<String, String> {
    let response = request(
        "session.export",
        Some(&workspace.to_string_lossy()),
        Some("terminal"),
        None,
        Some(id),
        None,
        serde_json::json!({"format": format}),
    )
    .await?;
    let data = successful_data(response, "session.export")?;
    data.as_str()
        .map(str::to_owned)
        .ok_or_else(|| "daemon returned an invalid session export".to_owned())
}

/// Creates a local sharing artifact from a workspace-scoped session.
pub async fn session_share(
    workspace: &std::path::Path,
    id: &str,
    format: &str,
    redact: bool,
) -> Result<String, String> {
    let response = request(
        "session.share",
        Some(&workspace.to_string_lossy()),
        Some("terminal"),
        None,
        Some(id),
        None,
        serde_json::json!({"format": format, "redact": redact}),
    )
    .await?;
    let data = successful_data(response, "session.share")?;
    data.as_str()
        .map(str::to_owned)
        .ok_or_else(|| "daemon returned an invalid session share artifact".to_owned())
}

/// Reads pending prompts for one workspace-scoped session through the daemon.
pub async fn session_inbox(
    workspace: &std::path::Path,
    id: &str,
) -> Result<serde_json::Value, String> {
    let response = request(
        "session.inbox",
        Some(&workspace.to_string_lossy()),
        Some("terminal"),
        None,
        Some(id),
        None,
        serde_json::Value::Null,
    )
    .await?;
    if response.protocol != PROTOCOL_VERSION || response.status != "ok" {
        return Err(response
            .data
            .get("error")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("daemon rejected session.inbox: {}", response.status)));
    }
    Ok(response.data)
}

/// Reads undo/revert confirmation state for one workspace-scoped session.
pub async fn session_revert_state(
    workspace: &std::path::Path,
    id: &str,
    from: Option<&str>,
) -> Result<serde_json::Value, String> {
    let response = request(
        "session.revert_state",
        Some(&workspace.to_string_lossy()),
        Some("terminal"),
        None,
        Some(id),
        None,
        serde_json::json!({ "from": from }),
    )
    .await?;
    if response.protocol != PROTOCOL_VERSION || response.status != "ok" {
        return Err(response
            .data
            .get("error")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| {
                format!("daemon rejected session.revert_state: {}", response.status)
            }));
    }
    Ok(response.data)
}

/// Reads the current replay cursor for one workspace-scoped session.
pub async fn session_cursor(workspace: &std::path::Path, id: &str) -> Result<i64, String> {
    let response = request(
        "session.cursor",
        Some(&workspace.to_string_lossy()),
        Some("terminal"),
        None,
        Some(id),
        None,
        serde_json::Value::Null,
    )
    .await?;
    if response.protocol != PROTOCOL_VERSION || response.status != "ok" {
        return Err(response
            .data
            .get("error")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("daemon rejected session.cursor: {}", response.status)));
    }
    response
        .data
        .get("cursor")
        .and_then(serde_json::Value::as_i64)
        .ok_or_else(|| "daemon returned invalid session.cursor response".to_string())
}

/// Lists agents configured for the daemon-owned workspace runtime.
pub async fn workspace_agents(workspace: &std::path::Path) -> Result<Vec<AgentSummary>, String> {
    let response = request(
        "workspace.agents",
        Some(&workspace.to_string_lossy()),
        Some("terminal"),
        None,
        None,
        None,
        serde_json::Value::Null,
    )
    .await?;
    if response.protocol != PROTOCOL_VERSION || response.status != "ok" {
        return Err(response
            .data
            .get("error")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("daemon rejected workspace.agents: {}", response.status)));
    }
    serde_json::from_value(
        response
            .data
            .get("agents")
            .cloned()
            .ok_or_else(|| "daemon returned invalid workspace.agents response".to_string())?,
    )
    .map_err(|error| format!("daemon returned invalid workspace.agents response: {error}"))
}

pub async fn configured_agents(
    workspace: &std::path::Path,
) -> Result<Vec<serde_json::Value>, String> {
    let workspace = workspace.to_string_lossy();
    let response = request(
        "workspace.agent.configured",
        Some(&workspace),
        Some("terminal"),
        None,
        None,
        None,
        serde_json::Value::Null,
    )
    .await?;
    successful_data(response, "workspace.agent.configured")
        .and_then(|data| serde_json::from_value(data).map_err(|error| error.to_string()))
}

/// Reports the MCP connections owned by the daemon's workspace runtime.
pub async fn workspace_mcp_status(
    workspace: &std::path::Path,
) -> Result<serde_json::Value, String> {
    workspace_mcp_status_request(workspace, None).await
}

/// Reports persistent language-server workers owned by the workspace daemon.
pub async fn workspace_lsp_status(
    workspace: &std::path::Path,
) -> Result<serde_json::Value, String> {
    workspace_lsp_status_request(workspace, None).await
}

/// Reports persistent language-server workers for one session.
pub async fn workspace_lsp_status_for_session(
    workspace: &std::path::Path,
    session_id: &str,
) -> Result<serde_json::Value, String> {
    workspace_lsp_status_request(workspace, Some(session_id)).await
}

async fn workspace_lsp_status_request(
    workspace: &std::path::Path,
    session_id: Option<&str>,
) -> Result<serde_json::Value, String> {
    let response = request(
        "workspace.lsp_status",
        Some(&workspace.to_string_lossy()),
        Some("terminal"),
        None,
        None,
        None,
        session_id.map_or(
            serde_json::Value::Null,
            |session_id| serde_json::json!({"session_id": session_id}),
        ),
    )
    .await?;
    if response.protocol != PROTOCOL_VERSION || response.status != "ok" {
        return Err(response
            .data
            .get("error")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| {
                format!("daemon rejected workspace.lsp_status: {}", response.status)
            }));
    }
    Ok(response.data)
}

/// Reconnects one enabled server from the daemon's active workspace config.
pub async fn workspace_mcp_reconnect(
    workspace: &std::path::Path,
    server: &str,
) -> Result<serde_json::Value, String> {
    let response = request(
        "workspace.mcp_reconnect",
        Some(&workspace.to_string_lossy()),
        Some("terminal"),
        None,
        None,
        None,
        serde_json::json!({"server": server}),
    )
    .await?;
    successful_data(response, "workspace.mcp_reconnect")
}

/// Revokes one exact saved MCP action/resource permission for this workspace.
pub async fn workspace_mcp_permission_revoke(
    workspace: &std::path::Path,
    action: &str,
    resource: &str,
) -> Result<serde_json::Value, String> {
    let response = request(
        "workspace.mcp_permission_revoke",
        Some(&workspace.to_string_lossy()),
        Some("terminal"),
        None,
        None,
        None,
        serde_json::json!({"action": action, "resource": resource}),
    )
    .await?;
    successful_data(response, "workspace.mcp_permission_revoke")
}

/// Grants or revokes the exact executable permission for an active extension command tool.
pub async fn workspace_command_tool_permission(
    workspace: &std::path::Path,
    tool: &str,
    grant: bool,
) -> Result<serde_json::Value, String> {
    let response = request(
        "workspace.command_tool_permission",
        Some(&workspace.to_string_lossy()),
        Some("terminal"),
        None,
        None,
        None,
        serde_json::json!({"tool": tool, "grant": grant}),
    )
    .await?;
    successful_data(response, "workspace.command_tool_permission")
}

/// Fetches the current models.dev catalog through the workspace daemon.
pub async fn workspace_catalog_refresh(
    workspace: &std::path::Path,
) -> Result<serde_json::Value, String> {
    let response = request(
        "workspace.catalog_refresh",
        Some(&workspace.to_string_lossy()),
        Some("terminal"),
        None,
        None,
        None,
        serde_json::Value::Null,
    )
    .await?;
    if response.protocol != PROTOCOL_VERSION || response.status != "ok" {
        return Err(response
            .data
            .get("error")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| {
                format!("daemon rejected workspace.catalog_refresh: {}", response.status)
            }));
    }
    Ok(response.data)
}

/// Discovers models exposed by configured loopback OpenAI-compatible providers.
pub async fn workspace_local_models(
    workspace: &std::path::Path,
    provider: Option<&str>,
) -> Result<serde_json::Value, String> {
    let response = request(
        "workspace.local_models",
        Some(&workspace.to_string_lossy()),
        Some("terminal"),
        None,
        None,
        None,
        provider
            .map_or(serde_json::Value::Null, |provider| serde_json::json!({"provider": provider})),
    )
    .await?;
    successful_data(response, "workspace.local_models")
}

/// Reports secret-free provider configuration and endpoint health.
pub async fn workspace_provider_health(
    workspace: &std::path::Path,
) -> Result<serde_json::Value, String> {
    let response = request(
        "workspace.provider_health",
        Some(&workspace.to_string_lossy()),
        Some("terminal"),
        None,
        None,
        None,
        serde_json::Value::Null,
    )
    .await?;
    successful_data(response, "workspace.provider_health")
}

/// Lists account-specific ChatGPT models through a per-user daemon.
pub async fn workspace_chatgpt_models(
    workspace: &std::path::Path,
) -> Result<Vec<crate::chatgpt_oauth::ChatGptModel>, String> {
    let response = request(
        "workspace.chatgpt_models",
        Some(&workspace.to_string_lossy()),
        Some("terminal"),
        None,
        None,
        None,
        serde_json::Value::Null,
    )
    .await?;
    let data = successful_data(response, "workspace.chatgpt_models")?;
    serde_json::from_value(data)
        .map_err(|error| format!("daemon returned an invalid ChatGPT model list: {error}"))
}

/// Reports MCP connections and permission rules for one workspace session.
pub async fn workspace_mcp_status_for_session(
    workspace: &std::path::Path,
    session_id: &str,
) -> Result<serde_json::Value, String> {
    workspace_mcp_status_request(workspace, Some(session_id)).await
}

async fn workspace_mcp_status_request(
    workspace: &std::path::Path,
    session_id: Option<&str>,
) -> Result<serde_json::Value, String> {
    let response = request(
        "workspace.mcp_status",
        Some(&workspace.to_string_lossy()),
        Some("terminal"),
        None,
        None,
        None,
        session_id.map_or(
            serde_json::Value::Null,
            |session_id| serde_json::json!({"session_id": session_id}),
        ),
    )
    .await?;
    if response.protocol != PROTOCOL_VERSION || response.status != "ok" {
        return Err(response
            .data
            .get("error")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| {
                format!("daemon rejected workspace.mcp_status: {}", response.status)
            }));
    }
    Ok(response.data)
}

pub async fn session_shell_jobs(
    workspace: &std::path::Path,
    session_id: &str,
) -> Result<Vec<neurust::shell::Job>, String> {
    let response = request(
        "session.shell_jobs",
        Some(&workspace.to_string_lossy()),
        Some("terminal"),
        None,
        Some(session_id),
        None,
        serde_json::Value::Null,
    )
    .await?;
    if response.protocol != PROTOCOL_VERSION || response.status != "ok" {
        return Err(response
            .data
            .get("error")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| {
                format!("daemon rejected session.shell_jobs: {}", response.status)
            }));
    }
    serde_json::from_value(
        response
            .data
            .get("jobs")
            .cloned()
            .ok_or_else(|| "daemon returned invalid session.shell_jobs response".to_string())?,
    )
    .map_err(|error| format!("daemon returned invalid session.shell_jobs response: {error}"))
}

pub async fn session_shell_output(
    workspace: &std::path::Path,
    session_id: &str,
    job_id: &str,
    cursor: u64,
    limit: usize,
) -> Result<ShellChunk, String> {
    let response = request(
        "session.shell_output",
        Some(&workspace.to_string_lossy()),
        Some("terminal"),
        None,
        Some(session_id),
        None,
        serde_json::json!({ "job_id": job_id, "cursor": cursor, "limit": limit }),
    )
    .await?;
    if response.protocol != PROTOCOL_VERSION || response.status != "ok" {
        return Err(response
            .data
            .get("error")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| {
                format!("daemon rejected session.shell_output: {}", response.status)
            }));
    }
    serde_json::from_value(
        response
            .data
            .get("chunk")
            .cloned()
            .ok_or_else(|| "daemon returned invalid session.shell_output response".to_string())?,
    )
    .map_err(|error| format!("daemon returned invalid session.shell_output response: {error}"))
}

pub async fn session_shell_kill(
    workspace: &std::path::Path,
    session_id: &str,
    job_id: &str,
) -> Result<bool, String> {
    let response = request(
        "session.shell_kill",
        Some(&workspace.to_string_lossy()),
        Some("terminal"),
        None,
        Some(session_id),
        None,
        serde_json::json!({ "job_id": job_id }),
    )
    .await?;
    if response.protocol != PROTOCOL_VERSION || response.status != "ok" {
        return Err(response
            .data
            .get("error")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| {
                format!("daemon rejected session.shell_kill: {}", response.status)
            }));
    }
    response
        .data
        .get("stopped")
        .and_then(serde_json::Value::as_bool)
        .ok_or_else(|| "daemon returned invalid session.shell_kill response".to_string())
}

pub async fn replay(
    workspace: &std::path::Path,
    id: &str,
    after: i64,
) -> Result<serde_json::Value, String> {
    let response = request(
        "session.replay",
        Some(&workspace.to_string_lossy()),
        Some("terminal"),
        None,
        Some(id),
        Some(after),
        serde_json::Value::Null,
    )
    .await?;
    if response.protocol != PROTOCOL_VERSION || response.status != "ok" {
        return Err(response
            .data
            .get("error")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("daemon rejected session.replay: {}", response.status)));
    }
    Ok(response.data)
}

/// Create a workspace-scoped session in the daemon.
pub async fn create_session(
    workspace: &std::path::Path,
    mode: &str,
    options: CreateSessionRequest,
) -> Result<neurust_store::Session, String> {
    let data = serde_json::to_value(options).map_err(|err| err.to_string())?;
    let response = request(
        "session.create",
        Some(&workspace.to_string_lossy()),
        Some(mode),
        None,
        None,
        None,
        data,
    )
    .await?;
    let data = successful_data(response, "session.create")?;
    serde_json::from_value(data).map_err(|err| format!("invalid session.create response: {err}"))
}

/// Submit a prompt to a daemon-owned workspace session.
pub async fn prompt_session(
    workspace: &std::path::Path,
    mode: &str,
    session_id: &str,
    input: neurust::session::PromptInput,
    queue: bool,
) -> Result<(), String> {
    let data = serde_json::to_value(SessionPromptRequest { input, queue })
        .map_err(|err| err.to_string())?;
    let response = request(
        "session.prompt",
        Some(&workspace.to_string_lossy()),
        Some(mode),
        None,
        Some(session_id),
        None,
        data,
    )
    .await?;
    successful_data(response, "session.prompt").map(|_| ())
}

/// Persist a session permission mode for turns admitted after the change.
pub async fn set_session_permission_mode(
    workspace: &std::path::Path,
    current_mode: &str,
    session_id: &str,
    permission_mode: &str,
) -> Result<(), String> {
    let response = request(
        "session.permission_mode.set",
        Some(&workspace.to_string_lossy()),
        Some(current_mode),
        None,
        Some(session_id),
        None,
        serde_json::json!({"permission_mode": permission_mode}),
    )
    .await?;
    successful_data(response, "session.permission_mode.set").map(|_| ())
}

/// Read the durable coding plan attached to a session.
pub async fn session_plan(
    workspace: &std::path::Path,
    mode: &str,
    session_id: &str,
) -> Result<Option<crate::coding_plan::Plan>, String> {
    let response = request(
        "session.plan.get",
        Some(&workspace.to_string_lossy()),
        Some(mode),
        None,
        Some(session_id),
        None,
        serde_json::Value::Null,
    )
    .await?;
    let value = successful_data(response, "session.plan.get")?;
    if value.is_null() {
        return Ok(None);
    }
    let plan: crate::coding_plan::Plan = serde_json::from_value(value)
        .map_err(|error| format!("invalid session plan response: {error}"))?;
    plan.validate()?;
    Ok(Some(plan))
}

/// Save or replace a session's durable coding plan.
pub async fn set_session_plan(
    workspace: &std::path::Path,
    mode: &str,
    session_id: &str,
    plan: &crate::coding_plan::Plan,
) -> Result<(), String> {
    plan.validate()?;
    let data = serde_json::to_value(plan).map_err(|error| error.to_string())?;
    let response = request(
        "session.plan.set",
        Some(&workspace.to_string_lossy()),
        Some(mode),
        None,
        Some(session_id),
        None,
        data,
    )
    .await?;
    successful_data(response, "session.plan.set").map(|_| ())
}

/// Read the prompt overlays captured for future turns of one session.
pub async fn session_prompt_layers(
    workspace: &std::path::Path,
    mode: &str,
    session_id: &str,
) -> Result<neurust::prompt::PromptLayers, String> {
    let response = request(
        "session.prompt_layers.get",
        Some(&workspace.to_string_lossy()),
        Some(mode),
        None,
        Some(session_id),
        None,
        serde_json::Value::Null,
    )
    .await?;
    let value = successful_data(response, "session.prompt_layers.get")?;
    serde_json::from_value(value).map_err(|error| format!("invalid session prompt layers: {error}"))
}

/// Replace one session's prompt overlays for future turns.
pub async fn set_session_prompt_layers(
    workspace: &std::path::Path,
    mode: &str,
    session_id: &str,
    layers: &neurust::prompt::PromptLayers,
) -> Result<(), String> {
    layers.validate().map_err(|error| error.to_string())?;
    let response = request(
        "session.prompt_layers.set",
        Some(&workspace.to_string_lossy()),
        Some(mode),
        None,
        Some(session_id),
        None,
        serde_json::to_value(layers).map_err(|error| error.to_string())?,
    )
    .await?;
    successful_data(response, "session.prompt_layers.set").map(|_| ())
}

/// Clear one session's prompt overlays and return it to workspace layers.
pub async fn reset_session_prompt_layers(
    workspace: &std::path::Path,
    mode: &str,
    session_id: &str,
) -> Result<(), String> {
    let response = request(
        "session.prompt_layers.reset",
        Some(&workspace.to_string_lossy()),
        Some(mode),
        None,
        Some(session_id),
        None,
        serde_json::Value::Null,
    )
    .await?;
    successful_data(response, "session.prompt_layers.reset").map(|_| ())
}

/// Read durable coding tasks attached to a session.
pub async fn session_tasks(
    workspace: &std::path::Path,
    mode: &str,
    session_id: &str,
) -> Result<crate::coding_tasks::TaskList, String> {
    let response = request(
        "session.tasks.get",
        Some(&workspace.to_string_lossy()),
        Some(mode),
        None,
        Some(session_id),
        None,
        serde_json::Value::Null,
    )
    .await?;
    let value = successful_data(response, "session.tasks.get")?;
    let tasks: crate::coding_tasks::TaskList = serde_json::from_value(value)
        .map_err(|error| format!("invalid session tasks response: {error}"))?;
    tasks.validate()?;
    Ok(tasks)
}

/// Save a session's durable coding tasks.
pub async fn set_session_tasks(
    workspace: &std::path::Path,
    mode: &str,
    session_id: &str,
    tasks: &crate::coding_tasks::TaskList,
) -> Result<(), String> {
    tasks.validate()?;
    let data = serde_json::to_value(tasks).map_err(|error| error.to_string())?;
    let response = request(
        "session.tasks.set",
        Some(&workspace.to_string_lossy()),
        Some(mode),
        None,
        Some(session_id),
        None,
        data,
    )
    .await?;
    successful_data(response, "session.tasks.set").map(|_| ())
}

/// Read the session's interactive shell destination list.
pub async fn session_shell_egress(
    workspace: &std::path::Path,
    mode: &str,
    session_id: &str,
) -> Result<Vec<neurust::tool::NetworkDestination>, String> {
    let response = request(
        "session.shell_egress.get",
        Some(&workspace.to_string_lossy()),
        Some(mode),
        None,
        Some(session_id),
        None,
        serde_json::Value::Null,
    )
    .await?;
    serde_json::from_value(successful_data(response, "session.shell_egress.get")?)
        .map_err(|error| format!("invalid shell egress response: {error}"))
}

/// Replace the session's interactive shell destination list.
pub async fn set_session_shell_egress(
    workspace: &std::path::Path,
    mode: &str,
    session_id: &str,
    destinations: Vec<neurust::tool::NetworkDestination>,
) -> Result<(), String> {
    let response = request(
        "session.shell_egress.set",
        Some(&workspace.to_string_lossy()),
        Some(mode),
        None,
        Some(session_id),
        None,
        serde_json::json!({"destinations": destinations}),
    )
    .await?;
    successful_data(response, "session.shell_egress.set").map(|_| ())
}

/// Read the durable per-capability sandbox selections for one session.
pub async fn session_sandbox_modes(
    workspace: &std::path::Path,
    mode: &str,
    session_id: &str,
) -> Result<
    std::collections::BTreeMap<
        crate::security_policy::SandboxCapability,
        crate::security_policy::SandboxSelection,
    >,
    String,
> {
    let response = request(
        "session.sandbox_modes.get",
        Some(&workspace.to_string_lossy()),
        Some(mode),
        None,
        Some(session_id),
        None,
        serde_json::Value::Null,
    )
    .await?;
    serde_json::from_value(successful_data(response, "session.sandbox_modes.get")?)
        .map_err(|error| format!("invalid session sandbox modes response: {error}"))
}

/// Replace a session's durable per-capability sandbox selections.
pub async fn set_session_sandbox_modes(
    workspace: &std::path::Path,
    mode: &str,
    session_id: &str,
    modes: std::collections::BTreeMap<
        crate::security_policy::SandboxCapability,
        crate::security_policy::SandboxSelection,
    >,
) -> Result<(), String> {
    let response = request(
        "session.sandbox_modes.set",
        Some(&workspace.to_string_lossy()),
        Some(mode),
        None,
        Some(session_id),
        None,
        serde_json::json!({"modes": modes}),
    )
    .await?;
    successful_data(response, "session.sandbox_modes.set").map(|_| ())
}

/// List workspace checkpoints through the daemon's isolated Git worker.
pub async fn checkpoint_list(
    workspace: &std::path::Path,
    approvals: &crate::checkpoints::WriteApprovals,
) -> Result<Vec<crate::checkpoints::Checkpoint>, String> {
    let response = request(
        "checkpoint.list",
        Some(&workspace.to_string_lossy()),
        Some("terminal"),
        None,
        None,
        None,
        serde_json::json!({"approvals": approvals}),
    )
    .await?;
    serde_json::from_value(successful_data(response, "checkpoint.list")?)
        .map_err(|error| format!("invalid checkpoint list response: {error}"))
}

/// Save a workspace checkpoint through the daemon's isolated Git worker.
pub async fn checkpoint_create(
    workspace: &std::path::Path,
    name: &str,
    approvals: &crate::checkpoints::WriteApprovals,
) -> Result<crate::checkpoints::Checkpoint, String> {
    let response = request(
        "checkpoint.create",
        Some(&workspace.to_string_lossy()),
        Some("terminal"),
        None,
        None,
        None,
        serde_json::json!({"name": name, "approvals": approvals}),
    )
    .await?;
    serde_json::from_value(successful_data(response, "checkpoint.create")?)
        .map_err(|error| format!("invalid checkpoint create response: {error}"))
}

/// Reapply a checkpoint after the TUI has confirmed the operation.
pub async fn checkpoint_apply(
    workspace: &std::path::Path,
    checkpoint: &crate::checkpoints::Checkpoint,
    approvals: &crate::checkpoints::WriteApprovals,
) -> Result<(), String> {
    let response = request(
        "checkpoint.apply",
        Some(&workspace.to_string_lossy()),
        Some("terminal"),
        None,
        None,
        None,
        serde_json::json!({
            "checkpoint": checkpoint,
            "approvals": approvals,
        }),
    )
    .await?;
    successful_data(response, "checkpoint.apply").map(|_| ())
}

/// Expand a user command in the daemon, admitting each shell segment through
/// the durable session's interactive tool policy before returning its prompt.
pub async fn expand_command(
    workspace: &std::path::Path,
    mode: &str,
    session_id: &str,
    text: &str,
) -> Result<Option<neurust::command::Expansion>, String> {
    let response = request(
        "command.expand",
        Some(&workspace.to_string_lossy()),
        Some(mode),
        None,
        Some(session_id),
        None,
        serde_json::json!({"text": text}),
    )
    .await?;
    let data = successful_data(response, "command.expand")?;
    serde_json::from_value(data).map_err(|error| format!("invalid command expansion: {error}"))
}

/// Bounded process result from an interactive `/check` command.
#[derive(Clone, Debug, serde::Deserialize, serde::Serialize, PartialEq, Eq)]
pub struct CheckOutput {
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub truncated: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Runs one interactive check command through the session's normal shell policy.
pub async fn run_check(
    workspace: &std::path::Path,
    mode: &str,
    session_id: &str,
    command: &str,
) -> Result<CheckOutput, String> {
    let response = request(
        "session.check",
        Some(&workspace.to_string_lossy()),
        Some(mode),
        None,
        Some(session_id),
        None,
        serde_json::json!({"command": command}),
    )
    .await?;
    let data = successful_data(response, "session.check")?;
    serde_json::from_value(data).map_err(|_| "daemon returned an invalid check result".to_owned())
}

/// Runs one tool call through an open session's ordinary policy and sandbox path.
pub async fn session_tool_preflight(
    workspace: &std::path::Path,
    mode: &str,
    session_id: &str,
    name: &str,
    input: serde_json::Value,
) -> Result<(), String> {
    let response = request(
        "session.tool.preflight",
        Some(&workspace.to_string_lossy()),
        Some(mode),
        None,
        Some(session_id),
        None,
        serde_json::json!({"name": name, "input": input}),
    )
    .await?;
    match successful_data(response, "session.tool.preflight")? {
        serde_json::Value::Bool(true) => Ok(()),
        _ => Err("daemon returned an invalid tool preflight result".to_owned()),
    }
}

/// Interrupt a daemon-owned workspace session.
pub async fn interrupt_session(
    workspace: &std::path::Path,
    mode: &str,
    session_id: &str,
) -> Result<(), String> {
    let response = request(
        "session.interrupt",
        Some(&workspace.to_string_lossy()),
        Some(mode),
        None,
        Some(session_id),
        None,
        serde_json::Value::Null,
    )
    .await?;
    successful_data(response, "session.interrupt").map(|_| ())
}

/// Cancels active work and releases resources for a daemon-owned session.
/// The durable transcript and session record remain available to resume later.
pub async fn close_session(
    workspace: &std::path::Path,
    mode: &str,
    session_id: &str,
) -> Result<(), String> {
    let response = request(
        "session.close",
        Some(&workspace.to_string_lossy()),
        Some(mode),
        None,
        Some(session_id),
        None,
        serde_json::Value::Null,
    )
    .await?;
    let data = successful_data(response, "session.close")?;
    if data.get("closed").and_then(serde_json::Value::as_bool) == Some(true) {
        Ok(())
    } else {
        Err("daemon returned an invalid session close result".to_owned())
    }
}

/// Runs a workspace-scoped session mutation in the daemon.
pub async fn mutate_session(
    workspace: &std::path::Path,
    session_id: &str,
    action: &str,
    value: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let response = request(
        "session.mutate",
        Some(&workspace.to_string_lossy()),
        Some("terminal"),
        None,
        Some(session_id),
        None,
        serde_json::json!({"action": action, "value": value}),
    )
    .await?;
    successful_data(response, "session.mutate")
}

fn parse_checkpoint_approvals(
    data: &serde_json::Value,
) -> Result<crate::checkpoints::WriteApprovals, String> {
    let approvals = data
        .get("approvals")
        .cloned()
        .unwrap_or_else(|| serde_json::json!({ "hardlink_paths": [], "external_git_dir": null }));
    serde_json::from_value(approvals)
        .map_err(|error| format!("invalid checkpoint approvals: {error}"))
}

fn successful_data(response: Response, operation: &str) -> Result<serde_json::Value, String> {
    if response.protocol == PROTOCOL_VERSION && response.status == "ok" {
        return Ok(response.data);
    }
    Err(response
        .data
        .get("error")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| format!("daemon rejected {operation}: {}", response.status)))
}

/// Submit a pending permission decision through the daemon.
///
/// `Ok(false)` means another attached UI already answered this request.
pub async fn reply_permission(
    workspace: &std::path::Path,
    request_id: &str,
    reply: &str,
) -> Result<bool, String> {
    let response = request(
        "permission.reply",
        Some(&workspace.to_string_lossy()),
        None,
        None,
        None,
        None,
        serde_json::json!({"id": request_id, "reply": reply}),
    )
    .await?;
    match response.status.as_str() {
        "ok" => Ok(true),
        "stale" => Ok(false),
        status => Err(response
            .data
            .get("error")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("daemon rejected permission.reply: {status}"))),
    }
}

/// Answer or cancel a pending question through the daemon.
///
/// `Ok(false)` means another attached UI already answered this question.
pub async fn answer_interaction(
    workspace: &std::path::Path,
    request_id: &str,
    answer: InteractionAnswer,
) -> Result<bool, String> {
    let response = request(
        "interaction.answer",
        Some(&workspace.to_string_lossy()),
        None,
        None,
        None,
        None,
        serde_json::json!({"id": request_id, "outcome": answer}),
    )
    .await?;
    match response.status.as_str() {
        "ok" => Ok(true),
        "stale" => Ok(false),
        status => Err(response
            .data
            .get("error")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("daemon rejected interaction.answer: {status}"))),
    }
}

#[cfg(unix)]
pub async fn follow<F>(
    workspace: &std::path::Path,
    mode: &str,
    session: &str,
    after: i64,
    on_update: F,
) -> Result<i64, String>
where
    F: FnMut(&str, &serde_json::Value) -> bool,
{
    use tokio::net::UnixStream;
    let path = socket_path();
    let stream = UnixStream::connect(&path)
        .await
        .map_err(|err| format!("picogent daemon is not available at {}: {err}", path.display()))?;
    follow_on_stream(stream, workspace, mode, session, after, on_update).await
}

#[cfg(windows)]
pub async fn follow<F>(
    workspace: &std::path::Path,
    mode: &str,
    session: &str,
    after: i64,
    on_update: F,
) -> Result<i64, String>
where
    F: FnMut(&str, &serde_json::Value) -> bool,
{
    use tokio::net::windows::named_pipe::ClientOptions;
    let name = pipe_name();
    let stream = ClientOptions::new()
        .open(&name)
        .map_err(|err| format!("picogent daemon is not available at {name}: {err}"))?;
    follow_on_stream(stream, workspace, mode, session, after, on_update).await
}

#[cfg(not(any(unix, windows)))]
pub async fn follow<F>(
    _workspace: &std::path::Path,
    _mode: &str,
    _session: &str,
    _after: i64,
    _on_update: F,
) -> Result<i64, String>
where
    F: FnMut(&str, &serde_json::Value) -> bool,
{
    Err("daemon client is not implemented for this platform yet".to_string())
}

pub async fn follow_on_stream<S, F>(
    mut stream: S,
    workspace: &std::path::Path,
    mode: &str,
    session: &str,
    after: i64,
    mut on_update: F,
) -> Result<i64, String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    F: FnMut(&str, &serde_json::Value) -> bool,
{
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let bytes = serde_json::to_vec(&Request {
        protocol: PROTOCOL_VERSION,
        operation: "session.follow".to_string(),
        workspace: Some(workspace.to_string_lossy().into_owned()),
        mode: Some(mode.to_string()),
        limit: None,
        session: Some(session.to_string()),
        after: Some(after),
        data: serde_json::Value::Null,
        client_config: None,
        client_configs: Vec::new(),
    })
    .map_err(|err| err.to_string())?;
    stream.write_all(&(bytes.len() as u32).to_be_bytes()).await.map_err(|err| err.to_string())?;
    stream.write_all(&bytes).await.map_err(|err| err.to_string())?;

    let mut cursor = after;
    loop {
        let mut length = [0_u8; 4];
        stream.read_exact(&mut length).await.map_err(|err| err.to_string())?;
        let length = u32::from_be_bytes(length) as usize;
        if length == 0 || length > MAX_RESPONSE_BYTES {
            return Err(format!("invalid daemon response frame size {length}"));
        }
        let mut bytes = vec![0; length];
        stream.read_exact(&mut bytes).await.map_err(|err| err.to_string())?;
        let response: Response = serde_json::from_slice(&bytes).map_err(|err| err.to_string())?;
        if response.protocol != PROTOCOL_VERSION {
            return Err(format!(
                "daemon protocol mismatch (server protocol {})",
                response.protocol
            ));
        }
        match response.status.as_str() {
            "error" => {
                return Err(response
                    .data
                    .get("error")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("daemon rejected session.follow")
                    .to_string());
            }
            "attached" => {
                if !on_update(&response.status, &response.data) {
                    return Ok(cursor);
                }
            }
            "replay_event" | "live_event" => {
                if let Some(seq) = response.data.get("seq").and_then(serde_json::Value::as_i64) {
                    cursor = cursor.max(seq);
                }
                if !on_update(&response.status, &response.data) {
                    return Ok(cursor);
                }
            }
            "gap" => {
                let _ = on_update(&response.status, &response.data);
                return Err(format!("session event stream has a gap after sequence {cursor}"));
            }
            status => return Err(format!("unexpected daemon follow status `{status}`")),
        }
    }
}

#[cfg(unix)]
pub async fn run(
    workspace: &std::path::Path,
    mode: &str,
    input: RunRequest,
    format: crate::cli::Format,
) -> Result<(), String> {
    use tokio::net::UnixStream;
    let path = socket_path();
    let input = prepare_run_request(workspace, input).await?;
    let mut last_error = None;
    for attempt in 0..3 {
        match UnixStream::connect(&path).await {
            Ok(stream) => match run_on_stream(stream, workspace, mode, input.clone(), format).await
            {
                Ok(()) => return Ok(()),
                Err(error) => last_error = Some(error),
            },
            Err(error) => {
                last_error = Some(format!(
                    "picogent daemon is not available at {}: {error}",
                    path.display()
                ));
            }
        }
        if attempt < 2 {
            tokio::time::sleep(std::time::Duration::from_millis(100 * (attempt + 1))).await;
        }
    }
    Err(last_error.unwrap_or_else(|| "picogent daemon run failed".to_string()))
}

#[cfg(windows)]
pub async fn run(
    workspace: &std::path::Path,
    mode: &str,
    input: RunRequest,
    format: crate::cli::Format,
) -> Result<(), String> {
    use tokio::net::windows::named_pipe::ClientOptions;
    let name = pipe_name();
    let input = prepare_run_request(workspace, input).await?;
    let mut last_error = None;
    for attempt in 0..3 {
        match ClientOptions::new().open(&name) {
            Ok(stream) => match run_on_stream(stream, workspace, mode, input.clone(), format).await
            {
                Ok(()) => return Ok(()),
                Err(error) => last_error = Some(error),
            },
            Err(error) => {
                last_error = Some(format!("picogent daemon is not available at {name}: {error}"))
            }
        }
        if attempt < 2 {
            tokio::time::sleep(std::time::Duration::from_millis(100 * (attempt + 1))).await;
        }
    }
    Err(last_error.unwrap_or_else(|| "picogent daemon run failed".to_string()))
}

async fn prepare_run_request(
    workspace: &std::path::Path,
    mut input: RunRequest,
) -> Result<RunRequest, String> {
    if !input.text.trim().is_empty() {
        if input.session.is_none() && input.continue_last {
            input.session =
                sessions(workspace, 1).await?.into_iter().next().map(|session| session.id);
            input.continue_last = false;
        }
        if input.session.is_none() {
            input.new_session_id.get_or_insert_with(neurust::id::session);
        }
        input.submission_id.get_or_insert_with(neurust::id::inbox);
    }
    Ok(input)
}

#[cfg(not(any(unix, windows)))]
pub async fn run(
    _workspace: &std::path::Path,
    _mode: &str,
    _input: RunRequest,
    _format: crate::cli::Format,
) -> Result<(), String> {
    Err("daemon client is not implemented for this platform yet".to_string())
}

pub async fn run_on_stream<S>(
    mut stream: S,
    workspace: &std::path::Path,
    mode: &str,
    input: RunRequest,
    format: crate::cli::Format,
) -> Result<(), String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let request = Request {
        protocol: PROTOCOL_VERSION,
        operation: "session.run".to_string(),
        workspace: Some(workspace.to_string_lossy().into_owned()),
        mode: Some(mode.to_string()),
        limit: None,
        session: None,
        after: None,
        data: serde_json::to_value(input).map_err(|err| err.to_string())?,
        client_config: Some(crate::config_model::ConfigWalk::client_snapshot(
            &crate::identity::identity(),
            workspace,
        )?),
        client_configs: Vec::new(),
    };
    let bytes = serde_json::to_vec(&request).map_err(|err| err.to_string())?;
    if bytes.is_empty() || bytes.len() > MAX_REQUEST_BYTES {
        return Err(format!("run request exceeds maximum size of {MAX_REQUEST_BYTES} bytes"));
    }
    stream.write_all(&(bytes.len() as u32).to_be_bytes()).await.map_err(|err| err.to_string())?;
    stream.write_all(&bytes).await.map_err(|err| err.to_string())?;

    let mut session_id = None;
    let mut turn_error = None;
    loop {
        let mut length = [0_u8; 4];
        stream.read_exact(&mut length).await.map_err(|err| err.to_string())?;
        let length = u32::from_be_bytes(length) as usize;
        if length == 0 || length > MAX_RESPONSE_BYTES {
            return Err(format!("invalid daemon response frame size {length}"));
        }
        let mut bytes = vec![0; length];
        stream.read_exact(&mut bytes).await.map_err(|err| err.to_string())?;
        let response: Response = serde_json::from_slice(&bytes).map_err(|err| err.to_string())?;
        if response.protocol != PROTOCOL_VERSION {
            return Err(format!(
                "daemon protocol mismatch (server protocol {})",
                response.protocol
            ));
        }
        match response.status.as_str() {
            "started" => {
                session_id =
                    response.data.get("session_id").and_then(|v| v.as_str()).map(str::to_string);
                if format == crate::cli::Format::Default {
                    eprintln!("session {}", session_id.as_deref().unwrap_or("?"));
                    if let Some(model) = response.data.get("model").and_then(|v| v.as_str()) {
                        eprintln!("model   {model}");
                    }
                    if let Some(agent) = response.data.get("agent").and_then(|v| v.as_str()) {
                        eprintln!("agent   {agent}");
                    }
                    if response.data.get("deny_note").and_then(|v| v.as_bool()) == Some(true) {
                        eprintln!(
                            "note    tool permissions default to deny in headless mode; pass --auto or --yolo to allow them"
                        );
                    }
                    eprintln!();
                }
            }
            "event" => {
                render_remote_event(&response.data, format);
            }
            "finished" => {
                if session_id.is_none() {
                    session_id = response
                        .data
                        .get("session_id")
                        .and_then(|v| v.as_str())
                        .map(str::to_string);
                }
                break;
            }
            "error" => {
                turn_error = response
                    .data
                    .get("error")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string);
                if session_id.is_none() {
                    return Err(
                        turn_error.unwrap_or_else(|| "daemon could not start the run".to_string())
                    );
                }
                break;
            }
            status => return Err(format!("unexpected daemon run status `{status}`")),
        }
    }

    if let Some(id) = session_id {
        let transcript = session(workspace, &id).await?;
        render_remote_transcript(&transcript, format)?;
    }
    if let Some(error) = turn_error {
        return Err(error);
    }
    Ok(())
}

fn render_remote_event(event: &serde_json::Value, format: crate::cli::Format) {
    match format {
        crate::cli::Format::Silent => {}
        crate::cli::Format::Json => println!("{}", event),
        crate::cli::Format::Default => crate::commands::run::render_serialized_event(event),
        _ => {}
    }
}

fn render_remote_transcript(
    data: &serde_json::Value,
    format: crate::cli::Format,
) -> Result<(), String> {
    let session = &data["session"];
    let messages = data["messages"].as_array().cloned().unwrap_or_default();
    match format {
        crate::cli::Format::Json => {
            let messages: Vec<_> = messages
                .into_iter()
                .map(|message| {
                    serde_json::json!({
                        "sessionID": message["id"],
                        "role": message["role"],
                        "created": message["created"],
                        "parts": message["parts"],
                    })
                })
                .collect();
            println!(
                "{}",
                serde_json::to_string_pretty(
                    &serde_json::json!({"session": session, "messages": messages})
                )
                .map_err(|err| err.to_string())?
            );
        }
        crate::cli::Format::Default if !session.is_null() => {
            eprintln!(
                "\nsession {} · {} in · {} out · ${:.4}",
                session["id"].as_str().unwrap_or("?"),
                session["tokens"]["input"].as_u64().unwrap_or(0),
                session["tokens"]["output"].as_u64().unwrap_or(0),
                session["cost"].as_f64().unwrap_or(0.0)
            );
        }
        crate::cli::Format::Default => {}
        _ => {}
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
pub async fn serve_owned(_exit_on_stdin_close: bool) -> Result<(), String> {
    Err("the daemon server is not implemented for this platform yet".to_string())
}

#[cfg(not(any(unix, windows)))]
pub async fn status() -> Result<(), String> {
    Err("the daemon client is not implemented for this platform yet".to_string())
}

#[cfg(not(any(unix, windows)))]
pub async fn stop() -> Result<(), String> {
    Err("the daemon client is not implemented for this platform yet".to_string())
}

#[cfg(not(any(unix, windows)))]
async fn probe() -> Result<Response, String> {
    Err("the daemon client is not implemented for this platform yet".to_string())
}
