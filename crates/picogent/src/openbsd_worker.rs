//! OpenBSD workspace workers under `unveil` and `pledge`.
//!
//! The workspace directory descriptor is inherited before the worker starts.
//! The child changes directory through that descriptor, unveils that pinned
//! directory with the admitted access, locks the veil, and pledges only the
//! path and stdio promises needed for that access. This omits network, Unix
//! sockets, process creation, and exec promises.

use futures_util::future::BoxFuture;
use neurust::error::Error;
use neurust::sandbox::{
    SandboxAttestation, SandboxBackend, SandboxCallAttestation, SandboxCallRequirements,
    SandboxLaunchSpec, SandboxRequirements, SandboxWorkerKind, SandboxWorkerLease, SandboxedWorker,
};
use neurust::tool::worker::{
    WorkerRequest, WorkerResponse, WorkspaceAccess, read_response, write_request,
};
use neurust::tool::{
    Tool, ToolContext, ToolExecutionCapabilities, ToolExecutor, ToolOutput, WorkerCallIdentity,
};
use std::collections::BTreeSet;
use std::ffi::{CStr, CString};
use std::fs::File;
use std::io::{self, Write};
use std::mem::ManuallyDrop;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

const BACKEND_ID: &str = "openbsd.pledge-unveil";
const WORKSPACE_FD: RawFd = 3;
const READY_FD: RawFd = 4;
const WORKSPACE_ACCESS_ENV: &str = "NEURUST_OPENBSD_WORKSPACE_ACCESS";
const READ_ONLY_PROMISES: &CStr = c"stdio rpath";
const READ_WRITE_PROMISES: &CStr = c"stdio rpath wpath cpath";
const READ_ONLY_UNVEIL: &CStr = c"r";
const READ_WRITE_UNVEIL: &CStr = c"rwc";
const SUPPORTED_WORKERS: [&str; 6] = [
    neurust_tools::worker::READ,
    neurust_tools::worker::GLOB,
    neurust_tools::worker::GREP,
    neurust_tools::worker::WRITE,
    neurust_tools::worker::EDIT,
    neurust_tools::worker::PATCH,
];

/// Apply the worker's filesystem and syscall policy before runtime setup or
/// request parsing. The launcher pins the workspace descriptor as fd 3 and
/// sets the worker's current directory to that same directory object.
pub fn enter_worker_capability_mode() -> Result<(), String> {
    if std::env::var_os("NEURUST_CAPABILITY_MODE").as_deref()
        != Some(std::ffi::OsStr::new("openbsd"))
        || std::env::var_os("NEURUST_WORKSPACE_FD").as_deref() != Some(std::ffi::OsStr::new("3"))
        || std::env::var_os("NEURUST_EXTERNAL_WORKSPACE_FDS").is_some()
        || std::env::var_os("NEURUST_WORKER_NO_AMBIENT_FILESYSTEM").as_deref()
            != Some(std::ffi::OsStr::new("1"))
    {
        return Err("OpenBSD worker launch descriptors are invalid".into());
    }
    let workspace_access = match std::env::var(WORKSPACE_ACCESS_ENV).as_deref() {
        Ok("read-only") => WorkspaceAccess::ReadOnly,
        Ok("read-write") => WorkspaceAccess::ReadWrite,
        _ => return Err("OpenBSD worker workspace access declaration is invalid".into()),
    };

    let workspace = ManuallyDrop::new(unsafe {
        // SAFETY: only the Picogent launcher selects fd 3, and this wrapper
        // must leave it open for Neurust's descriptor adopter.
        File::from_raw_fd(WORKSPACE_FD)
    });
    if !workspace
        .metadata()
        .map_err(|error| format!("cannot inspect OpenBSD workspace descriptor: {error}"))?
        .is_dir()
    {
        return Err("OpenBSD workspace descriptor is not a directory".into());
    }

    // SAFETY: both arguments are static NUL-terminated C strings, and this
    // child has already changed directory to the pinned workspace descriptor.
    let (promises, unveil_permissions) = policy_for(workspace_access)?;
    if unsafe { libc::unveil(c".".as_ptr(), unveil_permissions.as_ptr()) } < 0 {
        return Err(format!("cannot unveil OpenBSD workspace: {}", io::Error::last_os_error()));
    }
    // SAFETY: OpenBSD uses two null pointers to lock the process unveil list.
    if unsafe { libc::unveil(std::ptr::null(), std::ptr::null()) } < 0 {
        return Err(format!("cannot lock OpenBSD filesystem veil: {}", io::Error::last_os_error()));
    }
    // SAFETY: both arguments are static NUL-terminated C strings.
    if unsafe { libc::pledge(promises.as_ptr(), c"".as_ptr()) } < 0 {
        return Err(format!("cannot pledge OpenBSD worker: {}", io::Error::last_os_error()));
    }

    let mut ready = unsafe {
        // SAFETY: fd 4 is the dedicated readiness pipe installed by the
        // launcher and closed by the parent after the child starts.
        File::from_raw_fd(READY_FD)
    };
    ready
        .write_all(&[1])
        .map_err(|error| format!("cannot report OpenBSD worker readiness: {error}"))?;
    Ok(())
}

