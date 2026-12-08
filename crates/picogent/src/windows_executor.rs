//! Windows AppContainer executor for workspace tools whose filesystem access
//! is provided through the daemon-owned `WorkspaceFs` broker.

use crate::worker_sandbox::{ToolExecutionRoute, execution_route};
use futures_util::future::BoxFuture;
use neurust::error::Error;
use neurust::sandbox::{
    SandboxAttestation, SandboxBackend, SandboxCallAttestation, SandboxCallRequirements,
    SandboxControl, SandboxLaunchSpec, SandboxRequirements, SandboxWorkerKind, SandboxWorkerLease,
    SandboxedWorker,
};
use neurust::tool::worker::{
    WorkerOutcome, WorkerRequest, WorkspaceAccess, read_response, write_request,
};
use neurust::tool::{
    ApprovedExternalPath, Tool, ToolContext, ToolExecutionCapabilities, ToolExecutor, ToolOutput,
};
use serde_json::Value;
use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;

const BACKEND_ID: &str = "windows.appcontainer-workspace-broker";
const SUPPORTED_WORKERS: &[&str] = &[
    neurust_tools::worker::READ,
    neurust_tools::worker::GLOB,
    neurust_tools::worker::GREP,
    neurust_tools::worker::WRITE,
    neurust_tools::worker::EDIT,
    neurust_tools::worker::PATCH,
    neurust_tools::worker::FORMATTER,
    neurust_tools::worker::WEBFETCH,
    neurust_tools::worker::WEBSEARCH,
    neurust_tools::worker::BROWSER,
    neurust_tools::worker::SHELL,
];

pub struct WindowsSandboxExecutor {
    worker_executable: Option<std::path::PathBuf>,
    browser_workers: tokio::sync::Mutex<HashMap<String, Arc<WindowsBrowserSlot>>>,
}

#[derive(Default)]
struct WindowsBrowserSlot {
    closed: std::sync::atomic::AtomicBool,
    worker: tokio::sync::Mutex<Option<WindowsPersistentBrowser>>,
}

struct WindowsPersistentBrowser {
    lease: SandboxWorkerLease,
    next_fence: u64,
}

struct WindowsSandboxBackend {
    worker_executable: std::path::PathBuf,
}

struct WindowsSandboxedWorker {
    attestation: SandboxAttestation,
    process: Option<crate::windows_worker::WindowsWorkerProcess>,
    scratch: Option<tempfile::TempDir>,
    broker: Option<std::thread::JoinHandle<io::Result<()>>>,
    egress_broker: Option<tokio::task::JoinHandle<Result<(), String>>>,
    stderr_task: Option<tokio::task::JoinHandle<Vec<u8>>>,
    executed: bool,
    direct_workspace: bool,
    persistent: bool,
    input: Option<tokio::fs::File>,
    output: Option<tokio::fs::File>,
    egress_scope: Option<tokio::sync::mpsc::UnboundedSender<WindowsEgressScopeCommand>>,
}

#[derive(Clone)]
struct WindowsEgressGrant {
    policy: neurust::permission::ToolAccessPolicy,
    tool: String,
    execution_id: String,
    fence_generation: u64,
}

struct WindowsEgressScopeCommand {
    grant: Option<WindowsEgressGrant>,
    acknowledged: tokio::sync::oneshot::Sender<()>,
}

impl WindowsSandboxExecutor {
    pub fn new() -> Self {
        Self { worker_executable: None, browser_workers: tokio::sync::Mutex::new(HashMap::new()) }
    }

    /// Select a host-owned worker executable. The backend validates its
    /// canonical identity and always appends Picogent's fixed `__worker`
    /// entrypoint; model input cannot select either value.
    #[must_use]
    pub fn with_worker_executable(mut self, executable: impl Into<std::path::PathBuf>) -> Self {
        self.worker_executable = Some(executable.into());
        self
    }

    pub(crate) async fn verify_backend(&self) -> Result<(), String> {
        let limits = limits(256 * 1024 * 1024, 1, 30_000, 64 * 1024)?;
        let job =
            crate::windows_worker::create_worker_job(limits.memory_bytes, limits.process_count)
                .map_err(|error| format!("Windows job limits are unavailable: {error}"))?;
        drop(job);
        let workspace = tempfile::tempdir().map_err(|error| error.to_string())?;
        crate::windows_worker::workspace_sid(workspace.path())
            .map_err(|error| format!("AppContainer identity support is unavailable: {error}"))?;
        tracing::debug!(
            target: "picogent::sandbox",
            "Windows job limits and AppContainer identity support are available; each workspace still requires explicit profile registration"
        );
        Ok(())
    }
}

impl Default for WindowsSandboxExecutor {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowsSandboxExecutor {
    async fn execute_persistent_browser(
        &self,
        tool: Arc<dyn Tool>,
        context: &ToolContext,
        input: Value,
        capabilities: ToolExecutionCapabilities,
    ) -> Result<ToolOutput, String> {
        let mut request = capabilities.worker_request(
            tool.as_ref(),
            input,
            neurust::tool::WorkerCallIdentity {
                execution_id: format!("exec_{}", neurust::id::ascending()),
                fence_generation: 1,
                session_id: context.session_id.clone(),
                policy_generation: capabilities.policy_generation,
                call_id: context.call_id.clone(),
            },
        )?;
        request.capabilities.workspace_origin = Some(
            context
                .workspace_root
                .canonicalize()
                .map_err(|error| format!("cannot resolve browser workspace: {error}"))?,
        );
        validate_egress_runtime(&request.tool.id, &request.capabilities.egress)?;
        let key = context.session_id.clone();
        let slot = {
            let mut workers = self.browser_workers.lock().await;
            Arc::clone(
                workers
                    .entry(key.clone())
                    .or_insert_with(|| Arc::new(WindowsBrowserSlot::default())),
            )
        };
        let mut worker = slot.worker.lock().await;
        if slot.closed.load(std::sync::atomic::Ordering::Acquire) {
            return Err("browser worker is closed because the session is ending".to_owned());
        }
        if worker.is_none() {
            *worker = Some(self.start_persistent_browser(&request).await?);
        }
        let browser = worker.as_mut().expect("browser worker was initialized");
        let result = browser.execute_call(request, context).await;
        match result {
            Ok(output) => Ok(output),
            Err(error) => {
                if let Some(browser) = worker.take()
                    && let Err(cleanup) = browser.shutdown().await
                {
                    return Err(format!("{error}; browser worker shutdown failed: {cleanup}"));
                }
                Err(error)
            }
        }
    }

