//! Per-user state, runtime, and scheduler ownership.

use super::workspace::WorkspaceHostRegistry;
use super::{
    StoredWorkspaceConfig, TaskSnapshot, canonical_workspace_path, permission_mode,
    same_task_configuration, task_definitions, task_run_status_rows, task_snapshot_from_generation,
    task_status_rows, verified_worker_backend_status,
};
#[cfg(unix)]
use super::{prepare_user_state_directory, verify_workspace_owner};
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;

const WORKSPACE_SHUTDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const WORKSPACE_SHUTDOWN_STAGE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

#[cfg(unix)]
pub(super) async fn shutdown_user_hosts(hosts: Vec<Arc<UserHost>>) {
    let mut shutdowns = tokio::task::JoinSet::new();
    for host in hosts {
        shutdowns.spawn(async move { host.shutdown_workspaces().await });
    }
    let drained = tokio::time::timeout(WORKSPACE_SHUTDOWN_TIMEOUT, async {
        while let Some(result) = shutdowns.join_next().await {
            if let Err(error) = result {
                tracing::warn!(target: "picogent::daemon", %error, "user host shutdown task failed");
            }
        }
    })
    .await
    .is_ok();
    if !drained {
        tracing::warn!(
            target: "picogent::daemon",
            "user hosts exceeded the shared workspace shutdown deadline; aborting remaining cleanup tasks"
        );
        shutdowns.abort_all();
        while shutdowns.join_next().await.is_some() {}
    }
}

async fn bounded_shutdown_stage<F: Future>(
    shutdown_deadline: tokio::time::Instant,
    stage_budget: std::time::Duration,
    future: F,
) -> Option<F::Output> {
    let stage_deadline = (tokio::time::Instant::now() + stage_budget).min(shutdown_deadline);
    tokio::time::timeout_at(stage_deadline, future).await.ok()
}

async fn shutdown_workspace_runtime(runtime: &crate::runtime::Runtime) -> Result<(), String> {
    let shutdown_deadline = tokio::time::Instant::now() + WORKSPACE_SHUTDOWN_TIMEOUT;
    let mut errors = Vec::new();

    if bounded_shutdown_stage(
        shutdown_deadline,
        WORKSPACE_SHUTDOWN_STAGE_TIMEOUT,
        runtime.shutdown_background_tasks(),
    )
    .await
    .is_none()
    {
        errors.push("workspace background tasks exceeded their shutdown deadline".to_owned());
    }

    for session in runtime.sessions(usize::MAX) {
        match bounded_shutdown_stage(
            shutdown_deadline,
            WORKSPACE_SHUTDOWN_STAGE_TIMEOUT,
            runtime.manager.interrupt(&session.id),
        )
        .await
        {
            Some(Ok(())) => {}
            Some(Err(error)) => {
                tracing::debug!(%error, session = %session.id, "workspace revoke could not interrupt session");
            }
            None => errors.push(format!(
                "session {} interrupt exceeded the workspace shutdown deadline",
                session.id
            )),
        }
    }

    if bounded_shutdown_stage(
        shutdown_deadline,
        WORKSPACE_SHUTDOWN_STAGE_TIMEOUT,
        runtime.manager.shutdown(),
    )
    .await
    .is_none()
    {
        errors.push("runtime manager exceeded its shutdown deadline".to_owned());
    }

    for session in runtime.sessions(usize::MAX) {
        match bounded_shutdown_stage(
            shutdown_deadline,
            WORKSPACE_SHUTDOWN_STAGE_TIMEOUT,
            runtime.manager.await_idle_timeout(&session.id, WORKSPACE_SHUTDOWN_STAGE_TIMEOUT),
        )
        .await
        {
            Some(Ok(())) => {}
            Some(Err(error)) => {
                errors.push(format!("session {} did not stop: {error}", session.id));
            }
            None => errors
                .push(format!("session {} exceeded the workspace shutdown deadline", session.id)),
        }
    }

    match bounded_shutdown_stage(
        shutdown_deadline,
        WORKSPACE_SHUTDOWN_STAGE_TIMEOUT,
        runtime.shutdown_sandbox_services(),
    )
    .await
    {
        Some(Ok(())) => {}
        Some(Err(error)) => errors.push(format!("sandbox service cleanup failed: {error}")),
        None => errors.push("sandbox service cleanup exceeded its shutdown deadline".to_owned()),
    }

    if errors.is_empty() { Ok(()) } else { Err(errors.join("; ")) }
}

