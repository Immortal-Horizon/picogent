//! Linux executor for the closed Neurust worker protocol.
//!
//! This module is the only path from an admitted tool call to a supervised
//! worker process. Unsupported hosts keep Neurust's fail-closed compatibility
//! executor.

use crate::egress_broker::{self, ExecutionGrant};
use crate::worker_sandbox::ToolExecutionRoute;
use crate::worker_sandbox::admitted_worker_cwd;
use crate::worker_sandbox::append_cleanup_failure;
use crate::worker_sandbox::execution_route;
use crate::worker_sandbox::{
    BrokerSocket, CgroupLease, GatedWorker, VerifiedBubblewrap, VerifiedWorker, WorkerLimits,
    WorkspaceGrant, bubblewrap_arguments, bubblewrap_browser_brokered_arguments,
    bubblewrap_browser_direct_arguments, bubblewrap_checkpoint_arguments,
    bubblewrap_git_status_arguments, bubblewrap_mcp_arguments, bubblewrap_shell_job_arguments,
    spawn_gated, unsandboxed_worker_arguments,
};
use futures_util::future::BoxFuture;
use neurust::error::Error;
use neurust::sandbox::{
    SandboxAttestation, SandboxBackend, SandboxCallAttestation, SandboxCallRequirements,
    SandboxControl, SandboxLaunchSpec, SandboxRequirements, SandboxWorkerKind, SandboxWorkerLease,
    SandboxedWorker,
};
use neurust::tool::worker::{
    CapabilityManifest, McpCallScope, McpServerSpec, PROTOCOL_VERSION, WorkerOutcome,
    WorkerRequest, WorkspaceAccess, read_mcp_response, read_response, write_mcp_request,
    write_request,
};
use neurust::tool::{
    ApprovedExternalPath, NetworkDestination, Tool, ToolContext, ToolExecutionCapabilities,
    ToolExecutor, ToolOutput,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::net::UnixListener;
use tokio::task::JoinSet;

pub(crate) struct LinuxSandboxExecutor {
    bubblewrap: tokio::sync::OnceCell<VerifiedBubblewrap>,
    containers: Arc<crate::container_sandbox::ContainerRegistry>,
    lsp_workers: Arc<tokio::sync::Mutex<HashMap<String, PersistentLspWorker>>>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) struct LspServerHealth {
    pub session_id: String,
    pub workspace: String,
    pub server: String,
    pub sessions: Vec<String>,
    pub state: String,
    pub requests: u64,
    pub failures: u64,
    pub capabilities: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

struct PersistentLspWorker {
    lease: Option<SandboxWorkerLease>,
    health: LspServerHealth,
    sessions: std::collections::HashSet<String>,
}

/// Zij Agent's Linux backend binds the generic SDK lease to the daemon-owned
/// permission snapshot and its attested Bubblewrap or Off worker profile.
struct LinuxSandboxBackend<'a> {
    executor: &'a LinuxSandboxExecutor,
    tool: String,
}

struct LinuxSandboxedWorker {
    attestation: SandboxAttestation,
    kind: SandboxWorkerKind,
    worker_id: String,
    session_id: String,
    tool: String,
    process: Option<GatedWorker>,
    stdin: tokio::process::ChildStdin,
    stdout: tokio::process::ChildStdout,
    broker_control: BrokerControl,
    broker_task: Option<tokio::task::JoinHandle<Result<(), String>>>,
    broker_endpoint: Option<BrokerEndpoint>,
    stderr_task: Option<tokio::task::JoinHandle<()>>,
}

struct FormatAfterWrite<'a> {
    tool: &'a dyn Tool,
    context: &'a ToolContext,
    input: &'a Value,
    request: &'a WorkerRequest,
    config: neurust::config::FormatterConfig,
    output: ToolOutput,
    deadline: tokio::time::Instant,
}