    async fn start_persistent_browser(
        &self,
        request: &WorkerRequest,
    ) -> Result<WindowsPersistentBrowser, String> {
        let root = request
            .capabilities
            .workspace_origin
            .as_deref()
            .ok_or("Windows browser worker is missing its workspace origin")?
            .canonicalize()
            .map_err(|error| format!("cannot resolve browser workspace: {error}"))?;
        let mut capabilities = request.capabilities.clone();
        capabilities.workspace_origin = Some(root);
        let executable = match &self.worker_executable {
            Some(executable) => executable.clone(),
            None => std::env::current_exe().map_err(|error| error.to_string())?,
        };
        let spec = SandboxLaunchSpec {
            kind: SandboxWorkerKind::Tool {
                session_id: request.session_id.clone(),
                worker: request.tool.clone(),
            },
            capabilities,
            executable: executable.clone(),
            arguments: vec!["__worker".to_owned()],
            environment: Vec::new(),
            executable_paths: Vec::new(),
            working_directory: None,
            allowed_unavailable_controls: Default::default(),
        };
        let backend = WindowsSandboxBackend { worker_executable: executable };
        let lease = backend.launch(spec).await?;
        Ok(WindowsPersistentBrowser { lease, next_fence: 1 })
    }
}

impl WindowsPersistentBrowser {
    async fn execute_call(
        &mut self,
        mut request: WorkerRequest,
        context: &ToolContext,
    ) -> Result<ToolOutput, String> {
        request.fence_generation = self.next_fence;
        self.next_fence = self
            .next_fence
            .checked_add(1)
            .ok_or_else(|| "browser worker call fence exhausted".to_owned())?;
        let egress = request.capabilities.egress.clone();
        let requirements = SandboxCallRequirements::for_worker(&request, egress);
        let backend_id = self.lease.attestation().backend_id.clone();
        let verify = move |attestation: &SandboxCallAttestation| {
            if attestation.backend_id == backend_id {
                Ok(())
            } else {
                Err("sandbox browser call attests an unexpected backend".to_owned())
            }
        };
        let deadline =
            tokio::time::Instant::now() + Duration::from_millis(request.capabilities.timeout_ms);
        let exchange = self.lease.execute(&request, &requirements, &verify);
        tokio::pin!(exchange);
        let response = tokio::select! {
            response = &mut exchange => response?,
            () = tokio::time::sleep_until(deadline) => return Err("Windows browser worker timed out".to_owned()),
            () = wait_interrupt(context.interrupt.as_deref()) => return Err("Windows browser worker was cancelled".to_owned()),
        };
        match response.outcome {
            WorkerOutcome::Completed { output } => Ok(output),
            WorkerOutcome::Failed { kind, message } => Err(format!("{kind:?}: {message}")),
        }
    }

    async fn shutdown(mut self) -> Result<(), String> {
        self.lease.stop().await
    }
}

impl ToolExecutor for WindowsSandboxExecutor {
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
                ToolExecutionRoute::Worker => {}
                ToolExecutionRoute::ContainerService => {
                    return Err(Error::tool(
                        tool.name(),
                        "container execution is unavailable on the Windows worker backend",
                    ));
                }
                ToolExecutionRoute::Reject => {
                    return Err(Error::tool(tool.name(), "has no isolated worker contract"));
                }
            }
            if tool.worker_spec().is_none_or(|spec| !SUPPORTED_WORKERS.contains(&spec.id.as_str()))
            {
                return Err(Error::tool(
                    tool.name(),
                    "this Windows backend supports brokered workspace and browser tools plus the degraded direct-ACL shell profile; MCP workers are unavailable",
                ));
            }
            if tool.worker_spec().is_some_and(|worker| worker.id == neurust_tools::worker::BROWSER)
                && capabilities.task_policy.is_none()
            {
                return self
                    .execute_persistent_browser(tool.clone(), context, input, capabilities)
                    .await
                    .map_err(|error| Error::tool(tool.name(), error));
            }
            let direct_workspace =
                tool.worker_spec().is_some_and(|worker| worker.id == neurust_tools::worker::SHELL);
            if direct_workspace && input.get("background").and_then(Value::as_bool).unwrap_or(false)
            {
                return Err(Error::tool(
                    tool.name(),
                    "Windows degraded shell calls cannot start background jobs",
                ));
            }

            crate::worker_sandbox::verify_hardlink_write_snapshot(
                tool.as_ref(),
                context,
                &input,
                &capabilities,
            )
            .map_err(|error| Error::tool(tool.name(), error))?;

            let execution_id = format!("exec_{}", neurust::id::ascending());
            let mut request = capabilities
                .worker_request(
                    tool.as_ref(),
                    input,
                    neurust::tool::WorkerCallIdentity {
                        execution_id,
                        fence_generation: 1,
                        session_id: context.session_id.clone(),
                        policy_generation: capabilities.policy_generation,
                        call_id: context.call_id.clone(),
                    },
                )
                .map_err(|error| Error::tool(tool.name(), error))?;
            validate_egress_runtime(&request.tool.id, &request.capabilities.egress)
                .map_err(|error| Error::tool(tool.name(), error))?;
            if direct_workspace && !request.capabilities.external_workspace_roots.is_empty() {
                return Err(Error::tool(
                    tool.name(),
                    "Windows degraded shell access cannot include external workspace roots",
                ));
            }
            let root = context.workspace_root.canonicalize().map_err(|error| {
                Error::tool(tool.name(), format!("cannot resolve workspace: {error}"))
            })?;
            request.capabilities.workspace_origin = Some(root.clone());
            request.capabilities.external_workspace_roots =
                external_workspace_roots(&capabilities.approved_external_paths)?;
            if request.tool.id != neurust_tools::worker::FORMATTER
                && request.tool.config.get("formatter").is_some_and(formatter_is_enabled)
            {
                return Err(Error::tool(
                    tool.name(),
                    "configured formatters require the separate target-write worker route, which is not available on Windows yet",
                ));
            }