fn policy_for(access: WorkspaceAccess) -> Result<(&'static CStr, &'static CStr), String> {
    match access {
        WorkspaceAccess::ReadOnly => Ok((READ_ONLY_PROMISES, READ_ONLY_UNVEIL)),
        WorkspaceAccess::ReadWrite => Ok((READ_WRITE_PROMISES, READ_WRITE_UNVEIL)),
        WorkspaceAccess::None | WorkspaceAccess::TargetWrite => {
            Err("OpenBSD workers require read-only or read-write workspace access".into())
        }
    }
}

/// Check host limits used by the OpenBSD worker profile.
pub(crate) fn verify_kernel() -> Result<(), String> {
    let mut current = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: `current` points to a writable rlimit structure.
    if unsafe { libc::getrlimit(libc::RLIMIT_DATA, &mut current) } < 0 {
        return Err(format!("OpenBSD RLIMIT_DATA is unavailable: {}", io::Error::last_os_error()));
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct OpenBsdExecutor;

impl OpenBsdExecutor {
    async fn execute_worker(
        &self,
        tool: Arc<dyn Tool>,
        context: &ToolContext,
        input: serde_json::Value,
        capabilities: ToolExecutionCapabilities,
    ) -> Result<ToolOutput, String> {
        let worker = tool
            .worker_spec()
            .ok_or_else(|| format!("tool `{}` has no worker contract", tool.name()))?;
        if !SUPPORTED_WORKERS.contains(&worker.id.as_str()) {
            return Err(format!("OpenBSD pledge/unveil does not support `{}`", worker.id));
        }
        crate::worker_sandbox::verify_hardlink_write_snapshot(
            tool.as_ref(),
            context,
            &input,
            &capabilities,
        )?;

        let mut request = capabilities.worker_request(
            tool.as_ref(),
            input,
            WorkerCallIdentity {
                execution_id: format!("exec_{}", neurust::id::ascending()),
                fence_generation: 1,
                session_id: context.session_id.clone(),
                policy_generation: capabilities.policy_generation,
                call_id: context.call_id.clone(),
            },
        )?;
        let workspace_origin = context
            .workspace_root
            .canonicalize()
            .map_err(|error| format!("cannot resolve worker workspace: {error}"))?;
        request.capabilities.workspace_origin = Some(workspace_origin);
        if !matches!(
            request.capabilities.workspace,
            WorkspaceAccess::ReadOnly | WorkspaceAccess::ReadWrite
        ) || request.capabilities.process_count != 1
            || !request.capabilities.external_workspace_roots.is_empty()
            || !request.capabilities.egress.is_empty()
            || !capabilities.approved_external_paths.is_empty()
        {
            return Err(
                "OpenBSD workers require one workspace root, one process, and no network grant"
                    .into(),
            );
        }
        if let Some(output) = tool.prepare_worker(context, &request.input, &capabilities).await? {
            return Ok(output);
        }
        crate::worker_sandbox::verify_hardlink_write_snapshot(
            tool.as_ref(),
            context,
            &request.input,
            &capabilities,
        )?;

        let limits = crate::worker_sandbox::WorkerLimits {
            memory_bytes: request.capabilities.memory_bytes,
            process_count: request.capabilities.process_count,
            timeout: Duration::from_millis(request.capabilities.timeout_ms),
            output_bytes: request.capabilities.output_bytes as usize,
        }
        .validate()?;
        let deadline = tokio::time::Instant::now() + limits.timeout;
        let spec = SandboxLaunchSpec {
            kind: SandboxWorkerKind::Tool {
                session_id: request.session_id.clone(),
                worker: request.tool.clone(),
            },
            capabilities: request.capabilities.clone(),
            executable: std::env::current_exe()
                .map_err(|error| format!("cannot resolve Picogent executable: {error}"))?,
            arguments: vec!["__worker".into()],
            environment: Vec::new(),
            executable_paths: Vec::new(),
            working_directory: None,
            allowed_unavailable_controls: Default::default(),
        };
        let backend = OpenBsdBackend;
        let requirements = SandboxRequirements::for_worker(&request);
        tokio::time::timeout_at(deadline, backend.verify_backend(&requirements))
            .await
            .map_err(|_| "OpenBSD worker timed out during verification".to_owned())??;
        let mut lease = tokio::time::timeout_at(deadline, backend.launch(spec))
            .await
            .map_err(|_| "OpenBSD worker timed out during startup".to_owned())??;
        let call_requirements = SandboxCallRequirements::for_worker(&request, Vec::new());
        let verify_call = |attestation: &SandboxCallAttestation| {
            if attestation.backend_id == BACKEND_ID {
                Ok(())
            } else {
                Err("sandbox call attests an unexpected OpenBSD backend".to_owned())
            }
        };
        let outcome = {
            let exchange = lease.execute(&request, &call_requirements, &verify_call);
            tokio::pin!(exchange);
            tokio::select! {
                result = &mut exchange => result,
                () = tokio::time::sleep_until(deadline) => Err("OpenBSD worker timed out".to_owned()),
                () = wait_interrupt(context.interrupt.as_deref()) => Err("OpenBSD worker was cancelled".to_owned()),
            }
        };
        let cleanup = lease.stop().await;
        let response = match outcome {
            Ok(response) => {
                cleanup?;
                response
            }
            Err(error) => return Err(append_cleanup_failure(error, cleanup)),
        };
        match response.outcome {
            neurust::tool::worker::WorkerOutcome::Completed { output } => Ok(output),
            neurust::tool::worker::WorkerOutcome::Failed { kind, message } => {
                Err(format!("{kind:?}: {message}"))
            }
        }
    }
}

impl ToolExecutor for OpenBsdExecutor {
    fn execute<'a>(
        &'a self,
        tool: Arc<dyn Tool>,
        context: &'a ToolContext,
        input: serde_json::Value,
        capabilities: ToolExecutionCapabilities,
    ) -> BoxFuture<'a, neurust::Result<ToolOutput>> {
        Box::pin(async move {
            match crate::worker_sandbox::execution_route(tool.as_ref(), &input) {
                crate::worker_sandbox::ToolExecutionRoute::DaemonService => {
                    return tool.execute_with_capabilities(context, input, capabilities).await;
                }
                crate::worker_sandbox::ToolExecutionRoute::Worker => {}
                crate::worker_sandbox::ToolExecutionRoute::ContainerService => {
                    return Err(Error::tool(
                        tool.name(),
                        "container-backed execution is unavailable on the OpenBSD worker route",
                    ));
                }
                crate::worker_sandbox::ToolExecutionRoute::Reject => {
                    return Err(Error::tool(tool.name(), "has no isolated worker contract"));
                }
            }
            self.execute_worker(tool.clone(), context, input, capabilities)
                .await
                .map_err(|error| Error::tool(tool.name(), error))
        })
    }
}