fn require_checkpoint_hardlink_approval(
    workspace_root: &Path,
    approved_paths: &[String],
) -> Result<(), String> {
    let hardlinks = crate::worker_sandbox::workspace_hardlinks(workspace_root)?
        .into_iter()
        .map(|path| {
            path.into_os_string().into_string().map_err(|_| {
                "workspace has a non-UTF-8 hard-linked path; remove it before writing".to_owned()
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    if !hardlinks.is_empty() && hardlinks.as_slice() != approved_paths {
        let paths = serde_json::to_string(&hardlinks)
            .map_err(|error| format!("cannot encode hard-link warning: {error}"))?;
        return Err(format!(
            "{}{paths}",
            zij_protocol::checkpoints::HARDLINK_OVERRIDE_REQUIRED_PREFIX
        ));
    }
    Ok(())
}

fn require_checkpoint_git_dir_approval(
    workspace_root: &Path,
    approved_git_dir: Option<&str>,
) -> Result<Option<PathBuf>, String> {
    let external = crate::checkpoints::external_git_common_dir(workspace_root)?;
    match (external, approved_git_dir) {
        (Some(path), Some(approved)) if path.to_str() == Some(approved) => Ok(Some(path)),
        (Some(path), _) => {
            let Some(path) = path.to_str() else {
                return Err("external Git directory is not valid UTF-8 and cannot be approved".to_owned());
            };
            let payload = serde_json::to_string(path)
                .map_err(|error| format!("cannot encode Git metadata approval request: {error}"))?;
            Err(format!("{}{payload}", zij_protocol::checkpoints::EXTERNAL_GIT_APPROVAL_REQUIRED_PREFIX))
        }
        (None, Some(_)) => Err(
            "approved external Git directory changed or no longer exists; retry the checkpoint operation"
                .to_owned(),
        ),
        (None, None) => Ok(None),
    }
}

fn checkpoint_approvals(
    operation: &zij_protocol::checkpoints::Operation,
) -> &zij_protocol::checkpoints::WriteApprovals {
    match operation {
        zij_protocol::checkpoints::Operation::Create { approvals, .. }
        | zij_protocol::checkpoints::Operation::List { approvals }
        | zij_protocol::checkpoints::Operation::Apply { approvals, .. } => approvals,
    }
}

impl LinuxSandboxExecutor {
    pub(crate) fn new() -> Self {
        Self {
            bubblewrap: tokio::sync::OnceCell::new(),
            containers: Arc::new(crate::container_sandbox::ContainerRegistry::default()),
            lsp_workers: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
        }
    }

    pub(crate) async fn lsp_health(
        &self,
        workspace: Option<&Path>,
        session_id: Option<&str>,
    ) -> Vec<LspServerHealth> {
        let workers = self.lsp_workers.lock().await;
        workers
            .values()
            .filter(|worker| {
                workspace
                    .is_none_or(|workspace| worker.health.workspace == workspace.to_string_lossy())
                    && session_id.is_none_or(|session| worker.sessions.contains(session))
            })
            .map(|worker| worker.health.clone())
            .collect()
    }

    async fn stop_lsp_workers(&self, session_id: Option<&str>) -> Result<(), String> {
        let mut workers = self.lsp_workers.lock().await;
        let keys = workers.keys().cloned().collect::<Vec<_>>();
        let mut first_error = None;
        for key in keys {
            if let Some(worker) = workers.get_mut(&key) {
                if let Some(session_id) = session_id {
                    worker.sessions.remove(session_id);
                    worker.health.sessions = worker.sessions.iter().cloned().collect();
                    worker.health.sessions.sort();
                    if !worker.sessions.is_empty() {
                        continue;
                    }
                }
                if let Some(mut lease) = worker.lease.take()
                    && let Err(error) = lease.stop().await
                {
                    first_error.get_or_insert(error);
                }
                worker.health.state = "stopped".to_owned();
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    pub(crate) async fn reset_lsp_workers(&self) -> Result<(), String> {
        self.stop_lsp_workers(None).await?;
        self.lsp_workers.lock().await.clear();
        Ok(())
    }

    async fn bubblewrap(&self) -> Result<&VerifiedBubblewrap, String> {
        self.bubblewrap.get_or_try_init(VerifiedBubblewrap::discover_and_verify).await
    }

    pub(crate) async fn execute_user_worker_request(
        &self,
        tool: &str,
        mut request: WorkerRequest,
    ) -> Result<neurust::tool::worker::WorkerResponse, String> {
        if tool.is_empty() || request.tool.id.is_empty() {
            return Err("user worker request has no tool identity".into());
        }
        if request.tool.id == zij_tools::worker::SHELL
            && request.input.get("background").and_then(Value::as_bool).unwrap_or(false)
        {
            return Err(
                "background shell jobs are unavailable through the system daemon until job supervision is user-owned".into(),
            );
        }
        let admitted_workspace = request
            .capabilities
            .workspace_origin
            .as_deref()
            .ok_or_else(|| "user worker request has no workspace root".to_owned())?;
        let workspace_root = Self::validate_user_workspace(admitted_workspace)?;
        if admitted_workspace != workspace_root {
            return Err("user worker workspace changed after daemon admission".into());
        }
        if matches!(
            request.capabilities.workspace,
            WorkspaceAccess::ReadWrite | WorkspaceAccess::TargetWrite
        ) && !request.capabilities.allow_hardlink_writes
            && let Some(path) = crate::worker_sandbox::first_workspace_hardlink(&workspace_root)?
        {
            return Err(format!(
                "user-owned worker write is blocked because `{}` has multiple hard links",
                path.display()
            ));
        }
        request.capabilities.workspace_origin = Some(workspace_root);
        let pinned_executables = pin_shell_executables(&mut request)?;
        WorkerLimits {
            memory_bytes: request.capabilities.memory_bytes,
            process_count: request.capabilities.process_count,
            timeout: Duration::from_millis(request.capabilities.timeout_ms),
            output_bytes: request.capabilities.output_bytes as usize,
        }
        .validate()?;
        let spec = SandboxLaunchSpec {
            kind: SandboxWorkerKind::Tool {
                session_id: request.session_id.clone(),
                worker: request.tool.clone(),
            },
            capabilities: request.capabilities.clone(),
            executable: std::env::current_exe()
                .map_err(|error| format!("cannot resolve Zij Agent executable: {error}"))?,
            arguments: vec![worker_entrypoint(&request.tool.id).to_owned()],
            environment: Vec::new(),
            executable_paths: pinned_executables,
            working_directory: None,
            allowed_unavailable_controls: linux_browser_unavailable_controls(&request)?,
        };
        let backend = LinuxSandboxBackend { executor: self, tool: tool.to_owned() };
        let mut lease = backend.launch(spec).await?;
        let verified_attestation = lease.attestation().clone();
        let backend_id = backend.backend_id();
        let call_requirements =
            SandboxCallRequirements::for_worker(&request, request.capabilities.egress.clone());
        let verify_call = move |attestation: &SandboxCallAttestation| {
            if attestation.backend_id == backend_id {
                Ok(())
            } else {
                Err("user worker call attests an unexpected backend".to_owned())
            }
        };
        let outcome = lease.execute(&request, &call_requirements, &verify_call).await;
        let cleanup = lease.stop().await;
        let mut response = match outcome {
            Ok(response) => {
                cleanup?;
                response
            }
            Err(error) => {
                return Err(append_cleanup_failure(error, cleanup, "user worker cleanup failed"));
            }
        };
        if let WorkerOutcome::Completed { output } = &mut response.outcome {
            attach_verified_controls(output, &verified_attestation);
        }
        Ok(response)
    }

    #[cfg(unix)]
    #[allow(unsafe_code)]
    fn current_effective_uid() -> u32 {
        // SAFETY: geteuid takes no pointers and returns the caller's effective UID.
        unsafe { libc::geteuid() }
    }

    #[cfg(unix)]
    pub(crate) fn validate_user_workspace(path: &Path) -> Result<PathBuf, String> {
        Self::validate_user_workspace_owner(path, Self::current_effective_uid())
    }

    #[cfg(unix)]
    fn validate_user_workspace_owner(path: &Path, owner_uid: u32) -> Result<PathBuf, String> {
        use std::os::unix::fs::MetadataExt;

        let canonical = path
            .canonicalize()
            .map_err(|error| format!("cannot resolve user worker workspace: {error}"))?;
        let metadata = std::fs::metadata(&canonical)
            .map_err(|error| format!("cannot inspect user worker workspace: {error}"))?;
        if !metadata.is_dir() || metadata.uid() != owner_uid {
            return Err("user worker workspace must be a directory owned by the helper user".into());
        }
        Ok(canonical)
    }

    pub(crate) async fn run_checkpoint(
        &self,
        workspace_root: &Path,
        operation: zij_protocol::checkpoints::Operation,
    ) -> Result<serde_json::Value, String> {
        const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
        let workspace_root = workspace_root
            .canonicalize()
            .map_err(|error| format!("cannot resolve checkpoint workspace: {error}"))?;
        let approvals = checkpoint_approvals(&operation);
        let external_git_dir = require_checkpoint_git_dir_approval(
            &workspace_root,
            approvals.external_git_dir.as_deref(),
        )?;
        let write_operation =
            !matches!(&operation, zij_protocol::checkpoints::Operation::List { .. });
        if write_operation {
            require_checkpoint_hardlink_approval(&workspace_root, &approvals.hardlink_paths)?;
        }
        let git = crate::worker_sandbox::find_executable("git")?
            .canonicalize()
            .map_err(|error| format!("cannot resolve Git executable: {error}"))?;
        let access = if matches!(&operation, zij_protocol::checkpoints::Operation::List { .. }) {
            neurust::tool::worker::WorkspaceAccess::ReadOnly
        } else {
            neurust::tool::worker::WorkspaceAccess::ReadWrite
        };
        let workspace = WorkspaceGrant::from_admitted_path_with_executables(
            &workspace_root,
            access,
            &[],
            &[],
            &[git],
        )?
        .with_checkpoint_git_dir(external_git_dir.as_deref())?;
        let request = serde_json::to_vec(&operation)
            .map_err(|error| format!("cannot encode checkpoint request: {error}"))?;
        if request.len() > 1024 * 1024 {
            return Err("checkpoint request exceeds the size limit".to_owned());
        }
        let limits = WorkerLimits {
            memory_bytes: 256 * 1024 * 1024,
            process_count: 16,
            timeout: Duration::from_secs(30),
            output_bytes: MAX_RESPONSE_BYTES,
        }
        .validate()?;
        let deadline = tokio::time::Instant::now() + limits.timeout;
        let bwrap = tokio::time::timeout_at(deadline, self.bubblewrap())
            .await
            .map_err(|_| "checkpoint timed out during sandbox verification".to_owned())??;
        let worker = VerifiedWorker::current_executable()?;
        let plan = bubblewrap_checkpoint_arguments(bwrap, &worker, &workspace)?;
        let cgroup = CgroupLease::create(limits, &zij_config::paths::state_dir())?;
        let current_git_dir = require_checkpoint_git_dir_approval(
            &workspace_root,
            approvals.external_git_dir.as_deref(),
        )?;
        if current_git_dir != external_git_dir {
            return Err(
                "Git common directory changed after approval; retry the checkpoint operation"
                    .to_owned(),
            );
        }
        if write_operation {
            require_checkpoint_hardlink_approval(&workspace_root, &approvals.hardlink_paths)?;
        }
        let mut process = tokio::time::timeout_at(deadline, spawn_gated(plan, cgroup))
            .await
            .map_err(|_| "checkpoint timed out during sandbox startup".to_owned())??;
        let mut stdin = process
            .take_stdin()
            .ok_or_else(|| "checkpoint worker stdin was not created".to_owned())?;
        let stdout = process
            .take_stdout()
            .ok_or_else(|| "checkpoint worker stdout was not created".to_owned())?;
        let stderr_task =
            process.take_stderr().map(|stream| tokio::spawn(drain_capped(stream, 64 * 1024)));
        let exchange = async {
            use tokio::io::AsyncWriteExt;
            stdin
                .write_all(&request)
                .await
                .map_err(|error| format!("cannot send checkpoint request: {error}"))?;
            drop(stdin);
            let mut response = Vec::with_capacity(16 * 1024);
            stdout
                .take((MAX_RESPONSE_BYTES + 1) as u64)
                .read_to_end(&mut response)
                .await
                .map_err(|error| format!("cannot read checkpoint response: {error}"))?;
            if response.len() > MAX_RESPONSE_BYTES {
                return Err("checkpoint response exceeds the size limit".to_owned());
            }
            Ok::<_, String>(response)
        };
        tokio::pin!(exchange);
        let response = tokio::select! {
            response = &mut exchange => response,
            () = tokio::time::sleep_until(deadline) => Err("checkpoint worker timed out".to_owned()),
        };
        let response = match response {
            Ok(response) => response,
            Err(error) => {
                let error = append_cleanup_failure(
                    error,
                    process.terminate_and_reap().await,
                    "checkpoint worker cleanup failed",
                );
                if let Some(task) = stderr_task {
                    let _ = task.await;
                }
                return Err(error);
            }
        };
        let status = process
            .wait_and_reap(deadline.saturating_duration_since(tokio::time::Instant::now()))
            .await?;
        if let Some(task) = stderr_task {
            let _ = task.await;
        }
        if !status.success() {
            return Err(format!("checkpoint worker exited with {status}"));
        }
        serde_json::from_slice::<Result<serde_json::Value, String>>(&response)
            .map_err(|error| format!("invalid checkpoint worker response: {error}"))?
    }

    pub(crate) async fn shutdown_containers(&self) -> Result<(), String> {
        self.containers.shutdown().await
    }

    #[cfg(target_os = "linux")]
    pub(crate) async fn start_mcp_transport(
        &self,
        config: neurust::config::McpServerConfig,
        workspace_root: &Path,
        default_timeout: Duration,
    ) -> Result<Box<dyn neurust::mcp::transport::Transport>, String> {
        start_mcp_transport(self, config, workspace_root, default_timeout).await
    }

    pub(crate) async fn verify_backend(&self) -> Result<(), String> {
        CgroupLease::create(
            WorkerLimits {
                memory_bytes: 256 * 1024 * 1024,
                process_count: 1,
                timeout: Duration::from_secs(5),
                output_bytes: 1,
            },
            &zij_config::paths::state_dir(),
        )?
        .kill_and_remove()
        .await
    }

    async fn git_status_output(
        &self,
        workspace_root: &Path,
        working_directory: &Path,
    ) -> Option<String> {
        const OUTPUT_LIMIT: usize = 1024 * 1024;
        let git = crate::worker_sandbox::find_executable("git").ok()?.canonicalize().ok()?;
        let workspace_root = workspace_root.canonicalize().ok()?;
        let working_directory = working_directory.canonicalize().ok()?;
        let relative = working_directory.strip_prefix(&workspace_root).ok()?;
        let worker_cwd = Path::new("/workspace").join(relative);
        let workspace = WorkspaceGrant::from_admitted_path_with_executables(
            &workspace_root,
            neurust::tool::worker::WorkspaceAccess::ReadOnly,
            &[],
            &[],
            &[git],
        )
        .ok()?;
        let limits = WorkerLimits {
            memory_bytes: 256 * 1024 * 1024,
            process_count: 1,
            timeout: Duration::from_secs(10),
            output_bytes: OUTPUT_LIMIT,
        }
        .validate()
        .ok()?;
        let bwrap = self.bubblewrap().await.ok()?;
        let plan = bubblewrap_git_status_arguments(bwrap, &workspace, &worker_cwd).ok()?;
        let cgroup = CgroupLease::create(limits, &zij_config::paths::state_dir()).ok()?;
        let mut process = spawn_gated(plan, cgroup).await.ok()?;
        let stdin = process.take_stdin()?;
        drop(stdin);
        let stdout = process.take_stdout()?;
        let stderr_task =
            process.take_stderr().map(|stream| tokio::spawn(drain_capped(stream, 64 * 1024)));
        let mut output = Vec::with_capacity(16 * 1024);
        let read = tokio::time::timeout(
            limits.timeout,
            stdout.take((OUTPUT_LIMIT + 1) as u64).read_to_end(&mut output),
        )
        .await;
        let Ok(Ok(_)) = read else {
            log_worker_cleanup(process.terminate_and_reap().await, "repository context read");
            if let Some(task) = stderr_task {
                let _ = task.await;
            }
            return None;
        };
        if output.len() > OUTPUT_LIMIT {
            log_worker_cleanup(process.terminate_and_reap().await, "repository context output");
            if let Some(task) = stderr_task {
                let _ = task.await;
            }
            return None;
        }
        let status = match process.wait_and_reap(limits.timeout).await {
            Ok(status) => status,
            Err(error) => {
                tracing::error!(target: "zij::sandbox", %error, "repository context worker cleanup failed");
                if let Some(task) = stderr_task {
                    let _ = task.await;
                }
                return None;
            }
        };
        if let Some(task) = stderr_task {
            let _ = task.await;
        }
        status.success().then(|| String::from_utf8_lossy(&output).into_owned())
    }

    async fn execute_persistent_lsp(
        &self,
        tool_name: &str,
        context: &ToolContext,
        request: WorkerRequest,
        pinned_executables: Vec<PathBuf>,
        capabilities: &ToolExecutionCapabilities,
    ) -> Result<ToolOutput, String> {
        let workspace = context
            .workspace_root
            .canonicalize()
            .map_err(|error| format!("cannot resolve LSP workspace: {error}"))?;
        let profile = serde_json::json!({
            "tool": request.tool.config.clone(),
            "capabilities": request.capabilities.clone(),
            "executables": pinned_executables.clone(),
        });
        let profile = serde_json::to_string(&profile)
            .map_err(|error| format!("cannot fingerprint LSP worker profile: {error}"))?;
        let key = format!("{}|{}|{profile}", workspace.display(), request.tool.id);
        let caller_session_id = request.session_id.clone();
        let lease_session_id = format!("lsp:{}:{}", workspace.display(), request.tool.id);
        let mut worker_request = request.clone();
        worker_request.session_id = lease_session_id.clone();
        let mut workers = self.lsp_workers.lock().await;
        let stale_keys =
            workers.keys().filter(|existing| existing.as_str() != key).cloned().collect::<Vec<_>>();
        for stale_key in stale_keys {
            let mut stop = None;
            let mut remove = false;
            if let Some(worker) = workers.get_mut(&stale_key) {
                worker.sessions.remove(&caller_session_id);
                worker.health.sessions = worker.sessions.iter().cloned().collect();
                worker.health.sessions.sort();
                if worker.sessions.is_empty() {
                    stop = worker.lease.take();
                    remove = true;
                }
            }
            if let Some(mut lease) = stop
                && let Err(error) = lease.stop().await
            {
                tracing::warn!(target: "zij::lsp", %error, "failed to stop superseded LSP worker");
            }
            if remove {
                workers.remove(&stale_key);
            }
        }
        let entry = workers.entry(key).or_insert_with(|| PersistentLspWorker {
            lease: None,
            health: LspServerHealth {
                session_id: "shared".to_owned(),
                workspace: workspace.to_string_lossy().into_owned(),
                server: request
                    .tool
                    .config
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or(tool_name)
                    .to_owned(),
                sessions: Vec::new(),
                state: "starting".to_owned(),
                requests: 0,
                failures: 0,
                capabilities: Value::Null,
                last_error: None,
            },
            sessions: std::collections::HashSet::new(),
        });
        entry.sessions.insert(caller_session_id);
        entry.health.sessions = entry.sessions.iter().cloned().collect();
        entry.health.sessions.sort();
        if entry.lease.is_none() {
            entry.health.state = "starting".to_owned();
            entry.health.last_error = None;
            let limits = WorkerLimits {
                memory_bytes: request.capabilities.memory_bytes,
                process_count: request.capabilities.process_count,
                timeout: Duration::from_millis(request.capabilities.timeout_ms),
                output_bytes: request.capabilities.output_bytes as usize,
            }
            .validate()?;
            let spec = SandboxLaunchSpec {
                kind: SandboxWorkerKind::Tool {
                    session_id: lease_session_id.clone(),
                    worker: worker_request.tool.clone(),
                },
                capabilities: worker_request.capabilities.clone(),
                executable: std::env::current_exe()
                    .map_err(|error| format!("cannot resolve Zij Agent executable: {error}"))?,
                arguments: vec![worker_entrypoint(&worker_request.tool.id).to_owned()],
                environment: Vec::new(),
                executable_paths: pinned_executables,
                working_directory: None,
                allowed_unavailable_controls: linux_browser_unavailable_controls(&worker_request)?,
            };
            let backend = LinuxSandboxBackend { executor: self, tool: tool_name.to_owned() };
            let deadline = tokio::time::Instant::now() + limits.timeout;
            match tokio::time::timeout_at(deadline, backend.launch(spec)).await {
                Ok(Ok(lease)) => {
                    entry.lease = Some(lease);
                    entry.health.state = "ready".to_owned();
                }
                Ok(Err(error)) => {
                    entry.health.state = "failed".to_owned();
                    entry.health.failures += 1;
                    entry.health.last_error = Some(error.clone());
                    return Err(error);
                }
                Err(_) => {
                    let error = "persistent LSP worker timed out during startup".to_owned();
                    entry.health.state = "failed".to_owned();
                    entry.health.failures += 1;
                    entry.health.last_error = Some(error.clone());
                    return Err(error);
                }
            }
        }
        let lease = entry.lease.as_mut().expect("persistent LSP lease established");
        let call_requirements = SandboxCallRequirements::for_worker(&worker_request, Vec::new());
        let backend_id = "linux.cgroup-v2-worker";
        let verify_call = move |attestation: &SandboxCallAttestation| {
            if attestation.backend_id == backend_id {
                Ok(())
            } else {
                Err("sandbox call attests an unexpected backend".to_owned())
            }
        };
        entry.health.requests += 1;
        let response = lease.execute(&worker_request, &call_requirements, &verify_call).await;
        match response {
            Ok(response) => match response.outcome {
                WorkerOutcome::Completed { output } => {
                    entry.health.state = "ready".to_owned();
                    if let Some(capabilities) = output.metadata.get("capabilities") {
                        entry.health.capabilities = capabilities.clone();
                    }
                    let mut output = output;
                    attach_verified_controls(&mut output, lease.attestation());
                    self.apply_lsp_edit_if_requested(context, request, output, capabilities).await
                }
                WorkerOutcome::Failed { kind, message } => {
                    let error = format!("{kind:?}: {message}");
                    entry.health.state = "degraded".to_owned();
                    entry.health.failures += 1;
                    entry.health.last_error = Some(error.clone());
                    Err(error)
                }
            },
            Err(error) => {
                entry.health.state = "failed".to_owned();
                entry.health.failures += 1;
                entry.health.last_error = Some(error.clone());
                if let Some(mut lease) = entry.lease.take()
                    && let Err(cleanup) = lease.stop().await
                {
                    entry.health.last_error = Some(format!("{error}; cleanup failed: {cleanup}"));
                }
                Err(error)
            }
        }
    }

    async fn apply_lsp_edit_if_requested(
        &self,
        context: &ToolContext,
        request: WorkerRequest,
        mut output: ToolOutput,
        capabilities: &ToolExecutionCapabilities,
    ) -> Result<ToolOutput, String> {
        if !request.input.get("apply").and_then(Value::as_bool).unwrap_or(false) {
            return Ok(output);
        }
        let operation = request.input["operation"].as_str().unwrap_or_default();
        if !matches!(operation, "rename" | "code_actions") {
            return Err("LSP edit application is only available for rename and code_actions".into());
        }
        let edit = output
            .metadata
            .get("workspace_edit")
            .filter(|value| !value.is_null())
            .ok_or_else(|| {
                if output
                    .metadata
                    .get("workspace_edit_count")
                    .and_then(Value::as_u64)
                    .is_some_and(|count| count > 1)
                {
                    "the language server returned multiple workspace edits; provide action_index"
                        .to_owned()
                } else {
                    "the language server returned no applicable workspace edit".to_owned()
                }
            })?
            .clone();
        let approvals = zij_protocol::checkpoints::WriteApprovals {
            hardlink_paths: capabilities
                .approved_hardlink_paths
                .iter()
                .filter_map(|approval| approval.path.to_str().map(str::to_owned))
                .collect(),
            external_git_dir: None,
        };
        let checkpoint = match self
            .run_checkpoint(
                &context.workspace_root,
                zij_protocol::checkpoints::Operation::Create {
                    name: format!("before-lsp-{operation}"),
                    approvals,
                },
            )
            .await
        {
            Ok(checkpoint) => Some(checkpoint),
            Err(error) if error == "there are no workspace changes to checkpoint" => None,
            Err(error) => return Err(format!("LSP edit checkpoint failed: {error}")),
        };
        let changed =
            zij_tools::lsp_protocol::apply_workspace_edit(&context.workspace_root, &edit)?;
        output.metadata["applied_files"] = serde_json::to_value(
            changed.iter().map(|path| path.to_string_lossy().into_owned()).collect::<Vec<_>>(),
        )
        .map_err(|error| error.to_string())?;
        output.metadata["checkpoint"] = checkpoint.map_or_else(
            || serde_json::json!({"state": "clean_workspace"}),
            |value| serde_json::json!({"state": "saved", "value": value}),
        );
        output.text.push_str("\nApplied through the guarded LSP checkpoint path.");
        Ok(output)
    }

    async fn execute_worker(
        &self,
        tool: Arc<dyn Tool>,
        context: &ToolContext,
        input: Value,
        capabilities: ToolExecutionCapabilities,
    ) -> Result<ToolOutput, String> {
        crate::worker_sandbox::verify_hardlink_write_snapshot(
            tool.as_ref(),
            context,
            &input,
            &capabilities,
        )?;
        if tool.worker_spec().is_some_and(|spec| spec.id == zij_tools::worker::SHELL)
            && input.get("background").and_then(Value::as_bool).unwrap_or(false)
        {
            return self.start_background_shell(tool, context, input, capabilities).await;
        }
        let execution_id = format!("exec_{}", neurust::id::ascending());
        let mut request = capabilities.worker_request(
            tool.as_ref(),
            input,
            neurust::tool::WorkerCallIdentity {
                execution_id: execution_id.clone(),
                fence_generation: 1,
                session_id: context.session_id.clone(),
                policy_generation: capabilities.policy_generation,
                call_id: context.call_id.clone(),
            },
        )?;
        if request.capabilities.workspace != WorkspaceAccess::None {
            request.capabilities.workspace_origin = Some(
                context
                    .workspace_root
                    .canonicalize()
                    .map_err(|error| format!("cannot resolve worker workspace: {error}"))?,
            );
        }
        let pinned_executables = pin_shell_executables(&mut request)?;
        if request.tool.id == zij_tools::tool::lsp::WORKER_ID {
            return self
                .execute_persistent_lsp(
                    tool.name(),
                    context,
                    request,
                    pinned_executables,
                    &capabilities,
                )
                .await;
        }
        let formatter_config = if matches!(
            request.tool.id.as_str(),
            zij_tools::worker::WRITE | zij_tools::worker::EDIT | zij_tools::worker::PATCH
        ) {
            request
                .tool
                .config
                .get("formatter")
                .cloned()
                .and_then(|value| {
                    serde_json::from_value::<neurust::config::FormatterConfig>(value).ok()
                })
                .filter(|formatter| !formatter.is_off())
        } else {
            None
        };
        if formatter_config.is_some() {
            request.tool.config["formatter"] =
                serde_json::to_value(neurust::config::FormatterConfig::Disabled)
                    .expect("formatter settings serialize");
        }
        let original_input = request.input.clone();
        let limits = WorkerLimits {
            memory_bytes: request.capabilities.memory_bytes,
            process_count: request.capabilities.process_count,
            timeout: Duration::from_millis(request.capabilities.timeout_ms),
            output_bytes: request.capabilities.output_bytes as usize,
        }
        .validate()?;
        let deadline = tokio::time::Instant::now() + limits.timeout;
        let policy = capabilities.egress_policy(tool.name());
        let broker_egress = if request.capabilities.network_scope.unwrap_or_default()
            == neurust::permission::NetworkScope::BrokeredDestinations
        {
            broker_destinations(&policy, tool.name())
        } else {
            Vec::new()
        };
        let workspace = WorkspaceGrant::from_admitted_path_with_executables(
            &context.workspace_root,
            request.capabilities.workspace,
            &capabilities.approved_external_paths,
            &request.capabilities.sensitive_read_paths,
            &pinned_executables,
        )?;
        request.capabilities.external_workspace_roots = workspace.external_workspace_roots()?;
        if let Some(output) = tool.prepare_worker(context, &request.input, &capabilities).await? {
            return Ok(output);
        }
        drop(workspace);
        crate::worker_sandbox::verify_hardlink_write_snapshot(
            tool.as_ref(),
            context,
            &request.input,
            &capabilities,
        )?;

        let spec = SandboxLaunchSpec {
            kind: SandboxWorkerKind::Tool {
                session_id: request.session_id.clone(),
                worker: request.tool.clone(),
            },
            capabilities: request.capabilities.clone(),
            executable: std::env::current_exe()
                .map_err(|error| format!("cannot resolve Zij Agent executable: {error}"))?,
            arguments: vec![worker_entrypoint(&request.tool.id).to_owned()],
            environment: Vec::new(),
            executable_paths: pinned_executables,
            working_directory: None,
            allowed_unavailable_controls: linux_browser_unavailable_controls(&request)?,
        };
        let backend = LinuxSandboxBackend { executor: self, tool: tool.name().to_owned() };
        let mut lease = tokio::time::timeout_at(deadline, backend.launch(spec))
            .await
            .map_err(|_| "sandbox worker timed out during startup".to_owned())??;
        let verified_attestation = lease.attestation().clone();
        let backend_id = backend.backend_id();
        let call_requirements = SandboxCallRequirements::for_worker(&request, broker_egress);
        let verify_call = move |attestation: &SandboxCallAttestation| {
            if attestation.backend_id == backend_id {
                Ok(())
            } else {
                Err("sandbox call attests an unexpected backend".to_owned())
            }
        };
        let outcome = {
            let exchange = lease.execute(&request, &call_requirements, &verify_call);
            tokio::pin!(exchange);
            tokio::select! {
                response = &mut exchange => response,
                () = tokio::time::sleep_until(deadline) => Err("sandbox worker timed out".to_owned()),
                () = wait_interrupt(context.interrupt.as_deref()) => Err("sandbox worker was cancelled".to_owned()),
            }
        };
        let cleanup = lease.stop().await;
        let response = match outcome {
            Ok(response) => {
                cleanup?;
                response
            }
            Err(error) => {
                return Err(append_cleanup_failure(
                    error,
                    cleanup,
                    "sandbox worker cleanup failed",
                ));
            }
        };
        let output = match response.outcome {
            WorkerOutcome::Completed { mut output } => {
                attach_verified_controls(&mut output, &verified_attestation);
                Ok(output)
            }
            WorkerOutcome::Failed { kind, message } => Err(format!("{kind:?}: {message}")),
        }?;
        let Some(formatter_config) = formatter_config else { return Ok(output) };
        self.format_after_write(FormatAfterWrite {
            tool: tool.as_ref(),
            context,
            input: &original_input,
            request: &request,
            config: formatter_config,
            output,
            deadline,
        })
        .await
    }

    async fn format_after_write(
        &self,
        invocation: FormatAfterWrite<'_>,
    ) -> Result<ToolOutput, String> {
        let FormatAfterWrite { tool, context, input, request, config, mut output, deadline } =
            invocation;
        let workspace_root = context
            .workspace_root
            .canonicalize()
            .map_err(|error| format!("cannot resolve formatter workspace: {error}"))?;
        let mut changed = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for candidate in tool.boundary_paths(context, input) {
            let target = match candidate.canonicalize() {
                Ok(target) if target.starts_with(&workspace_root) && target.is_file() => target,
                _ => continue,
            };
            if !seen.insert(target.clone())
                || zij_tools::tool::formatter::for_path(&config, &target).is_none()
            {
                continue;
            }
            use std::io::{Read, Seek, SeekFrom};
            use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
            let mut target_file = match std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
                .open(&target)
            {
                Ok(file) => file,
                Err(error) => {
                    tracing::warn!(target: "zij::sandbox", %error, "cannot pin formatter target");
                    continue;
                }
            };
            let target_metadata = match target_file.metadata() {
                Ok(metadata) if metadata.is_file() => metadata,
                _ => continue,
            };
            if target_metadata.nlink() > 1 && !request.capabilities.allow_hardlink_writes {
                tracing::warn!(target: "zij::sandbox", "formatter target acquired a hard link without an admitted override");
                continue;
            }
            let mut before = Vec::new();
            if let Err(error) = target_file.read_to_end(&mut before) {
                tracing::warn!(target: "zij::sandbox", %error, "cannot snapshot formatter target");
                continue;
            }
            let relative = match target.strip_prefix(&workspace_root) {
                Ok(relative) => relative.to_path_buf(),
                Err(_) => continue,
            };
            let bom = before.starts_with(&neurust::util::bom::BYTES);
            let mut formatter_request = WorkerRequest {
                protocol: PROTOCOL_VERSION,
                execution_id: format!("fmt_{}", neurust::id::ascending()),
                fence_generation: request.fence_generation,
                session_id: request.session_id.clone(),
                call_id: request.call_id.clone(),
                tool: zij_tools::worker::spec(
                    zij_tools::worker::FORMATTER,
                    serde_json::json!({"config": config}),
                    WorkspaceAccess::TargetWrite,
                    512 * 1024 * 1024,
                    16,
                    2 * 1024 * 1024,
                    30_000,
                    120_000,
                ),
                input: serde_json::json!({
                    "path": relative,
                    "bom": bom,
                }),
                policy_generation: request.policy_generation,
                capabilities: CapabilityManifest {
                    workspace: WorkspaceAccess::TargetWrite,
                    sandbox_mode: request.capabilities.sandbox_mode,
                    network_scope: None,
                    workspace_origin: Some(workspace_root.clone()),
                    external_workspace_roots: Vec::new(),
                    sensitive_read_paths: Vec::new(),
                    allow_hardlink_writes: false,
                    egress: Vec::new(),
                    timeout_ms: request.capabilities.timeout_ms,
                    memory_bytes: request.capabilities.memory_bytes,
                    process_count: request.capabilities.process_count,
                    output_bytes: request.capabilities.output_bytes,
                },
            };
            let pinned_executables = match pin_formatter_executable(
                &mut formatter_request,
                &workspace_root,
            ) {
                Ok(pinned) => pinned,
                Err(error) => {
                    tracing::warn!(target: "zij::sandbox", %error, "formatter executable could not be pinned");
                    continue;
                }
            };
            let (scratch, relative, bom, scratch_target) = match WorkspaceGrant::formatter_scratch(
                &workspace_root,
                &target,
                &pinned_executables,
            ) {
                Ok(grant) => grant,
                Err(error) => {
                    tracing::warn!(target: "zij::sandbox", %error, "formatter scratch setup failed");
                    continue;
                }
            };
            if scratch_target != before {
                tracing::warn!(target: "zij::sandbox", "formatter target changed while its scratch copy was prepared");
                continue;
            }
            formatter_request.input["path"] =
                serde_json::Value::String(relative.to_string_lossy().into_owned());
            formatter_request.input["bom"] = serde_json::Value::Bool(bom);
            let formatter_output = match self
                .run_formatter_worker(formatter_request, &scratch, context, deadline)
                .await
            {
                Ok(output) => output,
                Err(error) => {
                    tracing::warn!(target: "zij::sandbox", %error, "formatter worker failed");
                    continue;
                }
            };
            let Some(name) = formatter_output.metadata.get("formatted").and_then(Value::as_str)
            else {
                continue;
            };
            let Some(content) = formatter_output.metadata.get("content").and_then(Value::as_str)
            else {
                continue;
            };
            let path_metadata = match std::fs::metadata(&target) {
                Ok(metadata) => metadata,
                Err(error) => {
                    tracing::warn!(target: "zij::sandbox", %error, "cannot verify formatter target path");
                    continue;
                }
            };
            let current_metadata = match target_file.metadata() {
                Ok(metadata) => metadata,
                Err(error) => {
                    tracing::warn!(target: "zij::sandbox", %error, "cannot verify pinned formatter target");
                    continue;
                }
            };
            let mut current = Vec::new();
            if target_file.seek(SeekFrom::Start(0)).is_err()
                || target_file.read_to_end(&mut current).is_err()
            {
                continue;
            }
            if current != before
                || path_metadata.dev() != target_metadata.dev()
                || path_metadata.ino() != target_metadata.ino()
                || current_metadata.dev() != target_metadata.dev()
                || current_metadata.ino() != target_metadata.ino()
                || !target.starts_with(&workspace_root)
            {
                tracing::warn!(target: "zij::sandbox", "formatter target changed during the isolated formatting call");
                continue;
            }
            let bytes = content.as_bytes();
            if current.is_empty() && bytes.is_empty() {
                continue;
            }
            if let Err(error) = target_file
                .set_len(0)
                .and_then(|()| target_file.seek(SeekFrom::Start(0)).map(|_| ()))
                .and_then(|()| std::io::Write::write_all(&mut target_file, bytes))
            {
                tracing::warn!(target: "zij::sandbox", %error, "cannot apply formatter output");
                continue;
            }
            changed.push((target, name.to_owned(), content.to_owned()));
        }

        if changed.is_empty() {
            return Ok(output);
        }
        Self::apply_formatter_metadata(&mut output, &changed);
        Ok(output)
    }

    fn apply_formatter_metadata(output: &mut ToolOutput, changed: &[(PathBuf, String, String)]) {
        let mut names = std::collections::BTreeSet::new();
        for (path, name, content) in changed {
            names.insert(name.as_str());
            let normalized = std::fs::canonicalize(path).unwrap_or_else(|_| path.clone());
            if output
                .metadata
                .get("absolutePath")
                .and_then(Value::as_str)
                .map(PathBuf::from)
                .is_some_and(|candidate| {
                    std::fs::canonicalize(&candidate).unwrap_or(candidate) == normalized
                })
            {
                output.metadata["after"] = Value::String(neurust::util::bom::split(content).text);
                output.metadata["formatted"] = Value::String(name.clone());
            }
            if let Some(files) = output.metadata.get_mut("files").and_then(Value::as_array_mut) {
                for file in files {
                    let Some(candidate) = file.get("absolutePath").and_then(Value::as_str) else {
                        continue;
                    };
                    let candidate = PathBuf::from(candidate);
                    if std::fs::canonicalize(&candidate).unwrap_or(candidate) == normalized {
                        file["after"] = Value::String(neurust::util::bom::split(content).text);
                        file["formatted"] = Value::String(name.clone());
                    }
                }
            }
        }
        if changed.len() == 1
            && output
                .metadata
                .get("files")
                .and_then(Value::as_array)
                .is_some_and(|files| files.len() == 1)
        {
            output.metadata["after"] = Value::String(neurust::util::bom::split(&changed[0].2).text);
            output.metadata["formatted"] = Value::String(changed[0].1.clone());
        }
        output.text.push_str(&format!(
            "\nReformatted by {} in an isolated worker.",
            names.into_iter().collect::<Vec<_>>().join(", ")
        ));
    }

    async fn run_formatter_worker(
        &self,
        request: WorkerRequest,
        workspace: &WorkspaceGrant,
        context: &ToolContext,
        deadline: tokio::time::Instant,
    ) -> Result<ToolOutput, String> {
        let limits = WorkerLimits {
            memory_bytes: request.capabilities.memory_bytes,
            process_count: request.capabilities.process_count,
            timeout: Duration::from_millis(request.capabilities.timeout_ms),
            output_bytes: request.capabilities.output_bytes as usize,
        }
        .validate()?;
        let execution_id = request.execution_id.clone();
        let endpoint = create_broker_listener(&execution_id)?;
        let broker = BrokerSocket::verify(&endpoint.socket_path)?;
        let worker = VerifiedWorker::current_executable()?;
        let bwrap = tokio::time::timeout_at(deadline, self.bubblewrap())
            .await
            .map_err(|_| "formatter sandbox verification timed out".to_owned())??;
        let plan = bubblewrap_arguments(bwrap, &worker, workspace, &broker)?;
        let cgroup = CgroupLease::create(limits, &zij_config::paths::state_dir())?;
        let mut process = tokio::time::timeout_at(deadline, spawn_gated(plan, cgroup))
            .await
            .map_err(|_| "formatter worker startup timed out".to_owned())??;
        let attestation = match attest_linux_worker(&request, limits, &[]) {
            Ok(attestation) => attestation,
            Err(error) => {
                return Err(append_cleanup_failure(
                    error,
                    process.terminate_and_reap().await,
                    "formatter worker cleanup failed after attestation rejection",
                ));
            }
        };
        let stdin = process
            .take_stdin()
            .ok_or_else(|| "formatter worker stdin was not created".to_owned())?;
        let stdout = process
            .take_stdout()
            .ok_or_else(|| "formatter worker stdout was not created".to_owned())?;
        let stderr = process.take_stderr();
        let stderr_task = stderr.map(|stream| tokio::spawn(drain_capped(stream, 64 * 1024)));
        let exchange = async {
            let mut stdin = stdin;
            let mut stdout = stdout;
            write_request(&mut stdin, &request).await?;
            drop(stdin);
            read_response(&mut stdout, &request).await
        };
        tokio::pin!(exchange);
        let result = tokio::select! {
            response = &mut exchange => response,
            () = tokio::time::sleep_until(deadline) => Err("formatter worker timed out".to_owned()),
            () = wait_interrupt(context.interrupt.as_deref()) => Err("formatter worker was cancelled".to_owned()),
        };
        let response = match result {
            Ok(response) => response,
            Err(mut error) => {
                error = append_cleanup_failure(
                    error,
                    process.terminate_and_reap().await,
                    "formatter worker cleanup failed",
                );
                if let Some(task) = stderr_task {
                    let _ = task.await;
                }
                return Err(error);
            }
        };
        let status = process
            .wait_and_reap(deadline.saturating_duration_since(tokio::time::Instant::now()))
            .await?;
        if let Some(task) = stderr_task {
            let _ = task.await;
        }
        if !status.success() {
            return Err(format!("formatter worker exited with status {status}"));
        }
        match response.outcome {
            WorkerOutcome::Completed { mut output } => {
                attach_verified_controls(&mut output, &attestation);
                Ok(output)
            }
            WorkerOutcome::Failed { kind, message } => Err(format!("{kind:?}: {message}")),
        }
    }

    async fn start_background_shell(
        &self,
        tool: Arc<dyn Tool>,
        context: &ToolContext,
        input: Value,
        capabilities: ToolExecutionCapabilities,
    ) -> Result<ToolOutput, String> {
        let shell = context
            .shell
            .clone()
            .ok_or_else(|| "background execution needs a daemon shell registry".to_owned())?;
        let execution_id = format!("job_{}", neurust::id::ascending());
        let mut request = capabilities.worker_request(
            tool.as_ref(),
            input.clone(),
            neurust::tool::WorkerCallIdentity {
                execution_id: execution_id.clone(),
                fence_generation: 1,
                session_id: context.session_id.clone(),
                policy_generation: capabilities.policy_generation,
                call_id: context.call_id.clone(),
            },
        )?;
        let workspace_root = context
            .workspace_root
            .canonicalize()
            .map_err(|error| format!("cannot resolve shell workspace: {error}"))?;
        if request.capabilities.workspace != WorkspaceAccess::None {
            request.capabilities.workspace_origin = Some(workspace_root.clone());
        }
        let workdir = tool
            .boundary_path(context, &input)
            .ok_or_else(|| "background shell has no admitted working directory".to_owned())?
            .canonicalize()
            .map_err(|error| format!("cannot resolve background shell cwd: {error}"))?;
        let worker_cwd =
            admitted_worker_cwd(&workspace_root, &workdir, &capabilities.approved_external_paths)?;
        let execution_cwd =
            if request.capabilities.sandbox_mode == neurust::permission::SandboxMode::Off {
                workdir.clone()
            } else {
                worker_cwd
            };
        request.input["cwd"] = Value::String(execution_cwd.to_string_lossy().into_owned());
        let pinned_executables = pin_shell_executables(&mut request)?;
        let limits = WorkerLimits {
            memory_bytes: request.capabilities.memory_bytes,
            process_count: request.capabilities.process_count,
            timeout: Duration::from_millis(request.capabilities.timeout_ms),
            output_bytes: request.capabilities.output_bytes as usize,
        }
        .validate()?;
        let policy = capabilities.egress_policy(tool.name());
        let broker_egress = broker_destinations(&policy, tool.name());
        let mut endpoint = create_broker_listener(&execution_id)?;
        let broker = BrokerSocket::verify(&endpoint.socket_path)?;
        let workspace = WorkspaceGrant::from_admitted_path_with_executables(
            &workspace_root,
            request.capabilities.workspace,
            &capabilities.approved_external_paths,
            &request.capabilities.sensitive_read_paths,
            &pinned_executables,
        )?;
        request.capabilities.external_workspace_roots = workspace.external_workspace_roots()?;
        let worker = VerifiedWorker::current_executable()?;
        let plan = if request.capabilities.sandbox_mode == neurust::permission::SandboxMode::Off {
            unsandboxed_worker_arguments(
                &worker,
                "__shell_job",
                Some(&workspace_root),
                Some(&broker),
            )?
        } else {
            let bwrap = self.bubblewrap().await?;
            bubblewrap_shell_job_arguments(bwrap, &worker, &workspace, &broker)?
        };
        let cgroup = CgroupLease::create(limits, &zij_config::paths::state_dir())?;
        crate::worker_sandbox::verify_hardlink_write_snapshot(
            tool.as_ref(),
            context,
            &input,
            &capabilities,
        )?;
        let mut process = spawn_gated(plan, cgroup).await?;
        let (stop_broker, broker_stop) = tokio::sync::oneshot::channel();
        let broker_task = tokio::spawn(serve_broker(
            endpoint.listener.take().expect("broker listener is present"),
            policy,
            tool.name().to_owned(),
            execution_id,
            request.fence_generation,
            broker_stop,
        ));
        let attestation = match attest_linux_worker(&request, limits, &broker_egress) {
            Ok(attestation) => attestation,
            Err(error) => {
                let _ = stop_broker.send(());
                let error = append_cleanup_failure(
                    error,
                    process.terminate_and_reap().await,
                    "sandbox shell-job cleanup failed after attestation rejection",
                );
                let broker_cleanup =
                    broker_task.await.map_err(|error| error.to_string()).and_then(|result| result);
                return Err(append_cleanup_failure(
                    error,
                    broker_cleanup,
                    "shell-job broker cleanup failed after attestation rejection",
                ));
            }
        };
        let mut stdin = process
            .take_stdin()
            .ok_or_else(|| "sandbox shell-job stdin was not created".to_owned())?;
        write_request(&mut stdin, &request).await?;
        drop(stdin);
        let process = SandboxedShellJob {
            process: Some(process),
            stop_broker: Some(stop_broker),
            broker_task: Some(broker_task),
            _broker_endpoint: Some(endpoint),
        };
        let command =
            input.get("command").and_then(Value::as_str).map(str::to_owned).unwrap_or_else(|| {
                serde_json::json!({
                    "executable": input.get("executable"),
                    "args": input.get("args"),
                })
                .to_string()
            });
        let wait = input
            .get("timeout")
            .and_then(Value::as_u64)
            .filter(|timeout| *timeout > 0)
            .map(Duration::from_millis);
        let job = shell
            .start_with_process(
                neurust::shell::Start {
                    session_id: context.session_id.clone(),
                    command: command.clone(),
                    workdir,
                    shell_program: String::new(),
                    shell_args: Vec::new(),
                    wait,
                },
                Box::new(process),
            )
            .await?;
        let mut output = ToolOutput {
            text: format!(
                "Started in the background as `{}`.\n\n`{command}` has NOT finished. Its output is being written as it happens. Read it with `shell` using id `{}`.",
                job.id, job.id
            ),
            ..ToolOutput::default()
        };
        attach_verified_controls(&mut output, &attestation);
        Ok(output)
    }
}

/// Verify the controls established by the verified Bubblewrap/cgroup launch
/// before any worker request bytes are sent. Call this only after WorkspaceGrant,
/// the namespace plan, cgroup lease, gated process, and broker path are ready.
fn attest_linux_worker(
    request: &WorkerRequest,
    limits: WorkerLimits,
    broker_egress: &[NetworkDestination],
) -> Result<SandboxAttestation, String> {
    let unavailable = linux_browser_unavailable_controls(request)?;
    let attestation = linux_lifetime_attestation(&request.capabilities, limits, &unavailable);
    let mut requirements = SandboxRequirements::for_worker(request);
    requirements.allowed_unavailable_controls = unavailable;
    requirements.verify(&attestation)?;
    attest_linux_call(request, broker_egress)?;
    Ok(attestation)
}

fn attach_verified_controls(output: &mut ToolOutput, attestation: &SandboxAttestation) {
    let mut metadata = match std::mem::replace(&mut output.metadata, Value::Null) {
        Value::Object(metadata) => metadata,
        _ => serde_json::Map::new(),
    };
    metadata.insert("verified_controls".to_owned(), attestation.verified_controls_snapshot());
    output.metadata = Value::Object(metadata);
}

fn linux_lifetime_attestation(
    capabilities: &CapabilityManifest,
    limits: WorkerLimits,
    allowed_unavailable_controls: &BTreeSet<SandboxControl>,
) -> SandboxAttestation {
    let mut requirements = SandboxRequirements::for_capabilities(capabilities);
    requirements.allowed_unavailable_controls = allowed_unavailable_controls.clone();
    let network_control = if capabilities.sandbox_mode == neurust::permission::SandboxMode::Off {
        SandboxControl::UnrestrictedNetwork
    } else {
        match capabilities.network_scope {
            Some(neurust::permission::NetworkScope::DirectPublic) => {
                SandboxControl::DirectPublicNetwork
            }
            Some(neurust::permission::NetworkScope::PrivateOnly) => SandboxControl::PrivateNetwork,
            Some(neurust::permission::NetworkScope::Unrestricted) => {
                SandboxControl::UnrestrictedNetwork
            }
            None | Some(neurust::permission::NetworkScope::BrokeredDestinations) => {
                SandboxControl::NoDirectNetwork
            }
        }
    };
    let mut controls = requirements.controls.clone();
    for unavailable in allowed_unavailable_controls {
        controls.remove(unavailable);
    }
    if allowed_unavailable_controls.contains(&SandboxControl::DirectPublicNetwork)
        || allowed_unavailable_controls.contains(&SandboxControl::PrivateNetwork)
    {
        controls.remove(&network_control);
        controls.insert(SandboxControl::UnrestrictedNetwork);
    }
    let mut attestation = SandboxAttestation::new(
        "linux.cgroup-v2-worker",
        controls,
        &requirements,
        limits.memory_bytes,
        limits.process_count,
        limits.timeout.as_millis().try_into().unwrap_or(u64::MAX),
        limits.output_bytes.try_into().unwrap_or(u32::MAX),
    );
    attestation.unavailable_controls = allowed_unavailable_controls.clone();
    attestation
}

/// Verify the exact call fence after broker activation and before dispatch.
fn attest_linux_call(
    request: &WorkerRequest,
    broker_egress: &[NetworkDestination],
) -> Result<(), String> {
    let mut requirements = SandboxCallRequirements::for_worker(request, broker_egress.to_vec());
    if request.capabilities.sandbox_mode == neurust::permission::SandboxMode::Off {
        requirements.allowed_unavailable_controls = SandboxRequirements::for_worker(request)
            .allowed_unavailable_controls
            .intersection(&requirements.controls)
            .copied()
            .collect();
    }
    requirements.verify_request(request)?;
    requirements.verify(&linux_call_attestation(request, broker_egress))
}

fn linux_browser_unavailable_controls(
    request: &WorkerRequest,
) -> Result<BTreeSet<SandboxControl>, String> {
    let kind = SandboxWorkerKind::Tool {
        session_id: request.session_id.clone(),
        worker: request.tool.clone(),
    };
    linux_browser_unavailable_controls_for(&kind, &request.capabilities)
}

fn linux_browser_unavailable_controls_for(
    kind: &SandboxWorkerKind,
    capabilities: &CapabilityManifest,
) -> Result<BTreeSet<SandboxControl>, String> {
    if capabilities.sandbox_mode == neurust::permission::SandboxMode::Off {
        return Ok(SandboxRequirements::for_capabilities(capabilities).allowed_unavailable_controls);
    }
    let scope = capabilities.network_scope.unwrap_or_default();
    if scope == neurust::permission::NetworkScope::BrokeredDestinations {
        return Ok(BTreeSet::new());
    }
    if !matches!(kind, SandboxWorkerKind::Tool { worker, .. }
        if worker.id == zij_tools::tool::browser::WORKER_ID)
    {
        return Err("direct network scopes are supported only by the browser worker".into());
    }
    let unavailable = match scope {
        neurust::permission::NetworkScope::DirectPublic => {
            if capabilities.sandbox_mode != neurust::permission::SandboxMode::Minimal {
                return Err(
                    "Linux direct_public browser networking requires acknowledged Minimal mode"
                        .into(),
                );
            }
            Some(SandboxControl::DirectPublicNetwork)
        }
        neurust::permission::NetworkScope::PrivateOnly => {
            if capabilities.sandbox_mode != neurust::permission::SandboxMode::Minimal {
                return Err(
                    "Linux private_only browser networking requires acknowledged Minimal mode"
                        .into(),
                );
            }
            Some(SandboxControl::PrivateNetwork)
        }
        neurust::permission::NetworkScope::Unrestricted => None,
        neurust::permission::NetworkScope::BrokeredDestinations => None,
    };
    Ok(unavailable.into_iter().collect())
}

fn broker_destinations(
    policy: &neurust::permission::ToolAccessPolicy,
    tool: &str,
) -> Vec<NetworkDestination> {
    policy
        .egress
        .iter()
        .filter(|grant| grant.tool == tool)
        .flat_map(|grant| {
            grant
                .ports
                .iter()
                .map(|port| NetworkDestination { host: grant.host.clone(), port: *port })
        })
        .collect()
}

fn policy_for_destinations(
    tool: &str,
    destinations: &[NetworkDestination],
) -> neurust::permission::ToolAccessPolicy {
    neurust::permission::ToolAccessPolicy {
        egress: destinations
            .iter()
            .map(|destination| neurust::permission::EgressGrant {
                tool: tool.to_owned(),
                host: destination.host.clone(),
                ports: vec![destination.port],
            })
            .collect(),
        ..neurust::permission::ToolAccessPolicy::default()
    }
}

#[cfg(target_os = "linux")]
async fn start_mcp_transport(
    executor: &LinuxSandboxExecutor,
    config: neurust::config::McpServerConfig,
    workspace_root: &Path,
    default_timeout: Duration,
) -> Result<Box<dyn neurust::mcp::transport::Transport>, String> {
    if config.server_url.is_some() {
        return Err(
            "remote HTTP MCP bootstrap is not enabled by the sandboxed stdio transport".into()
        );
    }
    let allow_hardlink_writes = config.allow_hardlink_writes;
    let command = config
        .command
        .as_ref()
        .filter(|command| !command.is_empty())
        .ok_or_else(|| "MCP server has no stdio command".to_owned())?;
    let program = PathBuf::from(&command[0]);
    if !program.is_absolute() {
        return Err("MCP server executable must be an absolute canonical path".into());
    }
    let program = program
        .canonicalize()
        .map_err(|error| format!("cannot resolve MCP executable {}: {error}", program.display()))?;
    if program.as_path() != Path::new(&command[0]) {
        return Err("MCP server executable must use its canonical absolute path".into());
    }

    let workspace_root = workspace_root
        .canonicalize()
        .map_err(|error| format!("cannot resolve MCP workspace: {error}"))?;
    if let Some(path) = crate::worker_sandbox::first_workspace_hardlink(&workspace_root)? {
        if !allow_hardlink_writes {
            return Err(format!(
                "MCP server write access is blocked because `{}` has multiple hard links; set allow_hardlink_writes = true in this server's MCP config to accept the risk",
                path.display()
            ));
        }
        tracing::warn!(
            target: "zij::sandbox",
            path = %path.display(),
            "MCP server has explicit permission to write through workspace hard links"
        );
    }
    let host_cwd = match config.cwd.as_deref() {
        Some(cwd) => {
            let path = Path::new(cwd);
            let path =
                if path.is_absolute() { path.to_path_buf() } else { workspace_root.join(path) };
            path.canonicalize().map_err(|error| format!("cannot resolve MCP cwd: {error}"))?
        }
        None => workspace_root.clone(),
    };
    let relative_cwd = host_cwd
        .strip_prefix(&workspace_root)
        .map_err(|_| "MCP cwd resolves outside its workspace".to_owned())?;
    if !host_cwd.is_dir() {
        return Err("MCP cwd is not a workspace directory".into());
    }
    let timeout_ms =
        config.timeout_ms.unwrap_or(default_timeout.as_millis().min(u64::MAX as u128) as u64);
    let spec = McpServerSpec {
        server_id: format!("mcp_{}", neurust::id::ascending()),
        command: std::iter::once(
            Path::new(zij_sandbox_linux::EXECUTABLES_DIRECTORY)
                .join("0")
                .to_string_lossy()
                .into_owned(),
        )
        .chain(command.iter().skip(1).cloned())
        .collect(),
        cwd: Some(Path::new("/workspace").join(relative_cwd).to_string_lossy().into_owned()),
        environment: config.environment,
        workspace: WorkspaceAccess::ReadWrite,
        memory_bytes: config.memory_bytes.unwrap_or(neurust::config::DEFAULT_MCP_MEMORY_BYTES),
        process_count: config.process_count.unwrap_or(neurust::config::DEFAULT_MCP_PROCESS_COUNT),
        timeout_ms,
    };
    let capabilities = CapabilityManifest {
        workspace: WorkspaceAccess::ReadWrite,
        sandbox_mode: neurust::permission::SandboxMode::Secure,
        network_scope: None,
        workspace_origin: Some(workspace_root.clone()),
        external_workspace_roots: Vec::new(),
        sensitive_read_paths: Vec::new(),
        allow_hardlink_writes,
        egress: Vec::new(),
        timeout_ms: Duration::from_secs(86_400).as_millis() as u64,
        memory_bytes: spec.memory_bytes,
        process_count: spec.process_count,
        output_bytes: 4 * 1024 * 1024,
    };
    let executable = std::env::current_exe()
        .map_err(|error| format!("cannot resolve Zij Agent executable: {error}"))?;
    let backend = LinuxSandboxBackend { executor, tool: "mcp".to_owned() };
    let launch = SandboxLaunchSpec {
        kind: SandboxWorkerKind::McpServer { server: spec.clone() },
        capabilities,
        executable,
        arguments: vec!["__mcp_worker".to_owned()],
        environment: Vec::new(),
        executable_paths: vec![program],
        working_directory: None,
        allowed_unavailable_controls: Default::default(),
    };
    let lease = backend.launch(launch).await?;
    Ok(Box::new(SandboxedMcpTransport {
        spec,
        attestation: lease.attestation().clone(),
        lease: Arc::new(tokio::sync::Mutex::new(Some(lease))),
        closed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        next_fence: std::sync::atomic::AtomicU64::new(1),
        next_notification_id: std::sync::atomic::AtomicU64::new(1),
    }))
}

#[cfg(target_os = "linux")]
struct SandboxedMcpTransport {
    spec: McpServerSpec,
    attestation: SandboxAttestation,
    lease: Arc<tokio::sync::Mutex<Option<SandboxWorkerLease>>>,
    closed: Arc<std::sync::atomic::AtomicBool>,
    next_fence: std::sync::atomic::AtomicU64,
    next_notification_id: std::sync::atomic::AtomicU64,
}

#[cfg(target_os = "linux")]
struct McpLeaseCallGuard {
    lease: Arc<tokio::sync::Mutex<Option<SandboxWorkerLease>>>,
    closed: Arc<std::sync::atomic::AtomicBool>,
    completed: bool,
}

#[cfg(target_os = "linux")]
impl Drop for McpLeaseCallGuard {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        self.closed.store(true, std::sync::atomic::Ordering::Release);
        let lease = Arc::clone(&self.lease);
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                if let Some(mut worker) = lease.lock().await.take()
                    && let Err(error) = worker.stop().await
                {
                    tracing::error!(target: "zij::sandbox", %error, "MCP worker cleanup failed after call cancellation");
                }
            });
        }
    }
}

#[cfg(target_os = "linux")]
impl SandboxedMcpTransport {
    async fn exchange(
        &self,
        id: u64,
        method: &str,
        params: Option<Value>,
        context: Option<&neurust::mcp::transport::CallContext>,
    ) -> Result<Value, String> {
        use neurust::tool::worker::{McpWorkerOutcome, McpWorkerRequest};

        if self.closed.load(std::sync::atomic::Ordering::Acquire) {
            return Err("MCP worker is closed".to_owned());
        }
        if id == 0 {
            return Err("MCP request id must be nonzero".into());
        }
        let call_scoped = matches!(
            method,
            "tools/call" | "resources/list" | "resources/read" | "prompts/list" | "prompts/get"
        );
        if call_scoped != context.is_some() {
            return Err(if call_scoped {
                "MCP operation requires admitted call context".into()
            } else {
                "MCP bootstrap methods cannot receive call authority".into()
            });
        }
        let mut broker_egress = Vec::new();
        if let Some(context) = context {
            broker_egress = broker_destinations(&context.egress_policy, &context.tool);
            if !context.egress_policy.tools.is_empty() {
                let grant = context
                    .egress_policy
                    .tools
                    .iter()
                    .find(|grant| grant.name == context.tool)
                    .ok_or_else(|| {
                        "scheduled MCP call has no exact tool resource grant".to_owned()
                    })?;
                if self.spec.memory_bytes > grant.memory_bytes
                    || self.spec.process_count > grant.process_count
                {
                    return Err(format!(
                        "scheduled MCP grant for `{}` is below its persistent server ceiling; lower that server's memory_bytes/process_count or raise the task grant",
                        context.tool
                    ));
                }
            }
        }
        let fence_generation = self
            .next_fence
            .try_update(
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
                |current| current.checked_add(1),
            )
            .map_err(|_| "MCP worker call fence exhausted".to_owned())?;
        let execution_id = format!("mcp_call_{}", neurust::id::ascending());
        let (session_id, call_id, tool) = match context {
            Some(context) => {
                (context.session_id.clone(), context.call_id.clone(), context.tool.clone())
            }
            None => (
                format!("mcp_{}", self.spec.server_id),
                format!("mcp_internal_{id}"),
                "mcp.bootstrap".to_owned(),
            ),
        };
        let request = McpWorkerRequest {
            protocol: neurust::tool::worker::PROTOCOL_VERSION,
            request_id: id,
            method: method.to_owned(),
            params,
            server: self.spec.clone(),
            call: McpCallScope {
                session_id,
                execution_id: execution_id.clone(),
                fence_generation,
                call_id,
                tool: tool.clone(),
                egress: broker_egress.clone(),
                timeout_ms: self.spec.timeout_ms,
                output_bytes: 4 * 1024 * 1024,
            },
        };
        let call_requirements = SandboxCallRequirements::for_mcp(&request, broker_egress);
        let backend_id = "linux.cgroup-v2-worker";
        let verify_call = move |attestation: &SandboxCallAttestation| {
            if attestation.backend_id == backend_id {
                Ok(())
            } else {
                Err("sandbox MCP call attests an unexpected backend".to_owned())
            }
        };
        let mut lease_guard = self.lease.lock().await;
        if self.closed.load(std::sync::atomic::Ordering::Acquire) {
            return Err("MCP worker is closed".to_owned());
        }
        let mut call_guard = McpLeaseCallGuard {
            lease: Arc::clone(&self.lease),
            closed: Arc::clone(&self.closed),
            completed: false,
        };
        let lease = lease_guard.as_mut().ok_or_else(|| "MCP worker is closed".to_owned())?;
        let timeout = Duration::from_millis(self.spec.timeout_ms);
        let result = match tokio::time::timeout(
            timeout,
            lease.execute_mcp(&request, &call_requirements, &verify_call),
        )
        .await
        {
            Ok(Ok(response)) => match response.outcome {
                McpWorkerOutcome::Completed { result } => Ok(result),
                McpWorkerOutcome::Failed { message } => Err(message),
            },
            Ok(Err(error)) => Err(error),
            Err(_) => Err("sandboxed MCP request timed out".to_owned()),
        };
        match result {
            Ok(value) => {
                call_guard.completed = true;
                Ok(value)
            }
            Err(error) => {
                self.closed.store(true, std::sync::atomic::Ordering::Release);
                let cleanup = match lease_guard.take() {
                    Some(mut lease) => lease.stop().await,
                    None => Ok(()),
                };
                call_guard.completed = true;
                Err(append_cleanup_failure(error, cleanup, "MCP worker shutdown failed"))
            }
        }
    }
}

#[cfg(target_os = "linux")]
impl neurust::mcp::transport::Transport for SandboxedMcpTransport {
    fn request<'a>(
        &'a self,
        id: u64,
        method: &'a str,
        params: Option<Value>,
    ) -> BoxFuture<'a, Result<Value, String>> {
        Box::pin(async move { self.exchange(id, method, params, None).await })
    }

    fn request_with_context<'a>(
        &'a self,
        id: u64,
        method: &'a str,
        params: Option<Value>,
        context: &'a neurust::mcp::transport::CallContext,
    ) -> BoxFuture<'a, Result<Value, String>> {
        Box::pin(async move { self.exchange(id, method, params, Some(context)).await })
    }

    fn notify<'a>(&'a self, method: &'a str, params: Option<Value>) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if method.starts_with("notifications/") {
                let id =
                    self.next_notification_id.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let _ = self.exchange(id, method, params, None).await;
            }
        })
    }

    fn close<'a>(&'a self) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.closed.store(true, std::sync::atomic::Ordering::Release);
            if let Some(mut lease) = self.lease.lock().await.take()
                && let Err(error) = lease.stop().await
            {
                tracing::error!(target: "zij::sandbox", %error, "MCP worker cleanup failed during close");
            }
        })
    }

    fn describe(&self) -> String {
        format!("sandboxed MCP service {}", self.spec.server_id)
    }

    fn verified_controls_snapshot(&self) -> Option<Value> {
        Some(self.attestation.verified_controls_snapshot())
    }
}

