//! Windows AppContainer executor for workspace tools whose filesystem access
//! is provided through the daemon-owned `WorkspaceFs` broker.

use crate::worker_sandbox::{ToolExecutionRoute, execution_route};
use futures_util::future::BoxFuture;
use neurust::error::Error;
use neurust::sandbox::{
    SandboxAttestation, SandboxBackend, SandboxCallAttestation, SandboxCallRequirements,
    SandboxControl, SandboxLaunchSpec, SandboxRequirements, SandboxWorkerKind, SandboxedWorker,
};
use neurust::tool::worker::{
    WorkerOutcome, WorkerRequest, WorkspaceAccess, read_response, write_request,
};
use neurust::tool::{
    ApprovedExternalPath, Tool, ToolContext, ToolExecutionCapabilities, ToolExecutor, ToolOutput,
};
use serde_json::Value;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;

const BACKEND_ID: &str = "windows.appcontainer-workspace-broker";
const SUPPORTED_WORKERS: &[&str] = &[
    picogent_tools::worker::READ,
    picogent_tools::worker::GLOB,
    picogent_tools::worker::GREP,
    picogent_tools::worker::WRITE,
    picogent_tools::worker::EDIT,
    picogent_tools::worker::PATCH,
    picogent_tools::worker::FORMATTER,
    picogent_tools::worker::WEBFETCH,
    picogent_tools::worker::WEBSEARCH,
    picogent_tools::worker::SHELL,
    picogent_tools::tool::browser::WORKER_ID,
    picogent_tools::tool::lsp::WORKER_ID,
];

fn worker_entrypoint_argument(worker_id: &str) -> &'static str {
    match worker_id {
        picogent_tools::tool::browser::WORKER_ID => "__browser_worker",
        picogent_tools::tool::lsp::WORKER_ID => "__lsp_worker",
        _ => "__worker",
    }
}

pub struct WindowsSandboxExecutor {
    worker_executable: Option<std::path::PathBuf>,
}

struct WindowsSandboxBackend {
    worker_executable: std::path::PathBuf,
}

struct WindowsSandboxedWorker {
    attestation: SandboxAttestation,
    process: Option<picogent_sandbox_windows::windows_worker::WindowsWorkerProcess>,
    scratch: Option<tempfile::TempDir>,
    broker: Option<std::thread::JoinHandle<io::Result<()>>>,
    egress_broker: Option<tokio::task::JoinHandle<Result<(), String>>>,
    stderr_task: Option<tokio::task::JoinHandle<Vec<u8>>>,
    executed: bool,
    direct_workspace: bool,
}

impl WindowsSandboxExecutor {
    pub fn new() -> Self {
        Self { worker_executable: None }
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
        let job = picogent_sandbox_windows::windows_worker::create_worker_job(
            limits.memory_bytes,
            limits.process_count,
        )
        .map_err(|error| format!("Windows job limits are unavailable: {error}"))?;
        drop(job);
        tracing::debug!(
            target: "picogent::sandbox",
            "Windows Job Object limits are available; secure workers also require an explicitly registered AppContainer profile"
        );
        Ok(())
    }
}