            let executable = match &self.worker_executable {
                Some(executable) => executable.clone(),
                None => std::env::current_exe()
                    .map_err(|error| Error::tool(tool.name(), error.to_string()))?,
            };
            let spec = SandboxLaunchSpec {
                kind: SandboxWorkerKind::Tool {
                    session_id: request.session_id.clone(),
                    worker: request.tool.clone(),
                },
                capabilities: request.capabilities.clone(),
                executable: executable.clone(),
                arguments: vec!["__worker".to_owned()],
                environment: Vec::new(),
                executable_paths: Vec::new(),
                working_directory: None,
                allowed_unavailable_controls: if direct_workspace {
                    [SandboxControl::SecretMasking].into_iter().collect()
                } else {
                    Default::default()
                },
            };
            let backend = WindowsSandboxBackend { worker_executable: executable };
            let mut lease =
                backend.launch(spec).await.map_err(|error| Error::tool(tool.name(), error))?;
            let destinations = request.capabilities.egress.clone();
            let call_requirements =
                SandboxCallRequirements::for_worker(&request, destinations.clone());
            let backend_id = backend.backend_id().to_owned();
            let verify = move |attestation: &SandboxCallAttestation| {
                if attestation.backend_id == backend_id {
                    Ok(())
                } else {
                    Err("sandbox call attests an unexpected backend".to_owned())
                }
            };
            let deadline = tokio::time::Instant::now()
                + Duration::from_millis(request.capabilities.timeout_ms);
            let outcome = {
                let exchange = lease.execute(&request, &call_requirements, &verify);
                tokio::pin!(exchange);
                tokio::select! {
                    response = &mut exchange => response,
                    () = tokio::time::sleep_until(deadline) => Err("Windows worker timed out".to_owned()),
                    () = wait_interrupt(context.interrupt.as_deref()) => Err("Windows worker was cancelled".to_owned()),
                }
            };
            let cleanup = lease.stop().await;
            let response = match outcome {
                Ok(response) => {
                    cleanup.map_err(|error| Error::tool(tool.name(), error))?;
                    response
                }
                Err(error) => {
                    let message = match cleanup {
                        Ok(()) => error,
                        Err(cleanup) => format!("{error}; worker cleanup failed: {cleanup}"),
                    };
                    return Err(Error::tool(tool.name(), message));
                }
            };
            match response.outcome {
                WorkerOutcome::Completed { output } => Ok(output),
                WorkerOutcome::Failed { kind, message } => {
                    Err(Error::tool(tool.name(), format!("{kind:?}: {message}")))
                }
            }
        })
    }

    fn close_session<'a>(&'a self, session_id: &'a str) -> BoxFuture<'a, neurust::Result<()>> {
        Box::pin(async move {
            let slot = {
                let mut workers = self.browser_workers.lock().await;
                let slot = workers.get(session_id).cloned();
                if let Some(slot) = &slot {
                    slot.closed.store(true, std::sync::atomic::Ordering::Release);
                    workers.remove(session_id);
                }
                slot
            };
            if let Some(slot) = slot
                && let Some(worker) = slot.worker.lock().await.take()
            {
                worker.shutdown().await.map_err(Error::msg)?;
            }
            Ok(())
        })
    }

    fn shutdown<'a>(&'a self) -> BoxFuture<'a, neurust::Result<()>> {
        Box::pin(async move {
            let slots: Vec<_> = {
                let mut workers = self.browser_workers.lock().await;
                workers
                    .drain()
                    .map(|(_, slot)| {
                        slot.closed.store(true, std::sync::atomic::Ordering::Release);
                        slot
                    })
                    .collect()
            };
            for slot in slots {
                if let Some(worker) = slot.worker.lock().await.take() {
                    worker.shutdown().await.map_err(Error::msg)?;
                }
            }
            Ok(())
        })
    }
}

impl SandboxBackend for WindowsSandboxBackend {
    fn backend_id(&self) -> &'static str {
        BACKEND_ID
    }

    fn verify_backend<'a>(
        &'a self,
        requirements: &'a SandboxRequirements,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            limits(
                requirements.memory_bytes,
                requirements.process_count,
                requirements.timeout_ms,
                requirements.output_bytes,
            )?;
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