impl neurust::vcs::RepoStateProvider for LinuxSandboxExecutor {
    fn snapshot<'a>(
        &'a self,
        start: &'a Path,
        stop: &'a Path,
    ) -> BoxFuture<'a, neurust::vcs::RepoState> {
        Box::pin(async move {
            let status = self.git_status_output(stop, start).await;
            neurust::vcs::from_porcelain_v1_status_output(status.as_deref())
        })
    }
}

fn pin_shell_executables(
    request: &mut neurust::tool::worker::WorkerRequest,
) -> Result<Vec<PathBuf>, String> {
    if request.tool.id == zij_tools::tool::lsp::WORKER_ID {
        let executable = request
            .tool
            .config
            .get("executable")
            .and_then(Value::as_str)
            .ok_or_else(|| "LSP worker executable is missing".to_owned())?;
        let host_path = PathBuf::from(executable);
        if !host_path.is_absolute() {
            return Err("LSP server executable must be an absolute path".into());
        }
        let canonical = host_path
            .canonicalize()
            .map_err(|error| format!("cannot resolve LSP server executable: {error}"))?;
        if canonical != host_path || !canonical.is_file() {
            return Err("LSP server executable is not a canonical file".into());
        }
        if request.capabilities.sandbox_mode != neurust::permission::SandboxMode::Off {
            let mount = Path::new(zij_sandbox_linux::EXECUTABLES_DIRECTORY).join("0");
            request.tool.config["executable"] = Value::String(mount.to_string_lossy().into_owned());
            return Ok(vec![canonical]);
        }
        return Ok(Vec::new());
    }
    if request.tool.id != zij_tools::worker::SHELL {
        return Ok(Vec::new());
    }
    let mut config = serde_json::from_value::<neurust::config::ShellConfig>(
        request.tool.config.get("config").cloned().ok_or("shell worker config is missing")?,
    )
    .map_err(|error| format!("invalid shell worker config: {error}"))?;

    let mut pinned = Vec::new();
    if let Some(value) = request.input.get("executable") {
        let executable =
            value.as_str().ok_or_else(|| "shell executable must be an absolute path".to_owned())?;
        let host_path = PathBuf::from(executable);
        if !host_path.is_absolute() {
            return Err("shell executable must be an absolute path".to_owned());
        }
        let canonical = host_path
            .canonicalize()
            .map_err(|error| format!("cannot resolve shell executable {executable}: {error}"))?;
        if canonical != host_path {
            return Err("shell executable must use its canonical absolute path".to_owned());
        }
        if request.capabilities.sandbox_mode == neurust::permission::SandboxMode::Off {
            request.input["executable"] =
                serde_json::Value::String(canonical.to_string_lossy().into_owned());
        } else {
            let mount =
                Path::new(zij_sandbox_linux::EXECUTABLES_DIRECTORY).join(pinned.len().to_string());
            pinned.push(canonical);
            request.input["executable"] =
                serde_json::Value::String(mount.to_string_lossy().into_owned());
        }
    }

    if let Some(configured) = config.path.as_deref() {
        let path = Path::new(configured);
        if path.is_absolute() {
            let canonical = path.canonicalize().map_err(|error| {
                format!("cannot resolve configured shell {}: {error}", path.display())
            })?;
            if request.capabilities.sandbox_mode == neurust::permission::SandboxMode::Off {
                config.path = Some(canonical.to_string_lossy().into_owned());
            } else {
                let mount = Path::new(zij_sandbox_linux::EXECUTABLES_DIRECTORY)
                    .join(pinned.len().to_string());
                pinned.push(canonical);
                config.path = Some(mount.to_string_lossy().into_owned());
            }
        } else if path.components().count() != 1
            || path
                .components()
                .any(|component| !matches!(component, std::path::Component::Normal(_)))
        {
            return Err(
                "configured shell must be an absolute path or a runtime executable name".into()
            );
        }
    }
    request.tool.config = serde_json::json!({"config": config});
    Ok(pinned)
}