struct OpenBsdBackend;

impl SandboxBackend for OpenBsdBackend {
    fn backend_id(&self) -> &'static str {
        BACKEND_ID
    }

    fn verify_backend<'a>(
        &'a self,
        requirements: &'a SandboxRequirements,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            verify_kernel()?;
            if requirements.process_count != 1 {
                return Err("OpenBSD worker pledge profile enforces one process".into());
            }
            crate::worker_sandbox::WorkerLimits {
                memory_bytes: requirements.memory_bytes,
                process_count: 1,
                timeout: Duration::from_millis(requirements.timeout_ms),
                output_bytes: requirements.output_bytes as usize,
            }
            .validate()?;
            Ok(())
        })
    }

    fn launch<'a>(
        &'a self,
        spec: SandboxLaunchSpec,
    ) -> BoxFuture<'a, Result<SandboxWorkerLease, String>> {
        Box::pin(async move { self.launch_worker(spec).await })
    }
}

impl OpenBsdBackend {
    async fn launch_worker(&self, spec: SandboxLaunchSpec) -> Result<SandboxWorkerLease, String> {
        verify_kernel()?;
        let (session_id, worker_id) = match &spec.kind {
            SandboxWorkerKind::Tool { session_id, worker }
                if !session_id.is_empty()
                    && SUPPORTED_WORKERS.contains(&worker.id.as_str())
                    && spec.arguments == ["__worker"] =>
            {
                (session_id.clone(), worker.id.clone())
            }
            SandboxWorkerKind::Tool { .. } => {
                return Err("OpenBSD worker identity or entrypoint is invalid".into());
            }
            SandboxWorkerKind::McpServer { .. } => {
                return Err("OpenBSD pledge/unveil does not yet support MCP workers".into());
            }
        };
        if !matches!(
            spec.capabilities.workspace,
            WorkspaceAccess::ReadOnly | WorkspaceAccess::ReadWrite
        ) || spec.capabilities.process_count != 1
            || spec.capabilities.workspace_origin.is_none()
            || !spec.capabilities.external_workspace_roots.is_empty()
            || !spec.capabilities.egress.is_empty()
            || !spec.environment.is_empty()
            || !spec.executable_paths.is_empty()
            || spec.working_directory.is_some()
            || !spec.allowed_unavailable_controls.is_empty()
        {
            return Err(
                "OpenBSD launch exceeds the workspace-only no-network worker profile".into()
            );
        }

        let executable = spec
            .executable
            .canonicalize()
            .map_err(|error| format!("cannot resolve worker executable: {error}"))?;
        let current = std::env::current_exe()
            .and_then(|path| path.canonicalize())
            .map_err(|error| format!("cannot resolve Picogent executable: {error}"))?;
        if executable != current {
            return Err("OpenBSD backend only launches the Picogent worker executable".into());
        }
        let origin = spec
            .capabilities
            .workspace_origin
            .as_deref()
            .ok_or_else(|| "OpenBSD worker is missing its workspace origin".to_owned())?;
        let canonical_origin = origin
            .canonicalize()
            .map_err(|error| format!("cannot resolve OpenBSD workspace: {error}"))?;
        if canonical_origin != origin {
            return Err("OpenBSD workspace identity changed after admission".into());
        }
        let root = open_canonical_directory(&canonical_origin)?;
        let (data_bytes, stack_bytes) = effective_memory_limits(spec.capabilities.memory_bytes)?;
        let memory_bytes = data_bytes.saturating_add(stack_bytes);
        if memory_bytes == 0 {
            return Err("OpenBSD per-process memory limits are unavailable".into());
        }
        let (ready_read, ready_write) = readiness_pipe()?;
        let root_fd = root.as_raw_fd();
        let ready_write_fd = ready_write.as_raw_fd();
        if root_fd < 3 || ready_read.as_raw_fd() < 3 || ready_write_fd < 3 {
            return Err("OpenBSD worker inherited descriptor overlaps standard I/O".into());
        }

        let data_limit = data_bytes;
        let stack_limit = stack_bytes;
        let mut command = Command::new(&executable);
        command
            .arg("__worker")
            .env_clear()
            .env("NEURUST_CAPABILITY_MODE", "openbsd")
            .env("NEURUST_WORKSPACE_FD", WORKSPACE_FD.to_string())
            .env(
                WORKSPACE_ACCESS_ENV,
                match spec.capabilities.workspace {
                    WorkspaceAccess::ReadOnly => "read-only",
                    WorkspaceAccess::ReadWrite => "read-write",
                    WorkspaceAccess::None | WorkspaceAccess::TargetWrite => {
                        return Err("OpenBSD worker workspace access is invalid".into());
                    }
                },
            )
            .env("NEURUST_WORKER_NO_AMBIENT_FILESYSTEM", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        unsafe {
            // SAFETY: setup uses async-signal-safe libc calls, only descriptors
            // opened by this launcher, and returns errors before exec.
            command.as_std_mut().pre_exec(move || {
                if libc::setpgid(0, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                set_child_limit(libc::RLIMIT_DATA, data_limit)?;
                set_child_limit(libc::RLIMIT_STACK, stack_limit)?;
                set_child_limit(libc::RLIMIT_CORE, 0)?;
                if libc::dup2(root_fd, WORKSPACE_FD) < 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::dup2(ready_write_fd, READY_FD) < 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::fchdir(WORKSPACE_FD) < 0 {
                    return Err(io::Error::last_os_error());
                }
                clear_close_on_exec(WORKSPACE_FD)?;
                clear_close_on_exec(READY_FD)?;
                libc::closefrom(5);
                Ok(())
            });
        }
        let mut child =
            command.spawn().map_err(|error| format!("cannot launch OpenBSD worker: {error}"))?;
        drop(ready_write);
        let mut ready = tokio::fs::File::from_std(ready_read);
        let mut signal = [0_u8; 1];
        match tokio::time::timeout(Duration::from_secs(5), ready.read_exact(&mut signal)).await {
            Ok(Ok(_)) if signal == [1] => {}
            Ok(Ok(_)) => {
                terminate_worker(&mut child).await?;
                return Err("OpenBSD worker readiness signal is invalid".into());
            }
            Ok(Err(error)) => {
                let cleanup = terminate_worker(&mut child).await;
                return Err(append_cleanup_failure(
                    format!("OpenBSD worker did not enter pledge/unveil mode: {error}"),
                    cleanup,
                ));
            }
            Err(_) => {
                let cleanup = terminate_worker(&mut child).await;
                return Err(append_cleanup_failure(
                    "OpenBSD worker startup timed out".into(),
                    cleanup,
                ));
            }
        }
        drop(ready);
        let Some(stdin) = child.stdin.take() else {
            terminate_worker(&mut child).await?;
            return Err("OpenBSD worker stdin was not created".into());
        };
        let Some(stdout) = child.stdout.take() else {
            terminate_worker(&mut child).await?;
            return Err("OpenBSD worker stdout was not created".into());
        };

        let requirements = SandboxRequirements::for_capabilities(&spec.capabilities);
        let attestation = openbsd_attestation(&requirements, memory_bytes);
        if let Err(error) = requirements.verify(&attestation) {
            let cleanup = terminate_worker(&mut child).await;
            return Err(append_cleanup_failure(
                format!("OpenBSD worker failed sandbox attestation: {error}"),
                cleanup,
            ));
        }
        let worker =
            OpenBsdWorker { child: Some(child), stdin, stdout, attestation, session_id, worker_id };
        SandboxWorkerLease::establish(&spec, self.backend_id(), Box::new(worker)).await
    }
}

struct OpenBsdWorker {
    child: Option<Child>,
    stdin: ChildStdin,
    stdout: ChildStdout,
    attestation: SandboxAttestation,
    session_id: String,
    worker_id: String,
}

impl SandboxedWorker for OpenBsdWorker {
    fn attestation(&self) -> &SandboxAttestation {
        &self.attestation
    }

    fn execute<'a>(
        &'a mut self,
        request: &'a WorkerRequest,
        requirements: &'a SandboxCallRequirements,
        verify_call: &'a (dyn Fn(&SandboxCallAttestation) -> Result<(), String> + Send + Sync),
    ) -> BoxFuture<'a, Result<WorkerResponse, String>> {
        Box::pin(async move {
            if request.session_id != self.session_id
                || request.tool.id != self.worker_id
                || request.capabilities.workspace != WorkspaceAccess::ReadOnly
                || request.capabilities.process_count != 1
            {
                return Err("OpenBSD request does not match the launched worker".into());
            }
            if self.child.is_none() || !requirements.egress.is_empty() {
                return Err("OpenBSD worker lease is stopped or has a network grant".into());
            }
            requirements.verify_request(request)?;
            let call = SandboxCallAttestation {
                backend_id: BACKEND_ID.into(),
                session_id: request.session_id.clone(),
                execution_id: request.execution_id.clone(),
                fence_generation: request.fence_generation,
                call_id: request.call_id.clone(),
                tool: request.tool.id.clone(),
                controls: requirements.controls.clone(),
                egress: Vec::new(),
                timeout_ms: requirements.timeout_ms,
                output_bytes: requirements.output_bytes,
            };
            verify_call(&call)?;
            tokio::time::timeout(Duration::from_millis(requirements.timeout_ms), async {
                write_request(&mut self.stdin, request).await?;
                read_response(&mut self.stdout, request).await
            })
            .await
            .map_err(|_| "OpenBSD worker call timed out".to_owned())?
        })
    }