/// State and resource ownership for one authenticated OS user. Per-user mode
/// constructs one host; the system daemon keeps one host per admitted UID.
pub(super) struct UserHost {
    pub(super) identity: Arc<neurust::Identity>,
    pub(super) owner_uid: Option<u32>,
    pub(super) store: Arc<neurust_store::Store>,
    pub(super) workspace_hosts: WorkspaceHostRegistry,
    pub(super) revoked_workspaces: tokio::sync::Mutex<std::collections::HashSet<PathBuf>>,
    pub(super) workspace_configs:
        tokio::sync::Mutex<std::collections::HashMap<PathBuf, crate::config_model::ConfigSnapshot>>,
    pub(super) credential_broker:
        tokio::sync::Mutex<Option<Arc<crate::credential_broker::BrokerClient>>>,
    pub(super) tasks: tokio::sync::RwLock<TaskSnapshot>,
}

/// Identity captured from the operating system on an accepted IPC connection.
/// It is deliberately not serializable and never comes from `Request`.
#[cfg(unix)]
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) struct PrincipalId(pub(super) u32);

/// Per-user state table used by the system service. Every value owns a distinct
/// store, scheduler snapshot, runtime cache, and workspace event streams.
#[cfg(unix)]
pub(super) struct UserHostRegistry {
    state_root: PathBuf,
    states: tokio::sync::Mutex<
        std::collections::HashMap<PrincipalId, Arc<tokio::sync::OnceCell<Arc<UserHost>>>>,
    >,
}

#[cfg(unix)]
impl UserHostRegistry {
    pub(super) fn new(state_root: PathBuf) -> Self {
        Self { state_root, states: tokio::sync::Mutex::default() }
    }

    pub(super) async fn state_for(
        &self,
        principal: PrincipalId,
        home: PathBuf,
    ) -> Result<(Arc<UserHost>, bool), String> {
        let state_slot = {
            let mut states = self.states.lock().await;
            Arc::clone(
                states.entry(principal).or_insert_with(|| Arc::new(tokio::sync::OnceCell::new())),
            )
        };
        let mut created = false;
        let state = state_slot
            .get_or_try_init(|| async {
                let user_root = self.state_root.join("users").join(principal.0.to_string());
                prepare_user_state_directory(&self.state_root, &user_root)?;
                let identity = Arc::new(crate::identity::system_user_identity_at(home, user_root));
                let state = Arc::new(UserHost::new_with_principal(identity, Some(principal.0))?);
                created = true;
                Ok::<_, String>(state)
            })
            .await?;
        Ok((Arc::clone(state), created))
    }

    pub(super) async fn all(&self) -> Vec<Arc<UserHost>> {
        self.states.lock().await.values().filter_map(|slot| slot.get().cloned()).collect()
    }
}