fn worker_entrypoint(worker_id: &str) -> &'static str {
    match worker_id {
        zij_tools::tool::browser::WORKER_ID => "__browser_worker",
        zij_tools::tool::lsp::WORKER_ID => "__lsp_worker",
        _ => "__worker",
    }
}

fn pin_formatter_executable(
    request: &mut WorkerRequest,
    workspace_root: &Path,
) -> Result<Vec<PathBuf>, String> {
    if request.tool.id != zij_tools::worker::FORMATTER {
        return Err("formatter executable pinning requires a formatter worker".to_owned());
    }
    let mut config = serde_json::from_value::<neurust::config::FormatterConfig>(
        request.tool.config.get("config").cloned().ok_or("formatter config is missing")?,
    )
    .map_err(|error| format!("invalid formatter worker config: {error}"))?;
    let relative = request
        .input
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| "formatter worker target is missing".to_owned())?;
    let target = workspace_root.join(relative);
    let Some(plan) = zij_tools::tool::formatter::for_path(&config, &target) else {
        return Ok(Vec::new());
    };
    let Some(entry) = config.entry(plan.name) else { return Ok(Vec::new()) };
    let Some(command) = entry.command.as_ref() else { return Ok(Vec::new()) };
    let Some(program) = command.first() else {
        return Err("configured formatter command is empty".to_owned());
    };
    let program_path = Path::new(program);
    let candidate = if program_path.is_absolute() {
        program_path.to_path_buf()
    } else if program_path.components().count() > 1 {
        workspace_root.join(program_path)
    } else {
        let search_path = entry
            .environment
            .get("PATH")
            .cloned()
            .or_else(|| std::env::var("PATH").ok())
            .ok_or_else(|| "configured formatter PATH is unavailable".to_owned())?;
        std::env::split_paths(&search_path)
            .map(|directory| directory.join(program_path))
            .find(|candidate| candidate.is_file())
            .ok_or_else(|| format!("cannot find configured formatter executable {program}"))?
    };
    let canonical = candidate
        .canonicalize()
        .map_err(|error| format!("cannot resolve configured formatter executable: {error}"))?;
    if !program_path.is_absolute()
        && program_path.components().count() > 1
        && !canonical.starts_with(workspace_root)
    {
        return Err("relative formatter executable resolves outside the workspace".to_owned());
    }
    let mount = Path::new(zij_sandbox_linux::EXECUTABLES_DIRECTORY).join("0");
    if let neurust::config::FormatterConfig::Named(ref mut entries) = config {
        let command = entries
            .get_mut(plan.name)
            .and_then(|entry| entry.command.as_mut())
            .ok_or_else(|| "configured formatter command disappeared".to_owned())?;
        let program = command
            .first_mut()
            .ok_or_else(|| "configured formatter command is empty".to_owned())?;
        *program = mount.to_string_lossy().into_owned();
    }
    request.tool.config = serde_json::json!({"config": config});
    Ok(vec![canonical])
}

