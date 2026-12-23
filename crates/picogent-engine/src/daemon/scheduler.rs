//! Durable scheduling for one daemon-owned user state.

use super::execution::execute_claimed_task;
use super::{UserHost, canonical_workspace_path};
use std::sync::Arc;
use tokio::task::JoinSet;

pub(super) struct TaskSnapshot {
    pub(super) generation: u64,
    pub(super) config: crate::scheduled_tasks::TaskFile,
    pub(super) last_error: Option<String>,
}

pub(super) fn task_definitions(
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

pub(super) fn load_live_task_instructions(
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

pub(super) fn stored_task_from_json(
    source: &str,
) -> Result<crate::scheduled_tasks::StoredTask, String> {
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

pub(super) fn task_status_rows(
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

pub(super) fn freebsd_task_profile_warning(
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

pub(super) fn openbsd_task_profile_warning(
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

pub(super) fn task_run_status_rows(
    runs: Vec<neurust_store::scheduled_tasks::Run>,
) -> Vec<serde_json::Value> {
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

pub(super) fn same_task_configuration(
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

pub(super) fn task_snapshot_from_generation(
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

pub(super) fn task_occurrence_id(task_id: &str, generation: u64, occurrence_utc: i64) -> String {
    format!("task_{task_id}_g{generation}_{occurrence_utc}")
}

pub(super) const TASK_RUN_LEASE_SECONDS: i64 = 30;
pub(super) const TASK_RUN_HEARTBEAT_SECONDS: u64 = 10;
pub(super) const MAX_CONCURRENT_TASK_RUNS_PER_USER_DAEMON: usize = 2;

pub(super) struct Scheduler {
    state: Arc<UserHost>,
    global_slots: Arc<tokio::sync::Semaphore>,
}

impl Scheduler {
    pub(super) fn new(state: Arc<UserHost>, global_slots: Arc<tokio::sync::Semaphore>) -> Self {
        Self { state, global_slots }
    }

    pub(super) async fn run(self, mut shutdown: tokio::sync::watch::Receiver<bool>) {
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
                    match record_due_task_occurrences(&self.state.store, neurust_store::store::now_ms()) {
                        Ok(0) => {}
                        Ok(count) => tracing::info!(target: "picogent::scheduler", count, "recorded due task occurrences"),
                        Err(error) => tracing::error!(target: "picogent::scheduler", %error, "scheduler tick failed"),
                    }
                    launch_claimable_task_runs(&self.state, &mut workers, &shutdown, &self.global_slots);
                }
                result = workers.join_next(), if !workers.is_empty() => {
                    if let Some(Err(error)) = result {
                        tracing::error!(target: "picogent::scheduler", %error, "scheduled task worker panicked");
                    }
                }
            }
        }

        // Every active run observes shutdown and persists a terminal or
        // uncertain outcome before the scheduler relinquishes ownership.
        while let Some(result) = workers.join_next().await {
            if let Err(error) = result {
                tracing::error!(target: "picogent::scheduler", %error, "scheduled task worker did not stop cleanly");
            }
        }
    }
}

/// Record due work and advance each cursor in the same durable transaction.
pub(super) fn record_due_task_occurrences(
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

pub(super) fn launch_claimable_task_runs(
    state: &Arc<UserHost>,
    workers: &mut JoinSet<()>,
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