impl WindowsSandboxBackend {
    async fn launch_worker(
        &self,
        spec: SandboxLaunchSpec,
    ) -> Result<Box<dyn SandboxedWorker>, String> {
        let persistent = matches!(
            &spec.kind,
            SandboxWorkerKind::Tool { worker, .. }
                if worker.id == neurust_tools::worker::BROWSER
        );
        let direct_workspace = matches!(
            &spec.kind,
            SandboxWorkerKind::Tool { worker, .. }
                if worker.id == neurust_tools::worker::SHELL
        );
        match &spec.kind {
            SandboxWorkerKind::Tool { session_id, worker }
                if !session_id.is_empty()
                    && SUPPORTED_WORKERS.contains(&worker.id.as_str())
                    && spec.arguments == ["__worker"] => {}
            _ => return Err("Windows worker launch identity or entrypoint is invalid".into()),
        }
        if !spec.environment.is_empty()
            || !spec.executable_paths.is_empty()
            || spec.working_directory.is_some()
            || spec.allowed_unavailable_controls
                != if direct_workspace {
                    [SandboxControl::SecretMasking].into_iter().collect()
                } else {
                    Default::default()
                }
        {
            return Err("Windows launch exceeds its admitted workspace worker profile".into());
        }
        let root = spec
            .capabilities
            .workspace_origin
            .as_deref()
            .ok_or("Windows worker is missing its workspace origin")?;
        let canonical_root = root.canonicalize().map_err(|error| error.to_string())?;
        if canonical_root != root {
            return Err("Windows workspace identity changed after admission".into());
        }
        if !spec.capabilities.external_workspace_roots.is_empty()
            && spec.capabilities.external_workspace_roots.iter().any(|external| {
                !external.origin.is_absolute()
                    || external.alias.as_os_str().is_empty()
                    || external.exact_file
                        != external.origin.metadata().is_ok_and(|metadata| metadata.is_file())
            })
        {
            return Err("Windows external workspace roots changed after admission".into());
        }
        if direct_workspace && !spec.capabilities.external_workspace_roots.is_empty() {
            return Err("Windows degraded workspace access does not support external roots".into());
        }
        let executable = spec.executable.canonicalize().map_err(|error| error.to_string())?;
        let approved_image =
            self.worker_executable.canonicalize().map_err(|error| error.to_string())?;
        if executable != approved_image {
            return Err(
                "Windows launch image differs from the host-selected worker executable".into()
            );
        }
        let effective = limits(
            spec.capabilities.memory_bytes,
            spec.capabilities.process_count,
            spec.capabilities.timeout_ms,
            spec.capabilities.output_bytes,
        )?;
        let sid = crate::windows_worker::workspace_sid(&canonical_root)
            .map_err(|error| format!("cannot derive the AppContainer identity: {error}"))?;
        let scratch = worker_scratch(&sid)?;
        let workspace_isolation = if direct_workspace {
            crate::windows_worker::WorkspaceIsolation::DirectAcl
        } else {
            crate::windows_worker::WorkspaceIsolation::Brokered
        };
        let process = crate::windows_worker::spawn_worker_for_image(
            crate::windows_worker::WindowsWorkerLaunch {
                image: approved_image,
                sid,
                workspace: canonical_root,
                access: spec.capabilities.workspace,
                scratch: scratch.path().to_path_buf(),
                egress_broker: !spec.capabilities.egress.is_empty() || persistent,
                memory_bytes: effective.memory_bytes,
                process_count: effective.process_count,
                workspace_isolation,
            },
        )
        .map_err(|error| {
            if error.raw_os_error() == Some(2) {
                format!(
                    "cannot start the AppContainer worker; register this workspace first with `picogent worker register`: {error}"
                )
            } else {
                format!("cannot start verified AppContainer worker: {error}")
            }
        })?;
        let attestation = windows_attestation(&spec.capabilities, effective, direct_workspace);
        let sandboxed = WindowsSandboxedWorker {
            attestation,
            process: Some(process),
            scratch: Some(scratch),
            broker: None,
            egress_broker: None,
            stderr_task: None,
            executed: false,
            direct_workspace,
            persistent,
            input: None,
            output: None,
            egress_scope: None,
        };
        Ok(Box::new(sandboxed))
    }
}

impl SandboxedWorker for WindowsSandboxedWorker {
    fn attestation(&self) -> &SandboxAttestation {
        &self.attestation
    }

    fn execute<'a>(
        &'a mut self,
        request: &'a WorkerRequest,
        requirements: &'a SandboxCallRequirements,
        verify_call: &'a (dyn Fn(&SandboxCallAttestation) -> Result<(), String> + Send + Sync),
    ) -> BoxFuture<'a, Result<neurust::tool::worker::WorkerResponse, String>> {
        Box::pin(async move {
            if self.executed && !self.persistent {
                return Err("Windows worker leases accept one call only".into());
            }
            requirements.verify_request(request)?;
            let destinations = request.capabilities.egress.clone();
            let broker_egress = !destinations.is_empty();
            let call = SandboxCallAttestation {
                backend_id: BACKEND_ID.to_owned(),
                session_id: request.session_id.clone(),
                execution_id: request.execution_id.clone(),
                fence_generation: request.fence_generation,
                call_id: request.call_id.clone(),
                tool: request.tool.id.clone(),
                controls: [
                    SandboxControl::NoDirectNetwork,
                    SandboxControl::Timeout,
                    SandboxControl::OutputLimit,
                ]
                .into_iter()
                .chain(broker_egress.then_some(SandboxControl::BrokeredEgress))
                .collect(),
                egress: destinations.clone(),
                timeout_ms: request.capabilities.timeout_ms,
                output_bytes: request.capabilities.output_bytes,
            };
            verify_call(&call)?;

            let process = self.process.as_mut().ok_or("Windows worker process is unavailable")?;
            if self.persistent {
                if self.egress_scope.is_none() {
                    let (reader, writer) = process
                        .take_egress_broker()
                        .ok_or("Windows browser egress pipes are unavailable")?;
                    let mux = crate::worker_pipe_mux::WorkerPipeMux::server(reader, writer);
                    let (scope, receiver) = tokio::sync::mpsc::unbounded_channel();
                    self.egress_broker =
                        Some(tokio::spawn(serve_windows_egress_dynamic(mux, receiver)));
                    self.egress_scope = Some(scope);
                }
            } else if broker_egress {
                let (reader, writer) = process
                    .take_egress_broker()
                    .ok_or("Windows worker egress pipes are unavailable")?;
                let mux = crate::worker_pipe_mux::WorkerPipeMux::server(reader, writer);
                let policy = neurust::permission::ToolAccessPolicy {
                    egress: destinations
                        .iter()
                        .map(|destination| neurust::permission::EgressGrant {
                            tool: request.tool.id.clone(),
                            host: destination.host.clone(),
                            ports: vec![destination.port],
                        })
                        .collect(),
                    ..neurust::permission::ToolAccessPolicy::default()
                };
                let execution_id = request.execution_id.clone();
                let fence_generation = request.fence_generation;
                let tool = request.tool.id.clone();
                self.egress_broker = Some(tokio::spawn(async move {
                    serve_windows_egress(mux, policy, tool, execution_id, fence_generation).await
                }));
            }
            if request.capabilities.workspace != WorkspaceAccess::None && !self.direct_workspace {
                let filesystem = workspace_filesystem(request)?;
                self.broker = process
                    .start_workspace_broker(filesystem)
                    .map_err(|error| format!("cannot start WorkspaceFs broker: {error}"))?;
            }
            if self.input.is_none() {
                let stdin = process.stdin.take().ok_or("Windows worker stdin is unavailable")?;
                let (output_handle, stderr_handle) = process
                    .duplicate_output_handles()
                    .map_err(|error| format!("cannot duplicate worker output handles: {error}"))?;
                let mut stderr = tokio::fs::File::from_std(std::fs::File::from(stderr_handle));
                self.input = Some(tokio::fs::File::from_std(std::fs::File::from(stdin)));
                self.output = Some(tokio::fs::File::from_std(std::fs::File::from(output_handle)));
                self.stderr_task = Some(tokio::spawn(async move {
                    let mut captured = Vec::new();
                    let mut buffer = [0_u8; 4096];
                    loop {
                        match tokio::io::AsyncReadExt::read(&mut stderr, &mut buffer).await {
                            Ok(0) | Err(_) => break,
                            Ok(count) => {
                                let remaining = 64 * 1024usize.saturating_sub(captured.len());
                                captured.extend_from_slice(&buffer[..count.min(remaining)]);
                            }
                        }
                    }
                    captured
                }));
            }
            if self.persistent {
                set_windows_egress_scope(
                    self.egress_scope.as_ref().expect("browser egress scope was initialized"),
                    Some(windows_egress_grant(request)),
                )
                .await?;
            }
            let exchange = async {
                let input = self.input.as_mut().ok_or("Windows worker stdin is unavailable")?;
                let output = self.output.as_mut().ok_or("Windows worker stdout is unavailable")?;
                write_request(input, request).await?;
                if !self.persistent {
                    input.shutdown().await.map_err(|error| error.to_string())?;
                }
                read_response(output, request).await
            }
            .await;
            if self.persistent
                && let Some(scope) = &self.egress_scope
            {
                set_windows_egress_scope(scope, None).await?;
            }
            match exchange {
                Ok(response) => {
                    self.executed = true;
                    Ok(response)
                }
                Err(error) => Err(error),
            }
        })
    }

    fn stop<'a>(&'a mut self) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let process_cleanup = match self.process.take() {
                Some(process) => tokio::task::spawn_blocking(move || process.terminate_and_reap())
                    .await
                    .map_err(|error| error.to_string())
                    .and_then(|result| result.map_err(|error| error.to_string())),
                None => Ok(()),
            };
            self.input.take();
            self.output.take();
            let broker_cleanup = match self.broker.take() {
                Some(broker) => tokio::task::spawn_blocking(move || broker.join())
                    .await
                    .map_err(|error| error.to_string())
                    .and_then(|result| {
                        result
                            .map_err(|_| "WorkspaceFs broker thread panicked".to_owned())?
                            .map_err(|error| error.to_string())
                    }),
                None => Ok(()),
            };
            let egress_cleanup = match self.egress_broker.take() {
                Some(broker) => {
                    broker.abort();
                    match broker.await {
                        Err(error) if error.is_cancelled() => Ok(()),
                        Err(error) => Err(error.to_string()),
                        Ok(result) => result,
                    }
                }
                None => Ok(()),
            };
            if let Some(stderr_task) = self.stderr_task.take() {
                let _ = stderr_task.await;
            }
            self.scratch.take();
            match (process_cleanup, broker_cleanup, egress_cleanup) {
                (Ok(()), Ok(()), Ok(())) => Ok(()),
                (Err(error), Ok(()), Ok(()))
                | (Ok(()), Err(error), Ok(()))
                | (Ok(()), Ok(()), Err(error)) => Err(error),
                (process, workspace, egress) => Err([process.err(), workspace.err(), egress.err()]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join("; ")),
            }
        })
    }
}