impl SandboxBackend for LinuxSandboxBackend<'_> {
    fn backend_id(&self) -> &'static str {
        "linux.cgroup-v2-worker"
    }

    fn verify_backend<'a>(
        &'a self,
        requirements: &'a SandboxRequirements,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            if !requirements
                .allowed_unavailable_controls
                .contains(&SandboxControl::WorkspaceBoundary)
            {
                let _ = self.executor.bubblewrap().await?;
            }
            let limits = WorkerLimits {
                memory_bytes: requirements.memory_bytes,
                process_count: requirements.process_count,
                timeout: Duration::from_millis(requirements.timeout_ms),
                output_bytes: requirements.output_bytes as usize,
            }
            .validate()?;
            CgroupLease::create(limits, &zij_config::paths::state_dir())?.kill_and_remove().await?;
            Ok(())
        })
    }

    fn start_worker<'a>(
        &'a self,
        spec: SandboxLaunchSpec,
    ) -> BoxFuture<'a, Result<Box<dyn SandboxedWorker>, String>> {
        Box::pin(async move { self.launch_worker(spec).await })
    }
}

impl LinuxSandboxBackend<'_> {
    async fn launch_worker(
        &self,
        spec: SandboxLaunchSpec,
    ) -> Result<Box<dyn SandboxedWorker>, String> {
        let (worker_id, session_id) = match &spec.kind {
            SandboxWorkerKind::Tool { session_id, worker } => {
                let expected_entrypoint = worker_entrypoint(&worker.id);
                if session_id.is_empty()
                    || worker.id.is_empty()
                    || spec.arguments.as_slice() != [expected_entrypoint]
                {
                    return Err(
                        "sandbox worker launch identity or entrypoint is invalid".to_owned()
                    );
                }
                (worker.id.clone(), session_id.clone())
            }
            SandboxWorkerKind::McpServer { server } => {
                if server.server_id.is_empty()
                    || server.workspace != spec.capabilities.workspace
                    || server.memory_bytes > spec.capabilities.memory_bytes
                    || server.process_count > spec.capabilities.process_count
                    || server.timeout_ms > spec.capabilities.timeout_ms
                    || spec.executable_paths.len() != 1
                    || spec.arguments != ["__mcp_worker"]
                {
                    return Err("sandbox MCP launch identity, resources, or entrypoint is invalid"
                        .to_owned());
                }
                crate::worker_sandbox::validate_mcp_namespace_paths(server)?;
                (server.server_id.clone(), format!("mcp_{}", server.server_id))
            }
        };
        let allowed_unavailable_controls =
            linux_browser_unavailable_controls_for(&spec.kind, &spec.capabilities)?;
        if spec.allowed_unavailable_controls != allowed_unavailable_controls {
            return Err("sandbox launch has an invalid unavailable-control declaration".into());
        }
        if !spec.environment.is_empty() || spec.working_directory.is_some() {
            return Err("Zij Agent worker launch contains unsupported host settings".to_owned());
        }
        let expected_executable = spec
            .executable
            .canonicalize()
            .map_err(|error| format!("cannot resolve selected worker executable: {error}"))?;
        let running_executable = std::env::current_exe()
            .and_then(|path| path.canonicalize())
            .map_err(|error| format!("cannot resolve Zij Agent executable: {error}"))?;
        if expected_executable != running_executable {
            return Err("Zij Agent backend only launches its verified worker executable".to_owned());
        }

        let limits = WorkerLimits {
            memory_bytes: spec.capabilities.memory_bytes,
            process_count: spec.capabilities.process_count,
            timeout: Duration::from_millis(spec.capabilities.timeout_ms),
            output_bytes: spec.capabilities.output_bytes as usize,
        }
        .validate()?;
        let workspace_root =
            spec.capabilities.workspace_origin.as_deref().unwrap_or_else(|| Path::new("/"));
        let external_paths = spec
            .capabilities
            .external_workspace_roots
            .iter()
            .map(|root| ApprovedExternalPath {
                host_path: root.origin.clone(),
                tool_path: root.alias.clone(),
            })
            .collect::<Vec<_>>();
        let workspace = WorkspaceGrant::from_admitted_path_with_executables(
            workspace_root,
            spec.capabilities.workspace,
            &external_paths,
            &spec.capabilities.sensitive_read_paths,
            &spec.executable_paths,
        )?;
        if workspace.external_workspace_roots()? != spec.capabilities.external_workspace_roots {
            return Err("sandbox workspace roots changed after launch admission".to_owned());
        }
        let attestation =
            linux_lifetime_attestation(&spec.capabilities, limits, &allowed_unavailable_controls);
        let mut requirements = SandboxRequirements::for_capabilities(&spec.capabilities);
        requirements.allowed_unavailable_controls = allowed_unavailable_controls.clone();
        requirements.verify(&attestation)?;
        let lease_id = format!("lease_{}", neurust::id::ascending());
        let mut endpoint = create_broker_listener(&lease_id)?;
        let broker = BrokerSocket::verify(&endpoint.socket_path)?;
        let worker = VerifiedWorker::current_executable()?;
        let plan = if spec.capabilities.sandbox_mode == neurust::permission::SandboxMode::Off {
            let entrypoint = match &spec.kind {
                SandboxWorkerKind::Tool { worker: worker_spec, .. } => {
                    worker_entrypoint(&worker_spec.id)
                }
                SandboxWorkerKind::McpServer { .. } => {
                    return Err("MCP Off mode is not supported by the Linux worker route".into());
                }
            };
            let workspace_root =
                (spec.capabilities.workspace != WorkspaceAccess::None).then_some(workspace_root);
            unsandboxed_worker_arguments(&worker, entrypoint, workspace_root, Some(&broker))?
        } else {
            let bwrap = self.executor.bubblewrap().await?;
            match &spec.kind {
                SandboxWorkerKind::Tool { worker: worker_spec, .. }
                    if worker_spec.id == zij_tools::tool::browser::WORKER_ID =>
                {
                    match spec.capabilities.network_scope.unwrap_or_default() {
                        neurust::permission::NetworkScope::BrokeredDestinations => {
                            bubblewrap_browser_brokered_arguments(
                                bwrap, &worker, &workspace, &broker,
                            )?
                        }
                        neurust::permission::NetworkScope::DirectPublic
                        | neurust::permission::NetworkScope::PrivateOnly
                        | neurust::permission::NetworkScope::Unrestricted => {
                            bubblewrap_browser_direct_arguments(bwrap, &worker, &workspace)?
                        }
                    }
                }
                SandboxWorkerKind::Tool { .. } => {
                    bubblewrap_arguments(bwrap, &worker, &workspace, &broker)?
                }
                SandboxWorkerKind::McpServer { .. } => {
                    bubblewrap_mcp_arguments(bwrap, &worker, &workspace, &broker)?
                }
            }
        };
        let cgroup = CgroupLease::create(limits, &zij_config::paths::state_dir())?;
        let process = spawn_gated(plan, cgroup).await?;
        let (broker_control, broker_task) =
            start_dynamic_broker(endpoint.listener.take().expect("broker listener is present"));
        let mut process = process;
        let Some(stdin) = process.take_stdin() else {
            let cleanup = process.terminate_and_reap().await;
            let broker_cleanup = broker_control.shutdown().await;
            let broker_task_cleanup =
                broker_task.await.map_err(|error| error.to_string()).and_then(|result| result);
            let error = append_cleanup_failure(
                "sandbox worker stdin was not created".to_owned(),
                cleanup,
                "sandbox worker cleanup failed",
            );
            let error = append_cleanup_failure(error, broker_cleanup, "broker shutdown failed");
            return Err(append_cleanup_failure(
                error,
                broker_task_cleanup,
                "broker task cleanup failed",
            ));
        };
        let Some(stdout) = process.take_stdout() else {
            let cleanup = process.terminate_and_reap().await;
            let broker_cleanup = broker_control.shutdown().await;
            let broker_task_cleanup =
                broker_task.await.map_err(|error| error.to_string()).and_then(|result| result);
            let error = append_cleanup_failure(
                "sandbox worker stdout was not created".to_owned(),
                cleanup,
                "sandbox worker cleanup failed",
            );
            let error = append_cleanup_failure(error, broker_cleanup, "broker shutdown failed");
            return Err(append_cleanup_failure(
                error,
                broker_task_cleanup,
                "broker task cleanup failed",
            ));
        };
        let stderr_task =
            process.take_stderr().map(|stream| tokio::spawn(drain_capped(stream, 64 * 1024)));
        let worker = LinuxSandboxedWorker {
            attestation,
            kind: spec.kind.clone(),
            worker_id,
            session_id,
            tool: self.tool.clone(),
            process: Some(process),
            stdin,
            stdout,
            broker_control,
            broker_task: Some(broker_task),
            broker_endpoint: Some(endpoint),
            stderr_task,
        };
        Ok(Box::new(worker))
    }
}