    fn stop<'a>(&'a mut self) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            match self.child.take() {
                Some(mut child) => terminate_worker(&mut child).await,
                None => Ok(()),
            }
        })
    }
}

fn openbsd_attestation(
    requirements: &SandboxRequirements,
    memory_bytes: u64,
) -> SandboxAttestation {
    SandboxAttestation {
        backend_id: BACKEND_ID.into(),
        controls: requirements.controls.clone(),
        unavailable_controls: BTreeSet::new(),
        workspace: requirements.workspace,
        workspace_origin: requirements.workspace_origin.clone(),
        external_workspace_roots: requirements.external_workspace_roots.clone(),
        sensitive_read_paths: requirements.sensitive_read_paths.clone(),
        allow_hardlink_writes: requirements.allow_hardlink_writes,
        memory_bytes,
        process_count: Some(1),
        timeout_ms: requirements.timeout_ms,
        output_bytes: requirements.output_bytes,
    }
}

fn effective_memory_limits(requested: u64) -> Result<(u64, u64), String> {
    const MAX_STACK_BYTES: u64 = 16 * 1024 * 1024;
    const MIN_STACK_BYTES: u64 = 1024 * 1024;
    let requested_stack = (requested / 8).clamp(MIN_STACK_BYTES, MAX_STACK_BYTES);
    let data_hard = resource_hard_limit(libc::RLIMIT_DATA, "RLIMIT_DATA")?;
    let stack_hard = resource_hard_limit(libc::RLIMIT_STACK, "RLIMIT_STACK")?;
    let stack = requested_stack.min(stack_hard);
    if stack < MIN_STACK_BYTES || stack >= requested {
        return Err("OpenBSD stack limit leaves too little memory for the worker".into());
    }
    let data = (requested - stack).min(data_hard);
    if data == 0 {
        return Err("OpenBSD data limit is unavailable".into());
    }
    Ok((data, stack))
}