fn worker_scratch(sid: &str) -> Result<tempfile::TempDir, String> {
    let scratch =
        tempfile::tempdir().map_err(|error| format!("cannot create worker scratch: {error}"))?;
    let system_root = std::env::var_os("SystemRoot").ok_or("Windows SystemRoot is unavailable")?;
    let icacls = std::path::PathBuf::from(system_root).join("System32").join("icacls.exe");
    let principal = format!("*{sid}:(OI)(CI)M");
    let output = std::process::Command::new(icacls)
        .arg(scratch.path())
        .args(["/grant", &principal])
        .output()
        .map_err(|error| format!("cannot grant AppContainer access to private scratch: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "cannot grant AppContainer access to private scratch: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(scratch)
}

fn workspace_filesystem(
    request: &WorkerRequest,
) -> Result<Arc<dyn neurust::tool::WorkspaceFs>, String> {
    let root = request
        .capabilities
        .workspace_origin
        .as_deref()
        .ok_or("WorkspaceFs request has no admitted workspace root")?;
    let target = if request.capabilities.workspace == WorkspaceAccess::TargetWrite {
        Some(
            neurust::tool::WorkspacePath::new(
                request
                    .input
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or("target-write request has no target path")?,
            )
            .map_err(|error| format!("invalid target-write path: {error}"))?,
        )
    } else {
        None
    };
    let sensitive = request
        .capabilities
        .sensitive_read_paths
        .iter()
        .map(neurust::tool::WorkspacePath::new)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("invalid sensitive path grant: {error}"))?;
    neurust_tools::tool::open_workspace_fs(
        root,
        root,
        request.capabilities.workspace,
        target,
        sensitive,
        request.capabilities.external_workspace_roots.clone(),
        request.capabilities.allow_hardlink_writes,
    )
    .map_err(|error| format!("cannot open admitted WorkspaceFs capability: {error}"))
}

fn external_workspace_roots(
    approved: &[ApprovedExternalPath],
) -> Result<Vec<neurust::tool::worker::ExternalWorkspaceRoot>, Error> {
    approved
        .iter()
        .map(|grant| {
            let origin = grant.host_path.canonicalize().map_err(|error| {
                Error::msg(format!("cannot resolve approved external root: {error}"))
            })?;
            let metadata = origin.metadata().map_err(|error| {
                Error::msg(format!("cannot inspect approved external root: {error}"))
            })?;
            let alias = grant
                .tool_path
                .strip_prefix(Path::new("/workspace"))
                .map_err(|_| Error::msg("external root alias is outside the workspace namespace"))?
                .to_path_buf();
            Ok(neurust::tool::worker::ExternalWorkspaceRoot {
                origin,
                alias,
                exact_file: metadata.is_file(),
            })
        })
        .collect()
}

fn formatter_is_enabled(value: &Value) -> bool {
    serde_json::from_value::<neurust::config::FormatterConfig>(value.clone())
        .is_ok_and(|formatter| !formatter.is_off())
}

struct WorkerLimits {
    memory_bytes: u64,
    process_count: u32,
    timeout_ms: u64,
    output_bytes: u32,
}

fn limits(
    memory_bytes: u64,
    process_count: u32,
    timeout_ms: u64,
    output_bytes: u32,
) -> Result<WorkerLimits, String> {
    if memory_bytes == 0
        || process_count == 0
        || timeout_ms == 0
        || !(1..=16 * 1024 * 1024).contains(&output_bytes)
    {
        return Err("Windows worker resource limits are outside supported bounds".into());
    }
    Ok(WorkerLimits { memory_bytes, process_count, timeout_ms, output_bytes })
}

fn validate_egress_runtime(
    tool: &str,
    destinations: &[neurust::tool::NetworkDestination],
) -> Result<(), String> {
    if destinations.is_empty()
        || matches!(
            tool,
            neurust_tools::worker::WEBFETCH
                | neurust_tools::worker::WEBSEARCH
                | neurust_tools::worker::BROWSER
        )
    {
        Ok(())
    } else {
        Err(
            "Windows AppContainer workers cannot bind the local proxy sockets required by this tool; egress stays disabled until it uses inherited broker streams directly".into(),
        )
    }
}

async fn serve_windows_egress(
    mut mux: crate::worker_pipe_mux::WorkerPipeMux,
    policy: neurust::permission::ToolAccessPolicy,
    tool: String,
    execution_id: String,
    fence_generation: u64,
) -> Result<(), String> {
    let mut connections = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            accepted = mux.accept() => match accepted? {
                Some(channel) => {
                    let policy = policy.clone();
                    let tool = tool.clone();
                    let execution_id = execution_id.clone();
                    connections.spawn(async move {
                        crate::egress_broker::serve_connection(
                            channel,
                            crate::egress_broker::ExecutionGrant {
                                execution_id: &execution_id,
                                fence_generation,
                                tool: &tool,
                                policy: &policy,
                            },
                        )
                        .await
                    });
                }
                None => break,
            },
            Some(result) = connections.join_next(), if !connections.is_empty() => {
                if let Err(error) = result {
                    tracing::debug!(target: "picogent::worker", %error, "Windows egress broker stream task failed");
                }
            }
        }
    }
    while let Some(result) = connections.join_next().await {
        if let Err(error) = result {
            tracing::debug!(target: "picogent::worker", %error, "Windows egress broker stream task failed");
        }
    }
    Ok(())
}