impl SandboxedWorker for LinuxSandboxedWorker {
    fn attestation(&self) -> &SandboxAttestation {
        &self.attestation
    }

    fn abort(&mut self) -> Result<(), String> {
        let process = self.process.take().map(GatedWorker::abort).transpose();
        if let Some(task) = self.broker_task.take() {
            task.abort();
        }
        if let Some(task) = self.stderr_task.take() {
            task.abort();
        }
        self.broker_endpoint.take();
        process.map(|_| ())
    }

    fn execute<'a>(
        &'a mut self,
        request: &'a WorkerRequest,
        requirements: &'a SandboxCallRequirements,
        verify_call: &'a (dyn Fn(&SandboxCallAttestation) -> Result<(), String> + Send + Sync),
    ) -> BoxFuture<'a, Result<neurust::tool::worker::WorkerResponse, String>> {
        Box::pin(async move {
            if !matches!(self.kind, SandboxWorkerKind::Tool { .. }) {
                return Err("sandbox lease requires typed MCP calls".to_owned());
            }
            if request.tool.id != self.worker_id || request.session_id != self.session_id {
                return Err("sandbox request does not match the launched worker".to_owned());
            }
            requirements.verify_request(request)?;
            let broker_egress = requirements.egress.clone();
            let policy = policy_for_destinations(&self.tool, &broker_egress);
            let grant = OwnedExecutionGrant {
                policy,
                tool: self.tool.clone(),
                execution_id: request.execution_id.clone(),
                fence_generation: request.fence_generation,
            };
            self.broker_control.set_grant(Some(grant)).await?;
            let call_attestation = linux_call_attestation(request, &broker_egress);
            let outcome = async {
                verify_call(&call_attestation)?;
                if self.process.is_none() {
                    return Err("sandbox worker lease has already stopped".to_owned());
                }
                tokio::time::timeout(
                    Duration::from_millis(request.capabilities.timeout_ms),
                    async {
                        write_request(&mut self.stdin, request).await?;
                        read_response(&mut self.stdout, request).await
                    },
                )
                .await
                .map_err(|_| "sandbox worker timed out".to_owned())?
            }
            .await;
            let revoke = self.broker_control.set_grant(None).await;
            match (outcome, revoke) {
                (Ok(response), Ok(())) => Ok(response),
                (Err(error), Ok(())) => Err(error),
                (Ok(_), Err(error)) => Err(format!("sandbox egress grant revoke failed: {error}")),
                (Err(error), Err(revoke)) => {
                    Err(format!("{error}; sandbox egress grant revoke failed: {revoke}"))
                }
            }
        })
    }

    fn execute_mcp<'a>(
        &'a mut self,
        request: &'a neurust::tool::worker::McpWorkerRequest,
        requirements: &'a SandboxCallRequirements,
        verify_call: &'a (dyn Fn(&SandboxCallAttestation) -> Result<(), String> + Send + Sync),
    ) -> BoxFuture<'a, Result<neurust::tool::worker::McpWorkerResponse, String>> {
        Box::pin(async move {
            if !matches!(self.kind, SandboxWorkerKind::McpServer { .. }) {
                return Err("sandbox lease requires typed tool calls".to_owned());
            }
            requirements.verify_mcp_request(request)?;
            let broker_egress = requirements.egress.clone();
            let policy = policy_for_destinations(&request.call.tool, &broker_egress);
            let grant = OwnedExecutionGrant {
                policy,
                tool: request.call.tool.clone(),
                execution_id: request.call.execution_id.clone(),
                fence_generation: request.call.fence_generation,
            };
            self.broker_control.set_grant(Some(grant)).await?;
            let call_attestation = linux_mcp_call_attestation(&request.call, &broker_egress);
            let outcome = async {
                verify_call(&call_attestation)?;
                if self.process.is_none() {
                    return Err("sandbox MCP worker lease has already stopped".to_owned());
                }
                tokio::time::timeout(Duration::from_millis(requirements.timeout_ms), async {
                    write_mcp_request(&mut self.stdin, request).await?;
                    read_mcp_response(&mut self.stdout, request).await
                })
                .await
                .map_err(|_| "sandbox MCP worker request timed out".to_owned())?
            }
            .await;
            let revoke = self.broker_control.set_grant(None).await;
            match (outcome, revoke) {
                (Ok(response), Ok(())) => Ok(response),
                (Err(error), Ok(())) => Err(error),
                (Ok(_), Err(error)) => {
                    Err(format!("sandbox MCP egress grant revoke failed: {error}"))
                }
                (Err(error), Err(revoke)) => {
                    Err(format!("{error}; sandbox MCP egress grant revoke failed: {revoke}"))
                }
            }
        })
    }

    fn stop<'a>(&'a mut self) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let mut errors = Vec::new();
            let revoke = self.broker_control.set_grant(None).await;
            let shutdown = self.broker_control.shutdown().await;
            let process = match self.process.take() {
                Some(process) => process.terminate_and_reap().await,
                None => Ok(()),
            };
            if let Some(stderr_task) = self.stderr_task.take()
                && let Err(error) = stderr_task.await
            {
                errors.push(format!("stderr drain task failed: {error}"));
            }
            let broker_task = match self.broker_task.take() {
                Some(task) => {
                    task.await.map_err(|error| error.to_string()).and_then(|result| result)
                }
                None => Ok(()),
            };
            self.broker_endpoint.take();
            if let Err(error) = revoke {
                errors.push(format!("egress grant revoke failed: {error}"));
            }
            if let Err(error) = shutdown {
                errors.push(format!("broker shutdown failed: {error}"));
            }
            if let Err(error) = process {
                errors.push(format!("worker cleanup failed: {error}"));
            }
            if let Err(error) = broker_task {
                errors.push(format!("broker task cleanup failed: {error}"));
            }
            if errors.is_empty() { Ok(()) } else { Err(errors.join("; ")) }
        })
    }
}