fn resource_hard_limit(resource: libc::c_int, name: &str) -> Result<u64, String> {
    let mut current = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: `current` points to a writable rlimit structure.
    if unsafe { libc::getrlimit(resource, &mut current) } < 0 {
        return Err(format!("cannot inspect OpenBSD {name}: {}", io::Error::last_os_error()));
    }
    Ok(if current.rlim_max == libc::RLIM_INFINITY { u64::MAX } else { current.rlim_max })
}

fn set_child_limit(resource: libc::c_int, value: u64) -> io::Result<()> {
    let limit = libc::rlim_t::try_from(value)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "resource limit is too large"))?;
    let new_limit = libc::rlimit { rlim_cur: limit, rlim_max: limit };
    // SAFETY: `new_limit` is initialized and valid for setrlimit.
    if unsafe { libc::setrlimit(resource, &new_limit) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn clear_close_on_exec(fd: RawFd) -> io::Result<()> {
    // SAFETY: fd is an open descriptor created or inherited by the launcher.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fd is open and `flags` came from F_GETFD above.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn readiness_pipe() -> Result<(File, File), String> {
    let mut descriptors = [-1; 2];
    // SAFETY: the array provides space for both descriptors returned by pipe2.
    if unsafe { libc::pipe2(descriptors.as_mut_ptr(), libc::O_CLOEXEC) } < 0 {
        return Err(format!("cannot create worker readiness pipe: {}", io::Error::last_os_error()));
    }
    // SAFETY: pipe2 initialized each descriptor exactly once and ownership
    // moves into the returned File values.
    let read = unsafe { File::from_raw_fd(descriptors[0]) };
    // SAFETY: this is the other distinct descriptor returned by pipe2.
    let write = unsafe { File::from_raw_fd(descriptors[1]) };
    Ok((read, write))
}

fn open_canonical_directory(path: &Path) -> Result<File, String> {
    if !path.is_absolute() {
        return Err("OpenBSD workspace origin must be absolute".into());
    }
    // SAFETY: the path is a static NUL-terminated C string and the flags do not
    // request mutation.
    let root_fd =
        unsafe { libc::open(c"/".as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) };
    if root_fd < 0 {
        return Err(format!("cannot open filesystem root: {}", io::Error::last_os_error()));
    }
    // SAFETY: open returned a new owned descriptor.
    let mut current = unsafe { File::from_raw_fd(root_fd) };
    for component in path.components() {
        let Component::Normal(name) = component else {
            if matches!(component, Component::RootDir | Component::CurDir) {
                continue;
            }
            return Err("OpenBSD workspace origin is not normalized".into());
        };
        let name = CString::new(name.as_bytes())
            .map_err(|_| "OpenBSD workspace path contains a NUL byte".to_owned())?;
        // SAFETY: `name` is NUL-terminated, `current` owns the directory fd,
        // and O_NOFOLLOW prevents component symlinks from changing the walk.
        let next_fd = unsafe {
            libc::openat(
                current.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            )
        };
        if next_fd < 0 {
            return Err(format!(
                "cannot open OpenBSD workspace component: {}",
                io::Error::last_os_error()
            ));
        }
        // SAFETY: openat returned a new owned descriptor.
        current = unsafe { File::from_raw_fd(next_fd) };
    }
    Ok(current)
}

async fn terminate_worker(child: &mut Child) -> Result<(), String> {
    let mut errors = Vec::new();
    if let Some(pid) = child.id() {
        match i32::try_from(pid) {
            Ok(group) => {
                // SAFETY: the launcher assigned this child a process group
                // whose id is its pid before exec.
                if unsafe { libc::kill(-group, libc::SIGKILL) } < 0 {
                    let error = io::Error::last_os_error();
                    if error.raw_os_error() != Some(libc::ESRCH) {
                        errors.push(format!("cannot stop OpenBSD worker process group: {error}"));
                    }
                }
            }
            Err(_) => errors.push("OpenBSD worker PID is outside the process range".to_owned()),
        }
        if let Err(error) = child.start_kill()
            && error.kind() != io::ErrorKind::InvalidInput
        {
            errors.push(format!("cannot stop OpenBSD worker: {error}"));
        }
    }
    if let Err(error) = child.wait().await {
        errors.push(format!("cannot reap OpenBSD worker: {error}"));
    }
    if errors.is_empty() { Ok(()) } else { Err(errors.join("; ")) }
}

fn append_cleanup_failure(error: String, cleanup: Result<(), String>) -> String {
    match cleanup {
        Ok(()) => error,
        Err(cleanup) => format!("{error}; OpenBSD worker cleanup failed: {cleanup}"),
    }
}

async fn wait_interrupt(interrupt: Option<&std::sync::atomic::AtomicBool>) {
    let Some(interrupt) = interrupt else {
        std::future::pending::<()>().await;
        return;
    };
    while !interrupt.load(std::sync::atomic::Ordering::Acquire) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::{
        READ_ONLY_PROMISES, READ_WRITE_PROMISES, SUPPORTED_WORKERS, WorkspaceAccess, policy_for,
    };

    #[test]
    fn pledge_profile_has_no_network_or_process_creation_promises() {
        let promises = READ_ONLY_PROMISES
            .to_str()
            .expect("pledge promises are UTF-8")
            .split_ascii_whitespace()
            .collect::<Vec<_>>();
        for forbidden in ["inet", "unix", "proc", "exec"] {
            assert!(!promises.contains(&forbidden));
        }
        assert!(promises.contains(&"stdio"));
        assert!(promises.contains(&"rpath"));
    }

    #[test]
    fn read_write_profile_allows_workspace_changes_without_network_or_exec() {
        let promises = READ_WRITE_PROMISES
            .to_str()
            .expect("pledge promises are UTF-8")
            .split_ascii_whitespace()
            .collect::<Vec<_>>();
        for forbidden in ["inet", "unix", "proc", "exec"] {
            assert!(!promises.contains(&forbidden));
        }
        for required in ["stdio", "rpath", "wpath", "cpath"] {
            assert!(promises.contains(&required));
        }
        let (promises, veil) = policy_for(WorkspaceAccess::ReadWrite).expect("read-write policy");
        assert_eq!(promises, READ_WRITE_PROMISES);
        assert_eq!(veil.to_bytes(), b"rwc");
        assert!(policy_for(WorkspaceAccess::None).is_err());
        assert!(policy_for(WorkspaceAccess::TargetWrite).is_err());
    }

    #[test]
    fn worker_set_is_confined_to_workspace_file_tools() {
        assert_eq!(
            SUPPORTED_WORKERS,
            [
                neurust_tools::worker::READ,
                neurust_tools::worker::GLOB,
                neurust_tools::worker::GREP,
                neurust_tools::worker::WRITE,
                neurust_tools::worker::EDIT,
                neurust_tools::worker::PATCH,
            ]
        );
    }
}