impl Default for WindowsSandboxExecutor {
    fn default() -> Self {
        Self::new()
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
                    "this Windows backend supports brokered workspace tools and web tools, plus degraded direct-ACL shell and LSP workers; MCP and other networked workers are unavailable",
                ));
            }
            let worker_id = tool.worker_spec().map(|worker| worker.id.clone());
            let direct_workspace = worker_id.as_deref().is_some_and(|worker_id| {
                matches!(
                    worker_id,
                    picogent_tools::worker::SHELL | picogent_tools::tool::lsp::WORKER_ID
                )
            });
            if worker_id.as_deref() == Some(picogent_tools::worker::SHELL)
                && input.get("background").and_then(Value::as_bool).unwrap_or(false)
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
            let off = request.capabilities.sandbox_mode == neurust::permission::SandboxMode::Off;
            if direct_workspace
                && request.capabilities.sandbox_mode == neurust::permission::SandboxMode::Secure
            {
                return Err(Error::tool(
                    tool.name(),
                    "secure Windows path-based workers cannot mask common secret files; select minimal mode and acknowledge the leak",
                ));
            }
            validate_egress_runtime(&request.tool.id, &request.capabilities.egress)
                .map_err(|error| Error::tool(tool.name(), error))?;
            if direct_workspace && !request.capabilities.external_workspace_roots.is_empty() {
                return Err(Error::tool(
                    tool.name(),
                    "Windows degraded path-based access cannot include external workspace roots",
                ));
            }
            let root = context.workspace_root.canonicalize().map_err(|error| {
                Error::tool(tool.name(), format!("cannot resolve workspace: {error}"))
            })?;
            request.capabilities.workspace_origin = Some(root.clone());
            request.capabilities.external_workspace_roots =
                external_workspace_roots(&capabilities.approved_external_paths)?;
            if request.tool.id != picogent_tools::worker::FORMATTER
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
                arguments: vec![worker_entrypoint_argument(&request.tool.id).to_owned()],
                environment: Vec::new(),
                executable_paths: Vec::new(),
                working_directory: None,
                allowed_unavailable_controls: if off {
                    SandboxRequirements::for_capabilities(&request.capabilities)
                        .allowed_unavailable_controls
                } else if direct_workspace
                    && request.capabilities.sandbox_mode
                        == neurust::permission::SandboxMode::Minimal
                {
                    [SandboxControl::SecretMasking].into_iter().collect()
                } else {
                    Default::default()
                },
            };
            let backend = WindowsSandboxBackend { worker_executable: executable };
            let mut lease =
                backend.launch(spec).await.map_err(|error| Error::tool(tool.name(), error))?;
            let verified_attestation = lease.attestation().clone();
            let destinations = request.capabilities.egress.clone();
            let mut call_requirements =
                SandboxCallRequirements::for_worker(&request, destinations.clone());
            if off {
                call_requirements.allowed_unavailable_controls =
                    SandboxRequirements::for_worker(&request)
                        .allowed_unavailable_controls
                        .intersection(&call_requirements.controls)
                        .copied()
                        .collect();
            }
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
                WorkerOutcome::Completed { mut output } => {
                    attach_verified_controls(&mut output, &verified_attestation);
                    Ok(output)
                }
                WorkerOutcome::Failed { kind, message } => {
                    Err(Error::tool(tool.name(), format!("{kind:?}: {message}")))
                }
            }
        })
    }
}