fn linux_call_attestation(
    request: &WorkerRequest,
    broker_egress: &[NetworkDestination],
) -> SandboxCallAttestation {
    let network_control =
        if request.capabilities.sandbox_mode == neurust::permission::SandboxMode::Off {
            SandboxControl::UnrestrictedNetwork
        } else {
            match request.capabilities.network_scope.unwrap_or_default() {
                neurust::permission::NetworkScope::BrokeredDestinations => {
                    SandboxControl::NoDirectNetwork
                }
                neurust::permission::NetworkScope::DirectPublic
                | neurust::permission::NetworkScope::PrivateOnly
                | neurust::permission::NetworkScope::Unrestricted => {
                    SandboxControl::UnrestrictedNetwork
                }
            }
        };
    let mut controls = vec![network_control, SandboxControl::Timeout, SandboxControl::OutputLimit];
    if request.capabilities.sandbox_mode != neurust::permission::SandboxMode::Off
        && !broker_egress.is_empty()
        && request.capabilities.network_scope.unwrap_or_default()
            == neurust::permission::NetworkScope::BrokeredDestinations
    {
        controls.push(SandboxControl::BrokeredEgress);
    }
    SandboxCallAttestation {
        backend_id: "linux.cgroup-v2-worker".to_owned(),
        session_id: request.session_id.clone(),
        execution_id: request.execution_id.clone(),
        fence_generation: request.fence_generation,
        call_id: request.call_id.clone(),
        tool: request.tool.id.clone(),
        controls: controls.into_iter().collect(),
        egress: broker_egress.to_vec(),
        timeout_ms: request.capabilities.timeout_ms,
        output_bytes: request.capabilities.output_bytes,
    }
}

fn linux_mcp_call_attestation(
    call: &McpCallScope,
    broker_egress: &[NetworkDestination],
) -> SandboxCallAttestation {
    let mut controls =
        vec![SandboxControl::NoDirectNetwork, SandboxControl::Timeout, SandboxControl::OutputLimit];
    if !broker_egress.is_empty() {
        controls.push(SandboxControl::BrokeredEgress);
    }
    SandboxCallAttestation {
        backend_id: "linux.cgroup-v2-worker".to_owned(),
        session_id: call.session_id.clone(),
        execution_id: call.execution_id.clone(),
        fence_generation: call.fence_generation,
        call_id: call.call_id.clone(),
        tool: call.tool.clone(),
        controls: controls.into_iter().collect(),
        egress: broker_egress.to_vec(),
        timeout_ms: call.timeout_ms,
        output_bytes: call.output_bytes,
    }
}

#[derive(Clone)]
struct OwnedExecutionGrant {
    policy: neurust::permission::ToolAccessPolicy,
    tool: String,
    execution_id: String,
    fence_generation: u64,
}

enum BrokerCommand {
    SetGrant(Option<OwnedExecutionGrant>, tokio::sync::oneshot::Sender<()>),
    Shutdown(tokio::sync::oneshot::Sender<()>),
}

#[derive(Clone)]
struct BrokerControl {
    commands: tokio::sync::mpsc::Sender<BrokerCommand>,
}

impl BrokerControl {
    async fn set_grant(&self, grant: Option<OwnedExecutionGrant>) -> Result<(), String> {
        let (acknowledged, wait) = tokio::sync::oneshot::channel();
        self.commands
            .send(BrokerCommand::SetGrant(grant, acknowledged))
            .await
            .map_err(|_| "sandbox egress broker stopped".to_owned())?;
        wait.await.map_err(|_| "sandbox egress broker stopped before grant change".to_owned())
    }

    async fn shutdown(&self) -> Result<(), String> {
        let (acknowledged, wait) = tokio::sync::oneshot::channel();
        self.commands
            .send(BrokerCommand::Shutdown(acknowledged))
            .await
            .map_err(|_| "sandbox egress broker stopped".to_owned())?;
        wait.await.map_err(|_| "sandbox egress broker stopped before shutdown".to_owned())
    }
}

fn start_dynamic_broker(
    listener: UnixListener,
) -> (BrokerControl, tokio::task::JoinHandle<Result<(), String>>) {
    let (commands, mut command_rx) = tokio::sync::mpsc::channel(4);
    let task = tokio::spawn(async move {
        let mut active_grant: Option<OwnedExecutionGrant> = None;
        let mut connections = JoinSet::new();
        loop {
            tokio::select! {
                command = command_rx.recv() => match command {
                    Some(BrokerCommand::SetGrant(grant, acknowledged)) => {
                        connections.abort_all();
                        while connections.join_next().await.is_some() {}
                        loop {
                            tokio::select! {
                                biased;
                                accepted = listener.accept() => match accepted {
                                    Ok((stream, _)) => drop(stream),
                                    Err(error) => return Err(format!("egress broker accept failed: {error}")),
                                },
                                () = tokio::task::yield_now() => break,
                            }
                        }
                        active_grant = grant;
                        let _ = acknowledged.send(());
                    }
                    Some(BrokerCommand::Shutdown(acknowledged)) => {
                        connections.abort_all();
                        while connections.join_next().await.is_some() {}
                        let _ = acknowledged.send(());
                        break;
                    }
                    None => break,
                },
                accepted = listener.accept(), if active_grant.is_some() => {
                    let (stream, _) = accepted.map_err(|error| format!("egress broker accept failed: {error}"))?;
                    let grant = active_grant.clone().expect("broker accepts only with an active grant");
                    connections.spawn(async move {
                        egress_broker::serve_connection(
                            stream,
                            ExecutionGrant {
                                execution_id: &grant.execution_id,
                                fence_generation: grant.fence_generation,
                                tool: &grant.tool,
                                policy: &grant.policy,
                            },
                        )
                        .await
                    });
                }
                Some(result) = connections.join_next(), if !connections.is_empty() => {
                    if let Err(error) = result {
                        tracing::debug!(target: "zij::worker", %error, "egress broker connection task failed");
                    }
                }
            }
        }
        Ok(())
    });
    (BrokerControl { commands }, task)
}

impl ToolExecutor for LinuxSandboxExecutor {
    fn execute<'a>(
        &'a self,
        tool: Arc<dyn Tool>,
        context: &'a ToolContext,
        input: Value,
        capabilities: ToolExecutionCapabilities,
    ) -> BoxFuture<'a, neurust::Result<ToolOutput>> {
        Box::pin(async move {
            match execution_route(tool.as_ref(), &input) {
                ToolExecutionRoute::DaemonService => {
                    return tool.execute_with_capabilities(context, input, capabilities).await;
                }
                ToolExecutionRoute::Reject => {
                    return Err(Error::tool(
                        tool.name(),
                        "has no verified isolated worker contract",
                    ));
                }
                ToolExecutionRoute::ContainerService => {
                    let request = tool
                        .container_run_request(&input)
                        .ok_or_else(|| Error::tool(tool.name(), "container request disappeared"))?
                        .map_err(|error| Error::tool(tool.name(), error))?;
                    return crate::container_sandbox::execute(
                        tool.as_ref(),
                        context,
                        &input,
                        request,
                        capabilities,
                        Arc::clone(&self.containers),
                    )
                    .await
                    .map_err(|error| Error::tool(tool.name(), error));
                }
                ToolExecutionRoute::Worker => {}
            }
            self.execute_worker(tool.clone(), context, input, capabilities)
                .await
                .map_err(|error| Error::tool(tool.name(), error))
        })
    }

    fn close_session<'a>(&'a self, session_id: &'a str) -> BoxFuture<'a, neurust::Result<()>> {
        Box::pin(async move {
            self.stop_lsp_workers(Some(session_id))
                .await
                .map_err(|error| Error::tool("sandbox", error))
        })
    }

    fn shutdown<'a>(&'a self) -> BoxFuture<'a, neurust::Result<()>> {
        Box::pin(async move {
            self.stop_lsp_workers(None).await.map_err(|error| Error::tool("sandbox", error))
        })
    }
}

pub(crate) struct BrokerEndpoint {
    pub(crate) socket_path: PathBuf,
    pub(crate) listener: Option<UnixListener>,
}

impl Drop for BrokerEndpoint {
    fn drop(&mut self) {
        self.listener.take();
        if let Some(directory) = self.socket_path.parent() {
            let _ = std::fs::remove_dir_all(directory);
        }
    }
}

struct SandboxedShellJob {
    process: Option<GatedWorker>,
    stop_broker: Option<tokio::sync::oneshot::Sender<()>>,
    broker_task: Option<tokio::task::JoinHandle<Result<(), String>>>,
    _broker_endpoint: Option<BrokerEndpoint>,
}

impl SandboxedShellJob {
    async fn stop_broker(&mut self) -> Result<(), String> {
        if let Some(stop) = self.stop_broker.take() {
            let _ = stop.send(());
        }
        if let Some(task) = self.broker_task.take() {
            task.await.map_err(|error| error.to_string())??;
        }
        self._broker_endpoint.take();
        Ok(())
    }
}

impl Drop for SandboxedShellJob {
    fn drop(&mut self) {
        if let Some(stop) = self.stop_broker.take() {
            let _ = stop.send(());
        }
        if let Some(task) = self.broker_task.take() {
            task.abort();
        }
        self._broker_endpoint.take();
    }
}

impl neurust::shell::BackgroundProcess for SandboxedShellJob {
    fn take_stdout(&mut self) -> Option<Box<dyn AsyncRead + Send + Unpin>> {
        self.process.as_mut().and_then(GatedWorker::take_stdout).map(|pipe| Box::new(pipe) as _)
    }

    fn take_stderr(&mut self) -> Option<Box<dyn AsyncRead + Send + Unpin>> {
        self.process.as_mut().and_then(GatedWorker::take_stderr).map(|pipe| Box::new(pipe) as _)
    }

    fn wait(&mut self) -> BoxFuture<'_, Result<Option<i32>, String>> {
        Box::pin(async move {
            let status = match self.process.take() {
                Some(process) => Some(process.wait_to_completion().await),
                None => None,
            };
            let broker = self.stop_broker().await;
            let Some(status) = status else { return Ok(None) };
            let status = status?;
            broker?;
            Ok(status.code())
        })
    }

    fn terminate(&mut self) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            let process = match self.process.take() {
                Some(process) => process.terminate_and_reap().await,
                None => Ok(()),
            };
            let broker = self.stop_broker().await;
            process.and(broker)
        })
    }
}

pub(crate) fn create_broker_listener(execution_id: &str) -> Result<BrokerEndpoint, String> {
    use std::os::unix::fs::PermissionsExt;

    let directory =
        zij_config::paths::state_dir().join("runtime").join("workers").join(execution_id);
    std::fs::create_dir_all(&directory)
        .map_err(|error| format!("cannot create private broker directory: {error}"))?;
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))
        .map_err(|error| format!("cannot secure private broker directory: {error}"))?;
    let socket_path = directory.join("broker.sock");
    let listener = UnixListener::bind(&socket_path)
        .map_err(|error| format!("cannot create worker broker socket: {error}"))?;
    if let Err(error) =
        std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600))
    {
        drop(listener);
        let _ = std::fs::remove_dir_all(&directory);
        return Err(format!("cannot secure worker broker socket: {error}"));
    }
    Ok(BrokerEndpoint { socket_path, listener: Some(listener) })
}

pub(crate) async fn serve_broker(
    listener: UnixListener,
    policy: neurust::permission::ToolAccessPolicy,
    tool: String,
    execution_id: String,
    fence_generation: u64,
    mut stop: tokio::sync::oneshot::Receiver<()>,
) -> Result<(), String> {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            _ = &mut stop => break,
            accepted = listener.accept() => {
                let (stream, _) = accepted.map_err(|error| format!("worker broker accept failed: {error}"))?;
                let policy = policy.clone();
                let tool = tool.clone();
                let execution_id = execution_id.clone();
                connections.spawn(async move {
                    egress_broker::serve_connection(
                        stream,
                        ExecutionGrant {
                            execution_id: &execution_id,
                            fence_generation,
                            tool: &tool,
                            policy: &policy,
                        },
                    )
                    .await
                });
            }
            Some(result) = connections.join_next(), if !connections.is_empty() => {
                if let Err(error) = result {
                    tracing::debug!(target: "zij::worker", %error, "egress broker connection task failed");
                }
            }
        }
    }
    connections.abort_all();
    while connections.join_next().await.is_some() {}
    Ok(())
}