impl UserHost {
    pub(super) async fn shutdown_workspaces(&self) {
        let shutdown_deadline = tokio::time::Instant::now() + WORKSPACE_SHUTDOWN_TIMEOUT;
        let runtimes = self
            .workspace_hosts
            .all()
            .await
            .iter()
            .filter_map(|host| host.runtime.get().cloned())
            .collect::<Vec<_>>();
        for runtime in runtimes {
            if bounded_shutdown_stage(
                shutdown_deadline,
                WORKSPACE_SHUTDOWN_STAGE_TIMEOUT,
                runtime.shutdown_background_tasks(),
            )
            .await
            .is_none()
            {
                tracing::warn!(
                    target: "picogent::daemon",
                    workspace = %runtime.cwd.display(),
                    "workspace background tasks exceeded their shutdown deadline"
                );
            }
            if bounded_shutdown_stage(
                shutdown_deadline,
                WORKSPACE_SHUTDOWN_STAGE_TIMEOUT,
                runtime.manager.shutdown(),
            )
            .await
            .is_none()
            {
                tracing::warn!(
                    target: "picogent::daemon",
                    workspace = %runtime.cwd.display(),
                    "runtime shutdown exceeded its deadline; continuing sandbox cleanup"
                );
            }
            match bounded_shutdown_stage(
                shutdown_deadline,
                WORKSPACE_SHUTDOWN_STAGE_TIMEOUT,
                runtime.shutdown_sandbox_services(),
            )
            .await
            {
                Some(Ok(())) => {}
                Some(Err(error)) => tracing::error!(
                    target: "picogent::sandbox",
                    workspace = %runtime.cwd.display(),
                    %error,
                    "failed to stop sandbox services during daemon shutdown"
                ),
                None => {
                    tracing::warn!(
                        target: "picogent::sandbox",
                        workspace = %runtime.cwd.display(),
                        "sandbox cleanup exceeded its shutdown deadline"
                    );
                    break;
                }
            }
        }
    }

    pub(super) fn new() -> Result<Self, String> {
        Self::new_with_identity(Arc::new(crate::identity::identity()))
    }

    pub(super) fn new_with_identity(identity: Arc<neurust::Identity>) -> Result<Self, String> {
        Self::new_with_principal(identity, None)
    }