fn windows_egress_grant(request: &WorkerRequest) -> WindowsEgressGrant {
    WindowsEgressGrant {
        policy: neurust::permission::ToolAccessPolicy {
            egress: request
                .capabilities
                .egress
                .iter()
                .map(|destination| neurust::permission::EgressGrant {
                    tool: request.tool.id.clone(),
                    host: destination.host.clone(),
                    ports: vec![destination.port],
                })
                .collect(),
            ..neurust::permission::ToolAccessPolicy::default()
        },
        tool: request.tool.id.clone(),
        execution_id: request.execution_id.clone(),
        fence_generation: request.fence_generation,
    }
}

async fn serve_windows_egress_dynamic(
    mut mux: crate::worker_pipe_mux::WorkerPipeMux,
    mut scope: tokio::sync::mpsc::UnboundedReceiver<WindowsEgressScopeCommand>,
) -> Result<(), String> {
    let mut connections = tokio::task::JoinSet::new();
    let mut active_grant: Option<WindowsEgressGrant> = None;
    loop {
        tokio::select! {
            accepted = mux.accept() => match accepted? {
                Some(channel) => {
                    let grant = active_grant.clone();
                    connections.spawn(async move {
                        if let Some(grant) = grant {
                            crate::egress_broker::serve_connection(
                                channel,
                                crate::egress_broker::ExecutionGrant {
                                    execution_id: &grant.execution_id,
                                    fence_generation: grant.fence_generation,
                                    tool: &grant.tool,
                                    policy: &grant.policy,
                                },
                            ).await
                        } else {
                            Ok(())
                        }
                    });
                }
                None => break,
            },
            command = scope.recv() => {
                let Some(command) = command else { break };
                connections.abort_all();
                while connections.join_next().await.is_some() {}
                active_grant = command.grant;
                let _ = command.acknowledged.send(());
            }
            Some(result) = connections.join_next(), if !connections.is_empty() => {
                if let Err(error) = result {
                    tracing::debug!(target: "picogent::worker", %error, "Windows egress broker stream task failed");
                }
            }
        }
    }
    connections.abort_all();
    while connections.join_next().await.is_some() {}
    Ok(())
}

async fn set_windows_egress_scope(
    sender: &tokio::sync::mpsc::UnboundedSender<WindowsEgressScopeCommand>,
    grant: Option<WindowsEgressGrant>,
) -> Result<(), String> {
    let (acknowledged, receiver) = tokio::sync::oneshot::channel();
    sender
        .send(WindowsEgressScopeCommand { grant, acknowledged })
        .map_err(|_| "Windows egress broker stopped before scope update".to_owned())?;
    receiver
        .await
        .map_err(|_| "Windows egress broker stopped before acknowledging scope update".to_owned())
}