fn attach_verified_controls(output: &mut ToolOutput, attestation: &SandboxAttestation) {
    let mut metadata = match std::mem::replace(&mut output.metadata, Value::Null) {
        Value::Object(metadata) => metadata,
        _ => serde_json::Map::new(),
    };
    metadata.insert("verified_controls".to_owned(), attestation.verified_controls_snapshot());
    output.metadata = Value::Object(metadata);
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
        let direct_workspace = matches!(
            &spec.kind,
            SandboxWorkerKind::Tool { worker, .. }
                if matches!(worker.id.as_str(), picogent_tools::worker::SHELL | picogent_tools::tool::lsp::WORKER_ID)
        );
        match &spec.kind {
            SandboxWorkerKind::Tool { session_id, worker }
                if !session_id.is_empty()
                    && SUPPORTED_WORKERS.contains(&worker.id.as_str())
                    && spec.arguments == [worker_entrypoint_argument(&worker.id)] => {}
            _ => return Err("Windows worker launch identity or entrypoint is invalid".into()),
        }
        let off = spec.capabilities.sandbox_mode == neurust::permission::SandboxMode::Off;
        if !spec.environment.is_empty()
            || !spec.executable_paths.is_empty()
            || spec.working_directory.is_some()
            || spec.allowed_unavailable_controls
                != if off {
                    SandboxRequirements::for_capabilities(&spec.capabilities)
                        .allowed_unavailable_controls
                } else if direct_workspace
                    && spec.capabilities.sandbox_mode == neurust::permission::SandboxMode::Minimal
                {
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
            return Err("Windows degraded path-based access does not support external roots".into());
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
        let sid = if off {
            String::new()
        } else {
            picogent_sandbox_windows::windows_worker::workspace_sid(&canonical_root)
                .map_err(|error| format!("cannot derive the AppContainer identity: {error}"))?
        };
        let scratch = if off {
            tempfile::tempdir().map_err(|error| format!("cannot create worker scratch: {error}"))?
        } else {
            worker_scratch(&sid)?
        };
        let workspace_isolation = if direct_workspace || off {
            picogent_sandbox_windows::windows_worker::WorkspaceIsolation::DirectAcl
        } else {
            picogent_sandbox_windows::windows_worker::WorkspaceIsolation::Brokered
        };
        let worker_id = match &spec.kind {
            SandboxWorkerKind::Tool { worker, .. } => worker.id.as_str(),
            SandboxWorkerKind::McpServer { .. } => "",
        };
        let entrypoint = match worker_id {
            picogent_tools::tool::browser::WORKER_ID => {
                picogent_sandbox_windows::windows_worker::WorkerEntrypoint::Browser
            }
            picogent_tools::tool::lsp::WORKER_ID => {
                picogent_sandbox_windows::windows_worker::WorkerEntrypoint::Lsp
            }
            _ => picogent_sandbox_windows::windows_worker::WorkerEntrypoint::Standard,
        };
        let process = picogent_sandbox_windows::windows_worker::spawn_worker_for_image(
            picogent_sandbox_windows::windows_worker::WindowsWorkerLaunch {
                sandbox_mode: if off {
                    picogent_sandbox_windows::windows_worker::WorkerSandboxMode::Off
                } else {
                    picogent_sandbox_windows::windows_worker::WorkerSandboxMode::AppContainer
                },
                image: approved_image,
                sid,
                workspace: canonical_root,
                access: spec.capabilities.workspace,
                scratch: scratch.path().to_path_buf(),
                egress_broker: spec.capabilities.network_scope.is_none_or(|scope| {
                    scope == neurust::permission::NetworkScope::BrokeredDestinations
                }) && !spec.capabilities.egress.is_empty(),
                network_scope: spec.capabilities.network_scope,
                entrypoint,
                memory_bytes: effective.memory_bytes,
                process_count: effective.process_count,
                workspace_isolation,
            },
        )
        .map_err(|error| {
            if !off && error.raw_os_error() == Some(2) {
                format!(
                    "cannot start the AppContainer worker; register this workspace first with `picogent worker register`: {error}"
                )
            } else {
                format!("cannot start verified Windows worker: {error}")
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
        };
        Ok(Box::new(sandboxed))
    }
}

impl SandboxedWorker for WindowsSandboxedWorker {
    fn attestation(&self) -> &SandboxAttestation {
        &self.attestation
    }

    fn abort(&mut self) -> Result<(), String> {
        let process = self
            .process
            .as_ref()
            .map(picogent_sandbox_windows::windows_worker::WindowsWorkerProcess::abort)
            .transpose()
            .map(|_| ())
            .map_err(|error| format!("cannot abort Windows worker tree: {error}"));
        if let Some(broker) = self.egress_broker.take() {
            broker.abort();
        }
        if let Some(stderr_task) = self.stderr_task.take() {
            stderr_task.abort();
        }
        self.broker.take();
        process
    }

    fn execute<'a>(
        &'a mut self,
        request: &'a WorkerRequest,
        requirements: &'a SandboxCallRequirements,
        verify_call: &'a (dyn Fn(&SandboxCallAttestation) -> Result<(), String> + Send + Sync),
    ) -> BoxFuture<'a, Result<neurust::tool::worker::WorkerResponse, String>> {
        Box::pin(async move {
            if self.executed {
                return Err("Windows worker leases accept one call only".into());
            }
            requirements.verify_request(request)?;
            let destinations = request.capabilities.egress.clone();
            let scope = request.capabilities.network_scope.unwrap_or_default();
            let off = request.capabilities.sandbox_mode == neurust::permission::SandboxMode::Off;
            let broker_egress = scope == neurust::permission::NetworkScope::BrokeredDestinations
                && !destinations.is_empty();
            let call = SandboxCallAttestation {
                backend_id: BACKEND_ID.to_owned(),
                session_id: request.session_id.clone(),
                execution_id: request.execution_id.clone(),
                fence_generation: request.fence_generation,
                call_id: request.call_id.clone(),
                tool: request.tool.id.clone(),
                controls: [
                    if off {
                        SandboxControl::UnrestrictedNetwork
                    } else {
                        network_scope_control(scope)
                    },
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
            if broker_egress {
                let (reader, writer) = process
                    .take_egress_broker()
                    .ok_or("Windows worker egress pipes are unavailable")?;
                let mux = picogent_sandbox_windows::worker_pipe_mux::WorkerPipeMux::server(
                    reader, writer,
                );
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
            let stdin = process.stdin.take().ok_or("Windows worker stdin is unavailable")?;
            let (output_handle, stderr_handle) = process
                .duplicate_output_handles()
                .map_err(|error| format!("cannot duplicate worker output handles: {error}"))?;
            let output = std::fs::File::from(output_handle);
            let stderr = std::fs::File::from(stderr_handle);
            let mut input = tokio::fs::File::from_std(std::fs::File::from(stdin));
            let mut output = tokio::fs::File::from_std(output);
            let mut stderr = tokio::fs::File::from_std(stderr);
            let stderr_task = tokio::spawn(async move {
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
            });
            let exchange = async {
                write_request(&mut input, request).await?;
                input.shutdown().await.map_err(|error| error.to_string())?;
                drop(input);
                read_response(&mut output, request).await
            }
            .await;
            match exchange {
                Ok(response) => {
                    self.stderr_task = Some(stderr_task);
                    self.executed = true;
                    Ok(response)
                }
                Err(error) => {
                    let stderr = stderr_task.await.unwrap_or_default();
                    if stderr.is_empty() {
                        Err(error)
                    } else {
                        Err(format!("{error}; worker stderr: {}", String::from_utf8_lossy(&stderr)))
                    }
                }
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
    picogent_tools::tool::open_workspace_fs(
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
        || tool == picogent_tools::tool::browser::WORKER_ID
        || matches!(tool, picogent_tools::worker::WEBFETCH | picogent_tools::worker::WEBSEARCH)
    {
        Ok(())
    } else {
        Err(
            "Windows AppContainer egress is unavailable for this tool until it uses inherited broker streams directly".into(),
        )
    }
}

async fn serve_windows_egress(
    mut mux: picogent_sandbox_windows::worker_pipe_mux::WorkerPipeMux,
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

fn windows_attestation(
    capabilities: &neurust::tool::worker::CapabilityManifest,
    limits: WorkerLimits,
    direct_workspace: bool,
) -> SandboxAttestation {
    let off = capabilities.sandbox_mode == neurust::permission::SandboxMode::Off;
    let scope = if off {
        neurust::permission::NetworkScope::Unrestricted
    } else {
        capabilities.network_scope.unwrap_or_default()
    };
    let mut requirements = SandboxRequirements::for_capabilities(capabilities);
    let mut unavailable_controls = requirements.allowed_unavailable_controls.clone();
    if direct_workspace {
        unavailable_controls.insert(SandboxControl::SecretMasking);
    }
    requirements.allowed_unavailable_controls = unavailable_controls.clone();
    let mut controls = requirements.controls;
    for unavailable in &unavailable_controls {
        controls.remove(unavailable);
    }
    if direct_workspace {
        controls.remove(&SandboxControl::SecretMasking);
    }
    controls.insert(if off {
        SandboxControl::UnrestrictedNetwork
    } else {
        network_scope_control(scope)
    });
    SandboxAttestation {
        backend_id: BACKEND_ID.to_owned(),
        controls,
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

fn network_scope_control(scope: neurust::permission::NetworkScope) -> SandboxControl {
    match scope {
        neurust::permission::NetworkScope::BrokeredDestinations => SandboxControl::NoDirectNetwork,
        neurust::permission::NetworkScope::DirectPublic => SandboxControl::DirectPublicNetwork,
        neurust::permission::NetworkScope::PrivateOnly => SandboxControl::PrivateNetwork,
        neurust::permission::NetworkScope::Unrestricted => SandboxControl::UnrestrictedNetwork,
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
            sandbox_mode: neurust::permission::SandboxMode::Secure,
            network_scope: None,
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
    fn windows_network_attestation_matches_each_browser_scope() {
        for (scope, expected) in [
            (
                neurust::permission::NetworkScope::BrokeredDestinations,
                SandboxControl::NoDirectNetwork,
            ),
            (neurust::permission::NetworkScope::DirectPublic, SandboxControl::DirectPublicNetwork),
            (neurust::permission::NetworkScope::PrivateOnly, SandboxControl::PrivateNetwork),
            (neurust::permission::NetworkScope::Unrestricted, SandboxControl::UnrestrictedNetwork),
        ] {
            let capabilities = neurust::tool::worker::CapabilityManifest {
                workspace: WorkspaceAccess::None,
                sandbox_mode: neurust::permission::SandboxMode::Secure,
                network_scope: Some(scope),
                workspace_origin: None,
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
            let attestation = windows_attestation(&capabilities, limits, false);
            SandboxRequirements::for_capabilities(&capabilities)
                .verify(&attestation)
                .expect("attestation matches selected network scope");
            assert!(attestation.controls.contains(&expected));
            assert_eq!(
                attestation
                    .controls
                    .iter()
                    .filter(|control| {
                        matches!(
                            control,
                            SandboxControl::NoDirectNetwork
                                | SandboxControl::DirectPublicNetwork
                                | SandboxControl::PrivateNetwork
                                | SandboxControl::UnrestrictedNetwork
                        )
                    })
                    .count(),
                1
            );
        }
    }

    #[test]
    fn degraded_windows_attestation_discloses_missing_secret_masking() {
        let capabilities = neurust::tool::worker::CapabilityManifest {
            workspace: WorkspaceAccess::ReadWrite,
            sandbox_mode: neurust::permission::SandboxMode::Secure,
            network_scope: None,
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
    fn off_windows_attestation_discloses_unconfined_workspace_and_network() {
        let capabilities = neurust::tool::worker::CapabilityManifest {
            workspace: WorkspaceAccess::ReadWrite,
            sandbox_mode: neurust::permission::SandboxMode::Off,
            network_scope: Some(neurust::permission::NetworkScope::BrokeredDestinations),
            workspace_origin: Some(PathBuf::from(r"C:\work")),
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
        let requirements = SandboxRequirements::for_capabilities(&capabilities);

        requirements.verify(&attestation).expect("Off profile explicitly reports missing controls");
        for control in [
            SandboxControl::WorkspaceBoundary,
            SandboxControl::SecretMasking,
            SandboxControl::HardlinkWriteGuard,
            SandboxControl::BrokeredEgress,
        ] {
            assert!(attestation.unavailable_controls.contains(&control), "{control:?}");
            assert!(!attestation.controls.contains(&control), "{control:?}");
        }
        assert!(attestation.controls.contains(&SandboxControl::UnrestrictedNetwork));
        assert!(attestation.controls.contains(&SandboxControl::MemoryLimit));
        assert!(attestation.controls.contains(&SandboxControl::ProcessLimit));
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
        assert!(validate_egress_runtime(picogent_tools::worker::WEBFETCH, &[]).is_ok());
        let destination =
            neurust::tool::NetworkDestination { host: "docs.example.com".into(), port: 443 };
        assert!(
            validate_egress_runtime(
                picogent_tools::worker::WEBFETCH,
                std::slice::from_ref(&destination)
            )
            .is_ok()
        );
        assert!(
            validate_egress_runtime(
                picogent_tools::worker::WEBSEARCH,
                std::slice::from_ref(&destination)
            )
            .is_ok()
        );
        let error = validate_egress_runtime(picogent_tools::worker::SHELL, &[destination])
            .expect_err("the built-in runtime still requires worker-local proxy sockets");
        assert!(error.contains("inherited broker streams directly"));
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
            picogent_sandbox_windows::worker_pipe_mux::WorkerPipeMux::server(
                worker_to_daemon,
                daemon_to_worker,
            ),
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
        let mut worker_mux = picogent_sandbox_windows::worker_pipe_mux::WorkerPipeMux::client(
            worker_from_daemon,
            daemon_from_worker,
        );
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
}