    pub(super) fn new_with_principal(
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
            workspace_hosts: WorkspaceHostRegistry::default(),
            revoked_workspaces: tokio::sync::Mutex::default(),
            workspace_configs: tokio::sync::Mutex::default(),
            credential_broker: tokio::sync::Mutex::default(),
            tasks: tokio::sync::RwLock::new(tasks),
        })
    }

    pub(super) fn workspace_config_path(&self, workspace: &std::path::Path) -> PathBuf {
        use sha2::Digest;

        let digest = sha2::Sha256::digest(workspace.to_string_lossy().as_bytes());
        let name = digest.iter().map(|byte| format!("{byte:02x}")).collect::<String>();
        self.identity.paths().data_dir.join("workspace-configs").join(format!("{name}.json"))
    }

    pub(super) fn write_workspace_config_snapshot(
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

    pub(super) async fn cache_workspace_config_snapshot(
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

    pub(super) async fn client_config_snapshot(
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

    pub(super) async fn reload_tasks(
        &self,
        source: &str,
    ) -> Result<(u64, usize, Vec<String>), String> {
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

    pub(super) async fn validate_task_sandbox_modes(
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

    pub(super) async fn task_status(&self, source: &str) -> serde_json::Value {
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

    pub(super) async fn runtime(
        &self,
        workspace: &str,
        mode: &str,
    ) -> Result<Arc<crate::runtime::Runtime>, String> {
        let workspace = canonical_workspace_path(workspace)?;
        let gate = self.workspace_hosts.gate_for(&workspace).await;
        let _workspace_gate = gate.read().await;
        self.runtime_locked(&workspace, mode).await
    }

    async fn runtime_locked(
        &self,
        workspace: &PathBuf,
        mode: &str,
    ) -> Result<Arc<crate::runtime::Runtime>, String> {
        if !workspace.is_dir() {
            return Err(format!("{} is not a directory", workspace.display()));
        }
        if self.revoked_workspaces.lock().await.contains(workspace.as_path()) {
            return Err(format!(
                "workspace access is revoked for {}; restore workspace access after its ACL is available",
                workspace.display()
            ));
        }
        #[cfg(unix)]
        if let Some(owner_uid) = self.owner_uid {
            verify_workspace_owner(workspace, owner_uid)?;
        }
        let _ = permission_mode(mode)?;
        let host = self.workspace_hosts.get_or_create(workspace, &self.store).await;
        let store = Arc::clone(&self.store);
        let bus = host.bus.clone();
        let client_snapshot = if self.owner_uid.is_some() {
            self.client_config_snapshot(workspace).await?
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
        let runtime_workspace = host.path.clone();
        let runtime = host
            .runtime
            .get_or_try_init(|| async move {
                let runtime = if let Some(snapshot) = client_snapshot {
                    crate::runtime::Runtime::with_shared_store_and_bus_with_client_snapshot(
                        runtime_workspace.clone(),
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
                        runtime_workspace,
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

    pub(super) async fn reload_workspace(
        &self,
        workspace: &str,
        mode: &str,
        snapshot: Option<crate::config_model::ConfigSnapshot>,
    ) -> Result<neurust::registry::ReloadReport, String> {
        let workspace = canonical_workspace_path(workspace)?;
        let gate = self.workspace_hosts.gate_for(&workspace).await;
        let _workspace_gate = gate.read().await;
        let runtime = self.runtime_locked(&workspace, mode).await?;
        if self.owner_uid.is_some()
            && let Some(snapshot) = snapshot
        {
            let broker = self.credential_broker.lock().await.clone();
            runtime.reload_with_client_snapshot(snapshot, broker).await
        } else {
            runtime.reload().await
        }
    }

    pub(super) async fn revoke_workspace(&self, workspace: &str) -> Result<(), String> {
        let workspace = canonical_workspace_path(workspace)?;
        let gate = self.workspace_hosts.gate_for(&workspace).await;
        let _workspace_gate = gate.write().await;
        if !workspace.is_dir() {
            return Err(format!("{} is not a directory", workspace.display()));
        }
        #[cfg(unix)]
        if let Some(owner_uid) = self.owner_uid {
            verify_workspace_owner(&workspace, owner_uid)?;
        }
        self.revoked_workspaces.lock().await.insert(workspace.clone());

        let host = self.workspace_hosts.get(&workspace).await;
        let runtime = host.as_ref().and_then(|host| host.runtime.get().cloned());
        if let Some(runtime) = runtime {
            shutdown_workspace_runtime(&runtime).await?;
        }

        self.workspace_hosts.remove(&workspace).await;
        Ok(())
    }

    pub(super) async fn restore_workspace(&self, workspace: &str) -> Result<PathBuf, String> {
        let workspace = canonical_workspace_path(workspace)?;
        let gate = self.workspace_hosts.gate_for(&workspace).await;
        let _workspace_gate = gate.write().await;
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
        if let Some(host) = self.workspace_hosts.get(&workspace).await
            && let Some(runtime) = host.runtime.get()
        {
            shutdown_workspace_runtime(runtime).await?;
        }
        self.workspace_hosts.remove(&workspace).await;
        self.revoked_workspaces.lock().await.remove(&workspace);
        Ok(workspace)
    }

    pub(super) async fn restore_task_tool_policies(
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

#[cfg(test)]
mod shutdown_tests {
    use super::bounded_shutdown_stage;
    use std::time::Duration;

    #[tokio::test]
    async fn shutdown_stage_stops_waiting_at_its_deadline() {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(20);
        let result = bounded_shutdown_stage(
            deadline,
            Duration::from_millis(5),
            std::future::pending::<()>(),
        )
        .await;

        assert!(result.is_none());
    }

    #[tokio::test]
    async fn shutdown_stage_completes_before_its_deadline() {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        let result = bounded_shutdown_stage(deadline, Duration::from_secs(1), async { 7 }).await;

        assert_eq!(result, Some(7));
    }
}