fn windows_attestation(
    capabilities: &neurust::tool::worker::CapabilityManifest,
    limits: WorkerLimits,
    direct_workspace: bool,
) -> SandboxAttestation {
    let mut controls = vec![
        SandboxControl::WorkspaceBoundary,
        SandboxControl::NoDirectNetwork,
        SandboxControl::MemoryLimit,
        SandboxControl::ProcessLimit,
        SandboxControl::Timeout,
        SandboxControl::ProcessTreeTermination,
        SandboxControl::OutputLimit,
    ];
    let unavailable_controls = if direct_workspace {
        vec![SandboxControl::SecretMasking].into_iter().collect()
    } else {
        controls.push(SandboxControl::SecretMasking);
        Default::default()
    };
    if matches!(capabilities.workspace, WorkspaceAccess::ReadWrite | WorkspaceAccess::TargetWrite)
        && !capabilities.allow_hardlink_writes
    {
        controls.push(SandboxControl::HardlinkWriteGuard);
    }
    if !capabilities.egress.is_empty() {
        controls.push(SandboxControl::BrokeredEgress);
    }
    SandboxAttestation {
        backend_id: BACKEND_ID.to_owned(),
        controls: controls.into_iter().collect(),
        unavailable_controls,
        workspace: capabilities.workspace,
        workspace_origin: capabilities.workspace_origin.clone(),
        external_workspace_roots: capabilities.external_workspace_roots.clone(),
        sensitive_read_paths: capabilities.sensitive_read_paths.clone(),
        allow_hardlink_writes: capabilities.allow_hardlink_writes,
        memory_bytes: limits.memory_bytes,
        process_count: Some(limits.process_count),
        timeout_ms: limits.timeout_ms,
        output_bytes: limits.output_bytes,
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn windows_attestation_covers_workspace_broker_and_kernel_limits() {
        let root = PathBuf::from(r"C:\work");
        let capabilities = neurust::tool::worker::CapabilityManifest {
            workspace: WorkspaceAccess::ReadWrite,
            workspace_origin: Some(root.clone()),
            external_workspace_roots: Vec::new(),
            sensitive_read_paths: Vec::new(),
            allow_hardlink_writes: false,
            egress: vec![neurust::tool::NetworkDestination {
                host: "example.com".into(),
                port: 443,
            }],
            timeout_ms: 30_000,
            memory_bytes: 256 * 1024 * 1024,
            process_count: 1,
            output_bytes: 64 * 1024,
        };
        let limits = limits(
            capabilities.memory_bytes,
            capabilities.process_count,
            capabilities.timeout_ms,
            capabilities.output_bytes,
        )
        .expect("valid resource limits");
        let attestation = windows_attestation(&capabilities, limits, false);

        SandboxRequirements::for_capabilities(&capabilities)
            .verify(&attestation)
            .expect("Windows worker attests every required control");
        assert!(attestation.controls.contains(&SandboxControl::SecretMasking));
        assert!(attestation.controls.contains(&SandboxControl::HardlinkWriteGuard));
        assert!(attestation.controls.contains(&SandboxControl::BrokeredEgress));
        assert_eq!(attestation.workspace_origin, Some(root));
    }

    #[test]
    fn degraded_windows_attestation_discloses_missing_secret_masking() {
        let capabilities = neurust::tool::worker::CapabilityManifest {
            workspace: WorkspaceAccess::ReadWrite,
            workspace_origin: Some(PathBuf::from(r"C:\work")),
            external_workspace_roots: Vec::new(),
            sensitive_read_paths: Vec::new(),
            allow_hardlink_writes: false,
            egress: Vec::new(),
            timeout_ms: 30_000,
            memory_bytes: 256 * 1024 * 1024,
            process_count: 1,
            output_bytes: 64 * 1024,
        };
        let limits = limits(
            capabilities.memory_bytes,
            capabilities.process_count,
            capabilities.timeout_ms,
            capabilities.output_bytes,
        )
        .expect("valid resource limits");
        let attestation = windows_attestation(&capabilities, limits, true);
        let mut requirements = SandboxRequirements::for_capabilities(&capabilities);
        requirements.allowed_unavailable_controls.insert(SandboxControl::SecretMasking);

        requirements.verify(&attestation).expect("degraded profile is explicitly attested");
        assert!(!attestation.controls.contains(&SandboxControl::SecretMasking));
        assert!(attestation.unavailable_controls.contains(&SandboxControl::SecretMasking));
    }

    #[test]
    fn windows_backend_rejects_invalid_limits() {
        assert!(limits(0, 1, 1_000, 1).is_err());
        assert!(limits(1024, 0, 1_000, 1).is_err());
        assert!(limits(1024, 1, 0, 1).is_err());
        assert!(limits(1024, 1, 1_000, 16 * 1024 * 1024 + 1).is_err());
    }

    #[test]
    fn windows_executor_allows_only_direct_broker_stream_egress() {
        assert!(validate_egress_runtime(neurust_tools::worker::WEBFETCH, &[]).is_ok());
        let destination =
            neurust::tool::NetworkDestination { host: "docs.example.com".into(), port: 443 };
        assert!(
            validate_egress_runtime(
                neurust_tools::worker::WEBFETCH,
                std::slice::from_ref(&destination)
            )
            .is_ok()
        );
        assert!(
            validate_egress_runtime(
                neurust_tools::worker::WEBSEARCH,
                std::slice::from_ref(&destination)
            )
            .is_ok()
        );
        assert!(
            validate_egress_runtime(
                neurust_tools::worker::BROWSER,
                std::slice::from_ref(&destination)
            )
            .is_ok()
        );
        let error = validate_egress_runtime(neurust_tools::worker::SHELL, &[destination])
            .expect_err("the built-in runtime still requires worker-local proxy sockets");
        assert!(error.contains("inherited broker streams directly"));
    }

    #[test]
    fn browser_egress_grant_binds_one_call_and_its_destination_set() {
        let request = WorkerRequest {
            protocol: neurust::tool::worker::PROTOCOL_VERSION,
            execution_id: "exec_browser_2".into(),
            fence_generation: 2,
            session_id: "session_a".into(),
            call_id: "call_b".into(),
            tool: neurust::tool::worker::WorkerSpec::new(
                neurust_tools::worker::BROWSER,
                Value::Null,
                WorkspaceAccess::None,
                neurust::tool::worker::DefaultResourceLimits {
                    memory_bytes: 1024,
                    process_count: 1,
                    output_bytes: 1024,
                },
                1000,
                1000,
            ),
            input: Value::Null,
            policy_generation: 3,
            capabilities: neurust::tool::worker::CapabilityManifest {
                workspace: WorkspaceAccess::None,
                workspace_origin: Some(PathBuf::from(r"C:\work")),
                external_workspace_roots: Vec::new(),
                sensitive_read_paths: Vec::new(),
                allow_hardlink_writes: false,
                egress: vec![neurust::tool::NetworkDestination {
                    host: "docs.example.com".into(),
                    port: 443,
                }],
                timeout_ms: 1000,
                memory_bytes: 1024,
                process_count: 1,
                output_bytes: 1024,
            },
        };
        let grant = windows_egress_grant(&request);

        assert_eq!(grant.execution_id, "exec_browser_2");
        assert_eq!(grant.fence_generation, 2);
        assert_eq!(grant.tool, neurust_tools::worker::BROWSER);
        assert_eq!(grant.policy.egress.len(), 1);
        assert_eq!(grant.policy.egress[0].host, "docs.example.com");
        assert_eq!(grant.policy.egress[0].ports, [443]);
    }

    #[tokio::test]
    async fn backend_health_checks_job_and_appcontainer_primitives() {
        WindowsSandboxExecutor::new()
            .verify_backend()
            .await
            .expect("Windows AppContainer backend health probe");
    }

    #[tokio::test]
    async fn inherited_pipe_egress_is_fenced_and_relays_only_through_the_daemon() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let destination = neurust::tool::NetworkDestination { host: "127.0.0.1".into(), port };
        let echo = tokio::spawn(async move {
            let (mut connection, _) = listener.accept().await.unwrap();
            let mut request = [0; 4];
            connection.read_exact(&mut request).await.unwrap();
            assert_eq!(&request, b"ping");
            connection.write_all(b"pong").await.unwrap();
        });

        let (daemon_to_worker, worker_from_daemon) = tokio::io::duplex(4096);
        let (worker_to_daemon, daemon_from_worker) = tokio::io::duplex(4096);
        let broker = tokio::spawn(serve_windows_egress(
            crate::worker_pipe_mux::WorkerPipeMux::server(worker_to_daemon, daemon_to_worker),
            neurust::permission::ToolAccessPolicy {
                egress: vec![neurust::permission::EgressGrant {
                    tool: "shell".into(),
                    host: destination.host.clone(),
                    ports: vec![destination.port],
                }],
                ..neurust::permission::ToolAccessPolicy::default()
            },
            "shell".into(),
            "exec_pipe_test".into(),
            7,
        ));
        let mut worker_mux =
            crate::worker_pipe_mux::WorkerPipeMux::client(worker_from_daemon, daemon_from_worker);
        let mut stream = worker_mux.open().await.unwrap();
        let open = neurust::tool::worker::EgressOpenRequest {
            protocol: neurust::tool::worker::PROTOCOL_VERSION,
            execution_id: "exec_pipe_test".into(),
            fence_generation: 7,
            request_id: "request_pipe_test".into(),
            destination,
        };
        neurust::tool::worker::write_egress_open(&mut stream, &open).await.unwrap();
        let response =
            neurust::tool::worker::read_egress_open_response(&mut stream, &open).await.unwrap();
        assert_eq!(response.status, neurust::tool::worker::EgressOpenStatus::Connected);
        stream.write_all(b"ping").await.unwrap();
        stream.shutdown().await.unwrap();
        let mut reply = Vec::new();
        tokio::time::timeout(Duration::from_secs(3), stream.read_to_end(&mut reply))
            .await
            .expect("broker stream completes")
            .unwrap();
        assert_eq!(reply, b"pong");
        echo.await.unwrap();
        drop(worker_mux);
        broker.abort();
        let _ = broker.await;
    }

    #[tokio::test]
    async fn persistent_browser_egress_revocation_closes_active_streams_before_ack() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accepted = tokio::spawn(async move { listener.accept().await.unwrap().0 });
        let (daemon_to_worker, worker_from_daemon) = tokio::io::duplex(4096);
        let (worker_to_daemon, daemon_from_worker) = tokio::io::duplex(4096);
        let (scope, receiver) = tokio::sync::mpsc::unbounded_channel();
        let broker = tokio::spawn(serve_windows_egress_dynamic(
            crate::worker_pipe_mux::WorkerPipeMux::server(worker_to_daemon, daemon_to_worker),
            receiver,
        ));
        let destination = neurust::tool::NetworkDestination { host: "127.0.0.1".into(), port };
        set_windows_egress_scope(
            &scope,
            Some(WindowsEgressGrant {
                policy: neurust::permission::ToolAccessPolicy {
                    egress: vec![neurust::permission::EgressGrant {
                        tool: neurust_tools::worker::BROWSER.into(),
                        host: destination.host.clone(),
                        ports: vec![destination.port],
                    }],
                    ..neurust::permission::ToolAccessPolicy::default()
                },
                tool: neurust_tools::worker::BROWSER.into(),
                execution_id: "exec_active_call".into(),
                fence_generation: 5,
            }),
        )
        .await
        .unwrap();
        let mut worker_mux =
            crate::worker_pipe_mux::WorkerPipeMux::client(worker_from_daemon, daemon_from_worker);
        let mut stream = worker_mux.open().await.unwrap();
        let open = neurust::tool::worker::EgressOpenRequest {
            protocol: neurust::tool::worker::PROTOCOL_VERSION,
            execution_id: "exec_active_call".into(),
            fence_generation: 5,
            request_id: "request_in_active_call".into(),
            destination,
        };
        neurust::tool::worker::write_egress_open(&mut stream, &open).await.unwrap();
        let response =
            neurust::tool::worker::read_egress_open_response(&mut stream, &open).await.unwrap();
        assert_eq!(response.status, neurust::tool::worker::EgressOpenStatus::Connected);
        let mut upstream = accepted.await.unwrap();

        tokio::time::timeout(Duration::from_secs(2), set_windows_egress_scope(&scope, None))
            .await
            .expect("revocation waits for active stream teardown")
            .unwrap();
        let mut after_revoke = Vec::new();
        tokio::time::timeout(Duration::from_secs(2), stream.read_to_end(&mut after_revoke))
            .await
            .expect("revoked worker stream closes promptly")
            .unwrap();
        assert!(after_revoke.is_empty());
        let mut extra = [0_u8; 1];
        assert_eq!(upstream.read(&mut extra).await.unwrap(), 0);
        drop(worker_mux);
        broker.abort();
        let _ = broker.await;
    }
}