async fn wait_interrupt(interrupt: Option<&std::sync::atomic::AtomicBool>) {
    use std::sync::atomic::Ordering;
    loop {
        if interrupt.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn drain_capped<R>(mut reader: R, limit: usize)
where
    R: AsyncRead + Unpin,
{
    let mut retained = Vec::with_capacity(limit);
    let mut buffer = [0_u8; 4096];
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(count) => {
                let remaining = limit.saturating_sub(retained.len());
                retained.extend_from_slice(&buffer[..count.min(remaining)]);
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn log_worker_cleanup(result: Result<(), String>, operation: &str) {
    if let Err(error) = result {
        tracing::error!(target: "zij::sandbox", %operation, %error, "worker cleanup failed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn user_worker_accepts_only_a_directory_owned_by_its_effective_user() {
        use std::os::unix::fs::MetadataExt;

        let directory = tempfile::tempdir().expect("workspace fixture");
        let metadata = std::fs::metadata(directory.path()).expect("workspace metadata");
        let owner = metadata.uid();

        assert_eq!(
            LinuxSandboxExecutor::validate_user_workspace_owner(directory.path(), owner)
                .expect("owned workspace"),
            directory.path().canonicalize().expect("canonical workspace")
        );
        assert!(
            LinuxSandboxExecutor::validate_user_workspace_owner(
                directory.path(),
                owner.wrapping_add(1)
            )
            .unwrap_err()
            .contains("owned by the helper user")
        );

        let file = directory.path().join("file");
        std::fs::write(&file, "file").expect("workspace file");
        assert!(LinuxSandboxExecutor::validate_user_workspace_owner(&file, owner).is_err());
    }

    #[cfg(target_os = "linux")]
    fn assert_git_command_succeeds(mut command: std::process::Command) {
        let output = command.output().expect("start Git fixture command");
        assert!(
            output.status.success(),
            "Git fixture command failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires verified Bubblewrap and delegated cgroup v2 controllers"]
    async fn sandboxed_repo_context_cannot_read_external_worktree_gitdir() {
        let directory = tempfile::tempdir().expect("temporary root");
        let workspace = directory.path().join("workspace");
        let mut initialize = std::process::Command::new("git");
        initialize.args(["init", "--quiet", "--initial-branch=inside-workspace"]);
        initialize.arg(&workspace);
        assert_git_command_succeeds(initialize);

        let mut commit = std::process::Command::new("git");
        commit.arg("-C").arg(&workspace).args([
            "-c",
            "user.name=Zij Agent test",
            "-c",
            "user.email=zij@example.invalid",
            "commit",
            "--allow-empty",
            "--message=base",
        ]);
        assert_git_command_succeeds(commit);
        std::fs::write(workspace.join("change.txt"), "untracked\n")
            .expect("create untracked workspace file");

        let executor = LinuxSandboxExecutor::new();
        let inside =
            neurust::vcs::RepoStateProvider::snapshot(&executor, &workspace, &workspace).await;
        assert!(inside.is_repo);
        assert_eq!(inside.branch.as_deref(), Some("inside-workspace"));
        assert_eq!(inside.changed_total, 1);

        let common_repo = directory.path().join("common-repo");
        let mut initialize_common = std::process::Command::new("git");
        initialize_common.args(["init", "--quiet", "--initial-branch=main"]);
        initialize_common.arg(&common_repo);
        assert_git_command_succeeds(initialize_common);

        let mut commit_common = std::process::Command::new("git");
        commit_common.arg("-C").arg(&common_repo).args([
            "-c",
            "user.name=Zij Agent test",
            "-c",
            "user.email=zij@example.invalid",
            "commit",
            "--allow-empty",
            "--message=base",
        ]);
        assert_git_command_succeeds(commit_common);

        let external_worktree = directory.path().join("external-worktree");
        let mut add_worktree = std::process::Command::new("git");
        add_worktree
            .arg("-C")
            .arg(&common_repo)
            .args(["worktree", "add", "--quiet", "-b", "external-worktree"])
            .arg(&external_worktree);
        assert_git_command_succeeds(add_worktree);

        let external = neurust::vcs::RepoStateProvider::snapshot(
            &executor,
            &external_worktree,
            &external_worktree,
        )
        .await;
        assert!(!external.is_repo, "external Git metadata must stay outside the sandbox");
        assert!(external.summary(5).is_none());
    }

    fn shell_request(input: Value, path: Option<String>) -> neurust::tool::worker::WorkerRequest {
        use neurust::tool::worker::{
            CapabilityManifest, DefaultResourceLimits, PROTOCOL_VERSION, WorkerRequest, WorkerSpec,
            WorkspaceAccess,
        };
        WorkerRequest {
            protocol: PROTOCOL_VERSION,
            execution_id: "exec_pin".into(),
            fence_generation: 1,
            session_id: "ses_pin".into(),
            call_id: "call_pin".into(),
            tool: WorkerSpec::new(
                zij_tools::worker::SHELL,
                serde_json::json!({
                    "config": neurust::config::ShellConfig { path, ..Default::default() }
                }),
                WorkspaceAccess::ReadWrite,
                DefaultResourceLimits {
                    memory_bytes: 4 * 1024 * 1024 * 1024,
                    process_count: 128,
                    output_bytes: 1024 * 1024,
                },
                120_000,
                600_000,
            ),
            input,
            policy_generation: 1,
            capabilities: CapabilityManifest {
                workspace: WorkspaceAccess::ReadWrite,
                sandbox_mode: neurust::permission::SandboxMode::Secure,
                network_scope: None,
                workspace_origin: None,
                external_workspace_roots: Vec::new(),
                sensitive_read_paths: Vec::new(),
                allow_hardlink_writes: false,
                egress: Vec::new(),
                timeout_ms: 30_000,
                memory_bytes: 256 * 1024 * 1024,
                process_count: 1,
                output_bytes: 64 * 1024,
            },
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn direct_browser_scope_requires_minimal_and_is_the_only_scope_with_missing_filter() {
        let mut request = shell_request(Value::Null, None);
        request.tool.id = zij_tools::tool::browser::WORKER_ID.to_owned();
        request.capabilities.network_scope = Some(neurust::permission::NetworkScope::DirectPublic);
        request.capabilities.sandbox_mode = neurust::permission::SandboxMode::Minimal;
        assert_eq!(
            linux_browser_unavailable_controls(&request).unwrap(),
            BTreeSet::from([SandboxControl::DirectPublicNetwork])
        );

        request.capabilities.sandbox_mode = neurust::permission::SandboxMode::Secure;
        assert!(linux_browser_unavailable_controls(&request).is_err());

        request.capabilities.sandbox_mode = neurust::permission::SandboxMode::Minimal;
        request.tool.id = zij_tools::worker::SHELL.to_owned();
        assert!(linux_browser_unavailable_controls(&request).is_err());

        request.tool.id = zij_tools::tool::browser::WORKER_ID.to_owned();
        request.capabilities.network_scope = Some(neurust::permission::NetworkScope::Unrestricted);
        request.capabilities.sandbox_mode = neurust::permission::SandboxMode::Secure;
        assert!(linux_browser_unavailable_controls(&request).unwrap().is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn off_profile_attests_full_host_access_and_only_retained_process_controls() {
        let mut request = shell_request(Value::Null, None);
        request.capabilities.sandbox_mode = neurust::permission::SandboxMode::Off;
        request.capabilities.egress =
            vec![NetworkDestination { host: "example.test".into(), port: 443 }];
        let unavailable = linux_browser_unavailable_controls(&request).expect("Off controls");
        let limits = WorkerLimits {
            memory_bytes: request.capabilities.memory_bytes,
            process_count: request.capabilities.process_count,
            timeout: Duration::from_millis(request.capabilities.timeout_ms),
            output_bytes: request.capabilities.output_bytes as usize,
        }
        .validate()
        .expect("valid worker limits");
        let attestation = linux_lifetime_attestation(&request.capabilities, limits, &unavailable);
        let mut requirements = SandboxRequirements::for_worker(&request);
        requirements.allowed_unavailable_controls = unavailable.clone();
        requirements.verify(&attestation).expect("honest Off attestation");
        assert!(attestation.controls.contains(&SandboxControl::UnrestrictedNetwork));
        assert!(!attestation.controls.contains(&SandboxControl::WorkspaceBoundary));
        assert!(attestation.controls.contains(&SandboxControl::MemoryLimit));
        assert!(attestation.controls.contains(&SandboxControl::ProcessLimit));
        assert!(attestation.controls.contains(&SandboxControl::Timeout));
        assert!(attestation.controls.contains(&SandboxControl::OutputLimit));

        let call = linux_call_attestation(&request, &request.capabilities.egress);
        assert!(call.controls.contains(&SandboxControl::UnrestrictedNetwork));
        assert!(!call.controls.contains(&SandboxControl::BrokeredEgress));
        let mut call_requirements =
            SandboxCallRequirements::for_worker(&request, request.capabilities.egress.clone());
        call_requirements.allowed_unavailable_controls =
            unavailable.intersection(&call_requirements.controls).copied().collect();
        call_requirements.verify_request(&request).expect("Off call contract");
        call_requirements.verify(&call).expect("Off call attestation");
    }

    #[test]
    fn shell_executables_are_rewritten_to_host_owned_paths() {
        let executable = std::env::current_exe()
            .expect("test executable")
            .canonicalize()
            .expect("canonical test executable");
        let mut request = shell_request(
            serde_json::json!({"executable": executable.to_string_lossy(), "args": []}),
            None,
        );

        let pinned = pin_shell_executables(&mut request).expect("canonical executable is pinned");
        assert_eq!(pinned, [executable]);
        assert_eq!(
            request.input["executable"],
            Path::new(zij_sandbox_linux::EXECUTABLES_DIRECTORY)
                .join("0")
                .to_string_lossy()
                .as_ref()
        );
    }

    #[test]
    fn shell_rejects_noncanonical_or_relative_structured_executables() {
        let mut relative =
            shell_request(serde_json::json!({"executable": "git", "args": []}), None);
        assert!(pin_shell_executables(&mut relative).unwrap_err().contains("absolute path"));

        let executable = std::env::current_exe().expect("test executable");
        let parent = executable.parent().expect("test executable directory");
        let noncanonical = parent
            .join("..")
            .join(parent.file_name().expect("executable directory name"))
            .join(executable.file_name().expect("test executable name"));
        let mut request = shell_request(
            serde_json::json!({"executable": noncanonical.to_string_lossy(), "args": []}),
            None,
        );
        assert!(pin_shell_executables(&mut request).unwrap_err().contains("canonical"));
    }

    #[test]
    fn persistent_lease_policy_contains_only_the_admitted_call_destinations() {
        let destinations = vec![
            NetworkDestination { host: "docs.example.test".into(), port: 443 },
            NetworkDestination { host: "127.0.0.1".into(), port: 8443 },
        ];

        let policy = policy_for_destinations("network_tool", &destinations);

        assert!(policy.tools.is_empty());
        assert_eq!(policy.egress.len(), 2);
        assert!(policy.egress.iter().all(|grant| grant.tool == "network_tool"));
        assert!(
            policy
                .egress
                .iter()
                .any(|grant| { grant.host == "docs.example.test" && grant.ports == [443] })
        );
        assert!(
            policy
                .egress
                .iter()
                .any(|grant| { grant.host == "127.0.0.1" && grant.ports == [8443] })
        );
    }

    #[test]
    fn configured_formatter_executables_are_pinned_and_rewritten() {
        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::write(workspace.path().join("rustfmt.toml"), "").expect("formatter marker");
        std::fs::write(workspace.path().join("main.rs"), "fn main() {}\n").expect("source");
        let executable = std::env::current_exe()
            .expect("test executable")
            .canonicalize()
            .expect("canonical executable");
        let config = neurust::config::FormatterConfig::Named(std::collections::BTreeMap::from([(
            "rustfmt".to_owned(),
            neurust::config::FormatterEntry {
                command: Some(vec![executable.to_string_lossy().into_owned(), "$FILE".into()]),
                ..Default::default()
            },
        )]));
        let mut request = WorkerRequest {
            protocol: PROTOCOL_VERSION,
            execution_id: "fmt_pin".into(),
            fence_generation: 1,
            session_id: "session".into(),
            call_id: "call".into(),
            tool: zij_tools::worker::spec(
                zij_tools::worker::FORMATTER,
                serde_json::json!({"config": config}),
                WorkspaceAccess::TargetWrite,
                512 * 1024 * 1024,
                16,
                2 * 1024 * 1024,
                30_000,
                120_000,
            ),
            input: serde_json::json!({"path": "main.rs", "bom": false}),
            policy_generation: 1,
            capabilities: CapabilityManifest {
                workspace: WorkspaceAccess::TargetWrite,
                sandbox_mode: neurust::permission::SandboxMode::Secure,
                network_scope: None,
                workspace_origin: Some(workspace.path().to_path_buf()),
                external_workspace_roots: Vec::new(),
                sensitive_read_paths: Vec::new(),
                allow_hardlink_writes: false,
                egress: Vec::new(),
                timeout_ms: 30_000,
                memory_bytes: 512 * 1024 * 1024,
                process_count: 16,
                output_bytes: 2 * 1024 * 1024,
            },
        };

        assert_eq!(pin_formatter_executable(&mut request, workspace.path()).unwrap(), [executable]);
        let config: neurust::config::FormatterConfig =
            serde_json::from_value(request.tool.config["config"].clone())
                .expect("formatter config retained");
        let neurust::config::FormatterConfig::Named(entries) = config else {
            panic!("named formatter config retained");
        };
        assert_eq!(
            entries["rustfmt"].command.as_ref().unwrap()[0],
            Path::new(zij_sandbox_linux::EXECUTABLES_DIRECTORY).join("0").to_string_lossy()
        );
    }

    #[test]
    fn formatter_metadata_replaces_the_diff_after_with_formatted_text() {
        let directory = tempfile::tempdir().expect("workspace");
        let target = directory.path().join("main.rs");
        std::fs::write(&target, "fn main(){}\n").expect("target");
        let mut output = ToolOutput {
            metadata: serde_json::json!({
                "absolutePath": target.to_string_lossy(),
                "after": "fn main(){}\n",
                "formatted": null,
            }),
            ..ToolOutput::default()
        };

        LinuxSandboxExecutor::apply_formatter_metadata(
            &mut output,
            &[(target, "rustfmt".into(), "\u{feff}fn main() {}\n".into())],
        );

        assert_eq!(output.metadata["after"], "fn main() {}\n");
        assert_eq!(output.metadata["formatted"], "rustfmt");
        assert!(output.text.contains("Reformatted by rustfmt"));
    }
}
