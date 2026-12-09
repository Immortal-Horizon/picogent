//! FreeBSD worker process setup under Capsicum capability mode.
//!
//! Capsicum constrains namespace lookup and descriptor rights, but it does not
//! prevent a process from creating new network sockets. This backend therefore
//! exposes a labeled filesystem-only profile without brokered egress. The
//! profile does not block worker-created sockets or enforce per-worker PID
//! ceilings, so scheduled use is restricted to built-in filesystem tools.

use capsicum::CapRights;
use futures_util::future::BoxFuture;
use neurust::error::Error;
use neurust::sandbox::{
    SandboxAttestation, SandboxBackend, SandboxCallAttestation, SandboxCallRequirements,
    SandboxControl, SandboxLaunchSpec, SandboxRequirements, SandboxWorkerKind, SandboxedWorker,
};
use neurust::tool::worker::{
    WorkerRequest, WorkerResponse, WorkspaceAccess, read_response, write_request,
};
use neurust::tool::{
    Tool, ToolContext, ToolExecutionCapabilities, ToolExecutor, ToolOutput, WorkerCallIdentity,
};
use std::collections::BTreeSet;
use std::ffi::CString;
use std::fs::File;
use std::io::{self, Write};
use std::mem::ManuallyDrop;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

const BACKEND_ID: &str = "freebsd.capsicum-only";
const WORKSPACE_FD: RawFd = 3;
const READY_FD: RawFd = 4;
const EXTERNAL_FD_START: RawFd = 5;
const MAX_EXTERNAL_ROOTS: usize = 32;
const WORKSPACE_ACCESS_ENV: &str = "NEURUST_CAPSICUM_WORKSPACE_ACCESS";
const EXTERNAL_FD_KINDS_ENV: &str = "NEURUST_EXTERNAL_WORKSPACE_FD_KINDS";
const SUPPORTED_WORKERS: [&str; 6] = [
    neurust_tools::worker::READ,
    neurust_tools::worker::GLOB,
    neurust_tools::worker::GREP,
    neurust_tools::worker::WRITE,
    neurust_tools::worker::EDIT,
    neurust_tools::worker::PATCH,
];
static PID_LIMIT_WARNING_EMITTED: AtomicBool = AtomicBool::new(false);
static CAPSICUM_PROFILE_WARNING_EMITTED: AtomicBool = AtomicBool::new(false);

/// Enter Capsicum before the worker creates its async runtime or reads a
/// request. The launcher supplies stdio, the workspace and separately approved
/// root descriptors, and a one-byte readiness pipe.
pub fn enter_worker_capability_mode() -> Result<(), String> {
    if std::env::var_os("NEURUST_CAPABILITY_MODE").as_deref()
        != Some(std::ffi::OsStr::new("capsicum"))
        || std::env::var_os("NEURUST_WORKSPACE_FD").as_deref() != Some(std::ffi::OsStr::new("3"))
    {
        return Err("Capsicum worker launch descriptors are invalid".into());
    }
    let external_descriptors = external_descriptor_manifest_from_environment()?;
    let workspace_access = match std::env::var(WORKSPACE_ACCESS_ENV).as_deref() {
        Ok("read-only") => WorkspaceAccess::ReadOnly,
        Ok("read-write") => WorkspaceAccess::ReadWrite,
        _ => return Err("Capsicum worker workspace access declaration is invalid".into()),
    };

    rustix::process::set_reaper_status(true)
        .map_err(|error| format!("cannot acquire FreeBSD process reaper status: {error}"))?;
    let reaper_status = rustix::process::get_reaper_status(None)
        .map_err(|error| format!("cannot verify FreeBSD process reaper status: {error}"))?;
    if !reaper_status.flags.contains(rustix::process::ReaperStatusFlags::OWNED) {
        return Err("FreeBSD worker did not acquire process reaper status".into());
    }

    let workspace = ManuallyDrop::new(unsafe {
        // SAFETY: only the trusted Picogent launcher selects fd 3, and this
        // function deliberately leaves it open for Neurust's descriptor adopter.
        File::from_raw_fd(WORKSPACE_FD)
    });
    if !workspace
        .metadata()
        .map_err(|error| format!("cannot inspect Capsicum workspace descriptor: {error}"))?
        .is_dir()
    {
        return Err("Capsicum workspace descriptor is not a directory".into());
    }

    limit_descriptor(WORKSPACE_FD, &workspace_rights(workspace_access)?)?;
    for (fd, kind) in &external_descriptors {
        let descriptor = ManuallyDrop::new(unsafe {
            // SAFETY: only the trusted Picogent launcher selects the contiguous
            // external descriptor range and keeps each descriptor open here.
            File::from_raw_fd(*fd)
        });
        let metadata = descriptor.metadata().map_err(|error| {
            format!("cannot inspect Capsicum external root descriptor: {error}")
        })?;
        match kind {
            ExternalDescriptorKind::File if !metadata.is_file() => {
                return Err("Capsicum external file descriptor is not a regular file".into());
            }
            ExternalDescriptorKind::Directory if !metadata.is_dir() => {
                return Err("Capsicum external directory descriptor is not a directory".into());
            }
            _ => {}
        }
        let rights = match kind {
            ExternalDescriptorKind::File => external_file_rights(workspace_access)?,
            ExternalDescriptorKind::Directory => workspace_rights(workspace_access)?,
        };
        limit_descriptor(*fd, &rights)?;
    }
    limit_descriptor(libc::STDIN_FILENO, &[capsicum::Right::Read])?;
    limit_descriptor(libc::STDOUT_FILENO, &[capsicum::Right::Write])?;
    limit_descriptor(libc::STDERR_FILENO, &[capsicum::Right::Write])?;
    limit_descriptor(READY_FD, &[capsicum::Right::Write])?;

    capsicum::enter().map_err(|error| format!("cannot enter Capsicum capability mode: {error}"))?;
    if !capsicum::get_mode()
        .map_err(|error| format!("cannot verify Capsicum capability mode: {error}"))?
    {
        return Err("FreeBSD did not enter Capsicum capability mode".into());
    }
    verify_directory_parent_is_inaccessible(WORKSPACE_FD, "workspace")?;
    for (fd, kind) in &external_descriptors {
        if *kind == ExternalDescriptorKind::Directory {
            verify_directory_parent_is_inaccessible(*fd, "external workspace root")?;
        }
    }

    let mut ready = unsafe {
        // SAFETY: fd 4 is the dedicated readiness pipe installed by the
        // Picogent launcher and was rights-limited to writes above.
        File::from_raw_fd(READY_FD)
    };
    ready
        .write_all(&[1])
        .map_err(|error| format!("cannot report Capsicum worker readiness: {error}"))?;
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExternalDescriptorKind {
    File,
    Directory,
}

fn external_descriptor_manifest_from_environment()
-> Result<Vec<(RawFd, ExternalDescriptorKind)>, String> {
    let descriptors = match std::env::var("NEURUST_EXTERNAL_WORKSPACE_FDS") {
        Ok(descriptors) => Some(descriptors),
        Err(std::env::VarError::NotPresent) => None,
        Err(std::env::VarError::NotUnicode(_)) => {
            return Err("Capsicum external descriptor list is invalid".into());
        }
    };
    let kinds = match std::env::var(EXTERNAL_FD_KINDS_ENV) {
        Ok(kinds) => Some(kinds),
        Err(std::env::VarError::NotPresent) => None,
        Err(std::env::VarError::NotUnicode(_)) => {
            return Err("Capsicum external descriptor kinds are invalid".into());
        }
    };
    parse_external_descriptor_manifest(descriptors.as_deref(), kinds.as_deref())
}

fn parse_external_descriptor_manifest(
    descriptors: Option<&str>,
    kinds: Option<&str>,
) -> Result<Vec<(RawFd, ExternalDescriptorKind)>, String> {
    let (Some(descriptors), Some(kinds)) = (descriptors, kinds) else {
        return if descriptors.is_none() && kinds.is_none() {
            Ok(Vec::new())
        } else {
            Err("Capsicum external descriptors and kinds must be supplied together".into())
        };
    };
    if descriptors.is_empty() || kinds.is_empty() {
        return Err("Capsicum external descriptor manifest is empty".into());
    }
    let descriptors = descriptors
        .split(',')
        .map(|value| {
            value
                .parse::<RawFd>()
                .map_err(|_| "Capsicum external descriptor number is invalid".to_owned())
        })
        .collect::<Result<Vec<_>, _>>()?;
    let kinds = kinds
        .split(',')
        .map(|value| match value {
            "file" => Ok(ExternalDescriptorKind::File),
            "directory" => Ok(ExternalDescriptorKind::Directory),
            _ => Err("Capsicum external descriptor kind is invalid".to_owned()),
        })
        .collect::<Result<Vec<_>, _>>()?;
    if descriptors.len() > MAX_EXTERNAL_ROOTS || descriptors.len() != kinds.len() {
        return Err("Capsicum external descriptor manifest has an invalid size".into());
    }
    descriptors
        .into_iter()
        .zip(kinds)
        .enumerate()
        .map(|(index, (fd, kind))| {
            let expected = EXTERNAL_FD_START
                .checked_add(index as RawFd)
                .ok_or_else(|| "Capsicum external descriptor number overflowed".to_owned())?;
            if fd != expected {
                return Err("Capsicum external descriptors must use their assigned slots".into());
            }
            Ok((fd, kind))
        })
        .collect()
}

/// Verify that capability-mode path lookup cannot walk above a delegated root.
/// FreeBSD `openat(2)` behavior for `..` has had a mount-root escape defect, so
/// probe every directory capability before accepting a worker request.
fn verify_directory_parent_is_inaccessible(fd: RawFd, label: &str) -> Result<(), String> {
    loop {
        // SAFETY: `fd` is a validated, rights-limited directory descriptor and
        // the path is a static NUL-terminated parent component. The returned
        // descriptor is adopted and closed before this trusted bootstrap exits.
        let parent = unsafe {
            libc::openat(fd, c"..".as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC)
        };
        if parent >= 0 {
            let _parent = unsafe {
                // SAFETY: `openat` returned a new descriptor owned by this scope.
                File::from_raw_fd(parent)
            };
            return Err(format!(
                "Capsicum allowed path lookup above the {label}; refusing this kernel/workspace combination"
            ));
        }

        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::ENOTCAPABLE) => return Ok(()),
            _ => {
                return Err(format!(
                    "cannot verify Capsicum {label} boundary: expected ENOTCAPABLE for `..`, got {error}"
                ));
            }
        }
    }
}

fn workspace_rights(access: WorkspaceAccess) -> Result<Vec<capsicum::Right>, String> {
    use capsicum::Right;
    let mut rights = vec![
        Right::Lookup,
        Right::Read,
        Right::Pread,
        Right::Seek,
        Right::Fstat,
        Right::Fstatat,
        Right::Fstatfs,
        Right::Fcntl,
    ];
    match access {
        WorkspaceAccess::ReadOnly => {}
        WorkspaceAccess::ReadWrite => rights.extend([
            Right::Write,
            Right::Pwrite,
            Right::Create,
            Right::Fsync,
            Right::Ftruncate,
            Right::Mkdirat,
            Right::RenameatSource,
            Right::RenameatTarget,
            Right::Unlinkat,
        ]),
        WorkspaceAccess::None | WorkspaceAccess::TargetWrite => {
            return Err("Capsicum workers require read-only or read-write workspace access".into());
        }
    }
    Ok(rights)
}

fn external_file_rights(access: WorkspaceAccess) -> Result<Vec<capsicum::Right>, String> {
    use capsicum::Right;
    let mut rights = vec![Right::Read, Right::Pread, Right::Seek, Right::Fstat, Right::Fcntl];
    match access {
        WorkspaceAccess::ReadOnly => {}
        WorkspaceAccess::ReadWrite => {
            rights.extend([Right::Write, Right::Pwrite, Right::Fsync, Right::Ftruncate]);
        }
        WorkspaceAccess::None | WorkspaceAccess::TargetWrite => {
            return Err("Capsicum external roots require read-only or read-write access".into());
        }
    }
    Ok(rights)
}

fn limit_descriptor(fd: RawFd, allowed: &[capsicum::Right]) -> Result<(), String> {
    let file = ManuallyDrop::new(unsafe {
        // SAFETY: the launcher provides each descriptor and this wrapper must
        // not close it; ownership remains with the process or its later adopter.
        File::from_raw_fd(fd)
    });
    let mut rights = capsicum::FileRights::new();
    for right in allowed {
        rights.allow(*right);
    }
    rights
        .limit(&*file)
        .map_err(|error| format!("cannot limit Capsicum descriptor {fd}: {error}"))?;
    let actual = capsicum::FileRights::from_file(&*file)
        .map_err(|error| format!("cannot verify Capsicum descriptor {fd}: {error}"))?;
    if actual != rights {
        return Err(format!("Capsicum descriptor {fd} has unexpected rights"));
    }
    Ok(())
}

/// Check whether the FreeBSD worker profile can meet the required controls.
pub(crate) fn verify_kernel() -> Result<(), String> {
    if capsicum::get_mode()
        .map_err(|error| format!("Capsicum capability mode is unavailable: {error}"))?
    {
        return Err("the Picogent daemon is already in Capsicum capability mode".into());
    }
    if !CAPSICUM_PROFILE_WARNING_EMITTED.swap(true, Ordering::AcqRel) {
        tracing::warn!(
            target: "picogent::sandbox",
            backend = BACKEND_ID,
            "FreeBSD Capsicum-only profile is active: scheduled tasks are limited to built-in filesystem tools; worker-created network sockets are not blocked, egress grants are unavailable, and per-worker PID ceilings are unavailable"
        );
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct CapsicumExecutor;

impl CapsicumExecutor {
    async fn execute_worker(
        &self,
        tool: Arc<dyn Tool>,
        context: &ToolContext,
        input: serde_json::Value,
        capabilities: ToolExecutionCapabilities,
    ) -> Result<ToolOutput, String> {
        if capabilities.system_tool_ceiling.require_strong_sandbox {
            return Err("administrator policy requires a strong sandbox; the FreeBSD Capsicum-only profile does not block worker-created network sockets or enforce per-worker PID ceilings".into());
        }
        if let Some(policy) = &capabilities.task_policy
            && (policy
                .tools
                .iter()
                .any(|grant| !crate::scheduled_tasks::is_bsd_filesystem_tool(&grant.name))
                || !policy.egress.is_empty())
        {
            return Err(
                "FreeBSD scheduled runs support only built-in filesystem tools without egress"
                    .into(),
            );
        }
        let worker = tool
            .worker_spec()
            .ok_or_else(|| format!("tool `{}` has no worker contract", tool.name()))?;
        if !SUPPORTED_WORKERS.contains(&worker.id.as_str()) {
            return Err(format!("FreeBSD Capsicum does not support the `{}` worker", worker.id));
        }
        crate::worker_sandbox::verify_hardlink_write_snapshot(
            tool.as_ref(),
            context,
            &input,
            &capabilities,
        )?;

        let execution_id = format!("exec_{}", neurust::id::ascending());
        let mut request = capabilities.worker_request(
            tool.as_ref(),
            input,
            WorkerCallIdentity {
                execution_id,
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
        ) || !request.capabilities.external_workspace_roots.is_empty()
            || !request.capabilities.egress.is_empty()
            || !capabilities.approved_external_paths.is_empty()
        {
            return Err(
                "FreeBSD Capsicum workers require one workspace root and no network grant".into()
            );
        }
        if capabilities.task_policy.is_some()
            && (!crate::scheduled_tasks::is_bsd_filesystem_tool(tool.name())
                || !request.capabilities.egress.is_empty())
        {
            return Err(
                "FreeBSD scheduled runs support only built-in filesystem tools without egress"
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
            allowed_unavailable_controls: BTreeSet::from([
                SandboxControl::ProcessLimit,
                SandboxControl::NoDirectNetwork,
            ]),
        };
        let backend = CapsicumBackend;
        let mut lease = tokio::time::timeout_at(deadline, backend.launch(spec))
            .await
            .map_err(|_| "Capsicum worker timed out during startup".to_owned())??;
        let backend_id = backend.backend_id();
        let call_requirements = SandboxCallRequirements::for_worker(&request, Vec::new());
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
                result = &mut exchange => result,
                () = tokio::time::sleep_until(deadline) => Err("Capsicum worker timed out".to_owned()),
                () = wait_interrupt(context.interrupt.as_deref()) => Err("Capsicum worker was cancelled".to_owned()),
            }
        };
        let cleanup = lease.stop().await;
        let response = match outcome {
            Ok(response) => {
                cleanup?;
                response
            }
            Err(error) => {
                return Err(append_cleanup_failure(error, cleanup));
            }
        };
        match response.outcome {
            neurust::tool::worker::WorkerOutcome::Completed { output } => Ok(output),
            neurust::tool::worker::WorkerOutcome::Failed { kind, message } => {
                Err(format!("{kind:?}: {message}"))
            }
        }
    }
}

impl ToolExecutor for CapsicumExecutor {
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
                        "container-backed execution is unavailable on the FreeBSD Capsicum route",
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

struct CapsicumBackend;

impl SandboxBackend for CapsicumBackend {
    fn backend_id(&self) -> &'static str {
        BACKEND_ID
    }

    fn verify_backend<'a>(
        &'a self,
        requirements: &'a SandboxRequirements,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            verify_kernel()?;
            crate::worker_sandbox::WorkerLimits {
                memory_bytes: requirements.memory_bytes,
                process_count: requirements.process_count,
                timeout: Duration::from_millis(requirements.timeout_ms),
                output_bytes: requirements.output_bytes as usize,
            }
            .validate()?;
            if !PID_LIMIT_WARNING_EMITTED.swap(true, Ordering::AcqRel) {
                tracing::warn!(
                    target: "picogent::sandbox",
                    "FreeBSD Capsicum workers enforce RLIMIT_AS; per-worker PID ceilings are unavailable"
                );
            }
            if !requirements.allowed_unavailable_controls.contains(&SandboxControl::NoDirectNetwork)
                || requirements.controls.contains(&SandboxControl::BrokeredEgress)
            {
                return Err(
                    "Capsicum-only profile cannot satisfy this request's network controls".into()
                );
            }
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

impl CapsicumBackend {
    async fn launch_worker(
        &self,
        spec: SandboxLaunchSpec,
    ) -> Result<Box<dyn SandboxedWorker>, String> {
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
                return Err("Capsicum worker identity or entrypoint is invalid".into());
            }
            SandboxWorkerKind::McpServer { .. } => {
                return Err("FreeBSD Capsicum does not yet support MCP workers".into());
            }
        };
        if !matches!(
            spec.capabilities.workspace,
            WorkspaceAccess::ReadOnly | WorkspaceAccess::ReadWrite
        ) || spec.capabilities.workspace_origin.is_none()
            || !spec.capabilities.egress.is_empty()
            || !spec.environment.is_empty()
            || !spec.executable_paths.is_empty()
            || spec.working_directory.is_some()
            || spec.allowed_unavailable_controls
                != BTreeSet::from([SandboxControl::ProcessLimit, SandboxControl::NoDirectNetwork])
        {
            return Err("Capsicum launch exceeds the workspace-only worker profile".into());
        }
        let workspace_access = match spec.capabilities.workspace {
            WorkspaceAccess::ReadOnly => "read-only",
            WorkspaceAccess::ReadWrite => "read-write",
            WorkspaceAccess::None | WorkspaceAccess::TargetWrite => {
                return Err("Capsicum launch workspace access is invalid".into());
            }
        };
        let executable = spec
            .executable
            .canonicalize()
            .map_err(|error| format!("cannot resolve worker executable: {error}"))?;
        let current = std::env::current_exe()
            .and_then(|path| path.canonicalize())
            .map_err(|error| format!("cannot resolve Picogent executable: {error}"))?;
        if executable != current {
            return Err("Capsicum backend only launches the Picogent worker executable".into());
        }
        let origin = spec
            .capabilities
            .workspace_origin
            .as_deref()
            .ok_or_else(|| "Capsicum worker is missing its workspace origin".to_owned())?;
        let canonical_origin = origin
            .canonicalize()
            .map_err(|error| format!("cannot resolve Capsicum workspace: {error}"))?;
        if canonical_origin != origin {
            return Err("Capsicum workspace identity changed after admission".into());
        }
        let root = open_canonical_directory(&canonical_origin)?;
        if spec.capabilities.external_workspace_roots.len() > MAX_EXTERNAL_ROOTS {
            return Err(format!(
                "Capsicum supports at most {MAX_EXTERNAL_ROOTS} approved external roots"
            ));
        }
        let external_roots = spec
            .capabilities
            .external_workspace_roots
            .iter()
            .map(|external| open_external_root(external, spec.capabilities.workspace))
            .collect::<Result<Vec<_>, _>>()?;
        let memory_bytes = effective_address_space_limit(spec.capabilities.memory_bytes)?;
        if memory_bytes == 0 {
            return Err("FreeBSD process address-space limit is unavailable".into());
        }

        let (ready_read, ready_write) = readiness_pipe()?;
        let root_fd = root.as_raw_fd();
        let ready_write_fd = ready_write.as_raw_fd();
        let ready_read_fd = ready_read.as_raw_fd();
        let external_source_fds = external_roots.iter().map(AsRawFd::as_raw_fd).collect::<Vec<_>>();
        let mut source_fds = Vec::with_capacity(external_source_fds.len() + 2);
        source_fds.push(root_fd);
        source_fds.push(ready_write_fd);
        source_fds.extend(external_source_fds.iter().copied());
        if source_fds.iter().any(|fd| *fd < 3)
            || ready_read_fd < 3
            || source_fds.contains(&ready_read_fd)
            || source_fds.iter().enumerate().any(|(index, fd)| source_fds[..index].contains(fd))
        {
            return Err("Capsicum worker inherited descriptor overlaps standard I/O".into());
        }
        let external_target_fds = (0..external_source_fds.len())
            .map(|index| EXTERNAL_FD_START + index as RawFd)
            .collect::<Vec<_>>();
        let external_fds =
            external_target_fds.iter().map(ToString::to_string).collect::<Vec<_>>().join(",");
        let external_kinds = spec
            .capabilities
            .external_workspace_roots
            .iter()
            .map(|root| if root.exact_file { "file" } else { "directory" })
            .collect::<Vec<_>>()
            .join(",");
        let memory_limit = memory_bytes;
        let mut command = Command::new(&executable);
        command
            .arg("__worker")
            .env_clear()
            .env("NEURUST_CAPABILITY_MODE", "capsicum")
            .env("NEURUST_WORKER_NO_AMBIENT_FILESYSTEM", "1")
            .env("NEURUST_WORKSPACE_FD", WORKSPACE_FD.to_string())
            .env(WORKSPACE_ACCESS_ENV, workspace_access)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        if !external_target_fds.is_empty() {
            command
                .env("NEURUST_EXTERNAL_WORKSPACE_FDS", external_fds)
                .env(EXTERNAL_FD_KINDS_ENV, external_kinds);
        }
        let external_count = external_target_fds.len();
        let staged_fd_start = EXTERNAL_FD_START + external_count as RawFd;
        unsafe {
            // SAFETY: this child setup uses only async-signal-safe libc calls,
            // touches descriptors opened by this launcher, and returns errors
            // before exec if any limit or descriptor transfer fails.
            command.as_std_mut().pre_exec(move || {
                if libc::setpgid(0, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                set_child_limit(libc::RLIMIT_AS, memory_limit)?;
                set_child_limit(libc::RLIMIT_CORE, 0)?;
                let mut source_fds = [-1; MAX_EXTERNAL_ROOTS + 2];
                source_fds[0] = root_fd;
                source_fds[1] = ready_write_fd;
                for (index, fd) in external_source_fds.iter().copied().enumerate() {
                    source_fds[index + 2] = fd;
                }
                let source_count = external_count + 2;
                let mut staged_fds = [-1; MAX_EXTERNAL_ROOTS + 2];
                for index in 0..source_count {
                    let staged =
                        libc::fcntl(source_fds[index], libc::F_DUPFD_CLOEXEC, staged_fd_start);
                    if staged < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    staged_fds[index] = staged;
                }
                let mut target_fds = [-1; MAX_EXTERNAL_ROOTS + 2];
                target_fds[0] = WORKSPACE_FD;
                target_fds[1] = READY_FD;
                for index in 0..external_count {
                    target_fds[index + 2] = EXTERNAL_FD_START + index as RawFd;
                }
                for index in 0..source_count {
                    if libc::dup2(staged_fds[index], target_fds[index]) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    clear_close_on_exec(target_fds[index])?;
                }
                libc::closefrom(staged_fd_start);
                Ok(())
            });
        }
        let mut child =
            command.spawn().map_err(|error| format!("cannot launch Capsicum worker: {error}"))?;
        drop(ready_write);
        let ready_file = tokio::fs::File::from_std(ready_read);
        let mut ready = ready_file;
        let mut signal = [0_u8; 1];
        match tokio::time::timeout(Duration::from_secs(5), ready.read_exact(&mut signal)).await {
            Ok(Ok(_)) if signal == [1] => {}
            Ok(Ok(_)) => {
                terminate_process_tree(&mut child, false).await?;
                return Err("Capsicum worker readiness signal is invalid".into());
            }
            Ok(Err(error)) => {
                let cleanup = terminate_process_tree(&mut child, false).await;
                return Err(append_cleanup_failure(
                    format!("Capsicum worker did not enter capability mode: {error}"),
                    cleanup,
                ));
            }
            Err(_) => {
                let cleanup = terminate_process_tree(&mut child, false).await;
                return Err(append_cleanup_failure(
                    "Capsicum worker startup timed out".into(),
                    cleanup,
                ));
            }
        }
        drop(ready);

        let Some(stdin) = child.stdin.take() else {
            terminate_process_tree(&mut child, true).await?;
            return Err("Capsicum worker stdin was not created".into());
        };
        let Some(stdout) = child.stdout.take() else {
            terminate_process_tree(&mut child, true).await?;
            return Err("Capsicum worker stdout was not created".into());
        };
        let mut requirements = SandboxRequirements::for_capabilities(&spec.capabilities);
        requirements.allowed_unavailable_controls = spec.allowed_unavailable_controls.clone();
        let attestation = capsicum_attestation(&requirements, memory_bytes);
        if let Err(error) = requirements.verify(&attestation) {
            let cleanup = terminate_process_tree(&mut child, true).await;
            return Err(append_cleanup_failure(error, cleanup));
        }
        let worker = CapsicumWorker {
            child: Some(child),
            stdin,
            stdout,
            attestation,
            session_id,
            worker_id,
        };
        Ok(Box::new(worker))
    }
}

struct CapsicumWorker {
    child: Option<Child>,
    stdin: ChildStdin,
    stdout: ChildStdout,
    attestation: SandboxAttestation,
    session_id: String,
    worker_id: String,
}

impl SandboxedWorker for CapsicumWorker {
    fn attestation(&self) -> &SandboxAttestation {
        &self.attestation
    }

    fn abort(&mut self) -> Result<(), String> {
        match self.child.take() {
            Some(mut child) => abort_process_tree(&mut child),
            None => Ok(()),
        }
    }

    fn execute<'a>(
        &'a mut self,
        request: &'a WorkerRequest,
        requirements: &'a SandboxCallRequirements,
        verify_call: &'a (dyn Fn(&SandboxCallAttestation) -> Result<(), String> + Send + Sync),
    ) -> BoxFuture<'a, Result<WorkerResponse, String>> {
        Box::pin(async move {
            if request.session_id != self.session_id || request.tool.id != self.worker_id {
                return Err("Capsicum request does not match the launched worker".into());
            }
            if self.child.is_none() || !requirements.egress.is_empty() {
                return Err("Capsicum worker lease is stopped or has network access".into());
            }
            requirements.verify_request(request)?;
            let call_attestation = SandboxCallAttestation {
                backend_id: BACKEND_ID.into(),
                session_id: request.session_id.clone(),
                execution_id: request.execution_id.clone(),
                fence_generation: request.fence_generation,
                call_id: request.call_id.clone(),
                tool: request.tool.id.clone(),
                controls: requirements
                    .controls
                    .difference(&requirements.allowed_unavailable_controls)
                    .copied()
                    .collect(),
                egress: Vec::new(),
                timeout_ms: requirements.timeout_ms,
                output_bytes: requirements.output_bytes,
            };
            verify_call(&call_attestation)?;
            tokio::time::timeout(Duration::from_millis(requirements.timeout_ms), async {
                write_request(&mut self.stdin, request).await?;
                read_response(&mut self.stdout, request).await
            })
            .await
            .map_err(|_| "Capsicum worker call timed out".to_owned())?
        })
    }

    fn stop<'a>(&'a mut self) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            match self.child.take() {
                Some(mut child) => terminate_process_tree(&mut child, true).await,
                None => Ok(()),
            }
        })
    }
}

fn capsicum_attestation(
    requirements: &SandboxRequirements,
    memory_bytes: u64,
) -> SandboxAttestation {
    let mut controls = requirements.controls.clone();
    controls.remove(&SandboxControl::ProcessLimit);
    controls.remove(&SandboxControl::NoDirectNetwork);
    SandboxAttestation {
        backend_id: BACKEND_ID.into(),
        controls,
        unavailable_controls: BTreeSet::from([
            SandboxControl::ProcessLimit,
            SandboxControl::NoDirectNetwork,
        ]),
        workspace: requirements.workspace,
        workspace_origin: requirements.workspace_origin.clone(),
        external_workspace_roots: requirements.external_workspace_roots.clone(),
        sensitive_read_paths: requirements.sensitive_read_paths.clone(),
        allow_hardlink_writes: requirements.allow_hardlink_writes,
        memory_bytes,
        process_count: None,
        timeout_ms: requirements.timeout_ms,
        output_bytes: requirements.output_bytes,
    }
}

fn effective_address_space_limit(requested: u64) -> Result<u64, String> {
    let mut current = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: `current` is a valid writable rlimit structure and RLIMIT_AS is
    // the FreeBSD process address-space resource.
    if unsafe { libc::getrlimit(libc::RLIMIT_AS, &mut current) } < 0 {
        return Err(format!(
            "cannot inspect FreeBSD address-space limit: {}",
            io::Error::last_os_error()
        ));
    }
    let hard = u64::try_from(current.rlim_max).unwrap_or(u64::MAX);
    Ok(if current.rlim_max == libc::RLIM_INFINITY { requested } else { requested.min(hard) })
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
    // SAFETY: fcntl only reads or updates flags for the supplied live descriptor.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: F_SETFD receives the flags just read for this descriptor.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn readiness_pipe() -> Result<(File, File), String> {
    let mut descriptors = [-1; 2];
    // SAFETY: `descriptors` is writable storage for the two ends returned by pipe2.
    if unsafe { libc::pipe2(descriptors.as_mut_ptr(), libc::O_CLOEXEC) } < 0 {
        return Err(format!("cannot create worker readiness pipe: {}", io::Error::last_os_error()));
    }
    // SAFETY: pipe2 returned two distinct open descriptors owned by this call.
    let read = unsafe { File::from_raw_fd(descriptors[0]) };
    // SAFETY: pipe2 returned two distinct open descriptors owned by this call.
    let write = unsafe { File::from_raw_fd(descriptors[1]) };
    Ok((read, write))
}

fn open_canonical_directory(path: &Path) -> Result<File, String> {
    if !path.is_absolute() {
        return Err("Capsicum workspace origin must be absolute".into());
    }
    let root_fd = unsafe {
        // SAFETY: the path is the static NUL-terminated root directory.
        libc::open(c"/".as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC)
    };
    if root_fd < 0 {
        return Err(format!("cannot open filesystem root: {}", io::Error::last_os_error()));
    }
    // SAFETY: open returned a new descriptor which this function owns.
    let mut current = unsafe { File::from_raw_fd(root_fd) };
    for component in path.components() {
        let Component::Normal(name) = component else {
            if matches!(component, Component::RootDir | Component::CurDir) {
                continue;
            }
            return Err("Capsicum workspace origin is not normalized".into());
        };
        let name = CString::new(name.as_bytes())
            .map_err(|_| "Capsicum workspace path contains a NUL byte".to_owned())?;
        // SAFETY: `current` is an open directory and `name` is a single path
        // component; O_NOFOLLOW prevents a raced symlink from changing roots.
        let next_fd = unsafe {
            libc::openat(
                current.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            )
        };
        if next_fd < 0 {
            return Err(format!(
                "cannot open Capsicum workspace component: {}",
                io::Error::last_os_error()
            ));
        }
        // SAFETY: openat returned a new descriptor owned by this function.
        current = unsafe { File::from_raw_fd(next_fd) };
    }
    Ok(current)
}

fn open_external_root(
    root: &neurust::tool::worker::ExternalWorkspaceRoot,
    access: WorkspaceAccess,
) -> Result<File, String> {
    let canonical = root
        .origin
        .canonicalize()
        .map_err(|error| format!("cannot resolve approved external workspace root: {error}"))?;
    if canonical != root.origin {
        return Err("approved external workspace root changed after admission".into());
    }
    if root.exact_file {
        open_canonical_file(&canonical, access)
    } else {
        open_canonical_directory(&canonical)
    }
}

fn open_canonical_file(path: &Path, access: WorkspaceAccess) -> Result<File, String> {
    let parent =
        path.parent().ok_or_else(|| "approved external file has no parent directory".to_owned())?;
    let name =
        path.file_name().ok_or_else(|| "approved external file has no basename".to_owned())?;
    let parent = open_canonical_directory(parent)?;
    let name = CString::new(name.as_bytes())
        .map_err(|_| "approved external file path contains a NUL byte".to_owned())?;
    let flags = match access {
        WorkspaceAccess::ReadOnly => libc::O_RDONLY,
        WorkspaceAccess::ReadWrite => libc::O_RDWR,
        WorkspaceAccess::None | WorkspaceAccess::TargetWrite => {
            return Err("Capsicum external roots require read-only or read-write access".into());
        }
    };
    // SAFETY: `parent` is a trusted, descriptor-walked directory and `name` is
    // one component. O_NOFOLLOW prevents replacing the approved file with a symlink.
    let fd = unsafe {
        libc::openat(parent.as_raw_fd(), name.as_ptr(), flags | libc::O_CLOEXEC | libc::O_NOFOLLOW)
    };
    if fd < 0 {
        return Err(format!("cannot open approved external file: {}", io::Error::last_os_error()));
    }
    // SAFETY: openat returned a new descriptor owned by this function.
    let file = unsafe { File::from_raw_fd(fd) };
    if !file
        .metadata()
        .map_err(|error| format!("cannot inspect approved external file: {error}"))?
        .is_file()
    {
        return Err("approved external file is not a regular file".into());
    }
    Ok(file)
}

async fn terminate_process_tree(child: &mut Child, reaper_active: bool) -> Result<(), String> {
    let mut errors = Vec::new();
    if let Some(pid) = child.id() {
        if reaper_active {
            let pid = i32::try_from(pid)
                .ok()
                .and_then(rustix::process::Pid::from_raw)
                .ok_or_else(|| "Capsicum worker PID is outside the FreeBSD PID range".to_owned())?;
            match rustix::process::reaper_kill(
                Some((rustix::process::IdType::Pid, pid)),
                rustix::process::Signal::KILL,
                false,
                None,
            ) {
                Ok(result) => {
                    if let Some(failed_pid) = result.first_failed {
                        errors.push(format!(
                            "FreeBSD process reaper could not stop descendant {}",
                            failed_pid.as_raw_pid()
                        ));
                    }
                }
                Err(error) if error.raw_os_error() == libc::ESRCH => {}
                Err(error) => {
                    errors.push(format!("cannot stop Capsicum worker descendants: {error}"));
                }
            }
        }
        // Reaper kill stops descendants even if a runtime child changes
        // process groups; the private group also catches the worker itself.
        // SAFETY: a negative PID targets the process group created in pre_exec.
        if unsafe { libc::kill(-(pid as libc::pid_t), libc::SIGKILL) } < 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::ESRCH) {
                errors.push(format!("cannot stop Capsicum worker process group: {error}"));
            }
        }
        if let Err(error) = child.start_kill()
            && error.kind() != io::ErrorKind::InvalidInput
        {
            errors.push(format!("cannot stop Capsicum worker: {error}"));
        }
    }
    if let Err(error) = child.wait().await {
        errors.push(format!("cannot reap Capsicum worker: {error}"));
    }
    if errors.is_empty() { Ok(()) } else { Err(errors.join("; ")) }
}

fn abort_process_tree(child: &mut Child) -> Result<(), String> {
    let Some(pid) = child.id() else { return Ok(()) };
    let mut errors = Vec::new();
    let reaper_pid = i32::try_from(pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
        .ok_or_else(|| "Capsicum worker PID is outside the FreeBSD PID range".to_owned())?;
    match rustix::process::reaper_kill(
        Some((rustix::process::IdType::Pid, reaper_pid)),
        rustix::process::Signal::KILL,
        false,
        None,
    ) {
        Ok(result) => {
            if let Some(failed_pid) = result.first_failed {
                errors.push(format!(
                    "FreeBSD process reaper could not stop descendant {}",
                    failed_pid.as_raw_pid()
                ));
            }
        }
        Err(error) if error.raw_os_error() == libc::ESRCH => {}
        Err(error) => errors.push(format!("cannot stop Capsicum worker descendants: {error}")),
    }
    // SAFETY: the launcher assigned this child a private process group.
    if unsafe { libc::kill(-(pid as libc::pid_t), libc::SIGKILL) } < 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ESRCH) {
            errors.push(format!("cannot stop Capsicum worker process group: {error}"));
        }
    }
    if let Err(error) = child.start_kill()
        && error.kind() != io::ErrorKind::InvalidInput
    {
        errors.push(format!("cannot stop Capsicum worker: {error}"));
    }
    if errors.is_empty() { Ok(()) } else { Err(errors.join("; ")) }
}

fn append_cleanup_failure(error: String, cleanup: Result<(), String>) -> String {
    match cleanup {
        Ok(()) => error,
        Err(cleanup) => format!("{error}; Capsicum worker cleanup failed: {cleanup}"),
    }
}

async fn wait_interrupt(interrupt: Option<&std::sync::atomic::AtomicBool>) {
    let Some(interrupt) = interrupt else {
        std::future::pending::<()>().await;
        return;
    };
    while !interrupt.load(Ordering::Acquire) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capsicum_workspace_rights_match_requested_access() {
        use capsicum::Right;

        let read_only = workspace_rights(WorkspaceAccess::ReadOnly).expect("read-only rights");
        assert!(read_only.contains(&Right::Read));
        assert!(read_only.contains(&Right::Lookup));
        assert!(!read_only.contains(&Right::Write));
        assert!(!read_only.contains(&Right::Create));
        assert!(!read_only.contains(&Right::RenameatTarget));
        assert!(!read_only.contains(&Right::Unlinkat));

        let read_write = workspace_rights(WorkspaceAccess::ReadWrite).expect("read-write rights");
        for right in [
            Right::Read,
            Right::Lookup,
            Right::Write,
            Right::Pwrite,
            Right::Create,
            Right::Fsync,
            Right::Ftruncate,
            Right::Mkdirat,
            Right::RenameatSource,
            Right::RenameatTarget,
            Right::Unlinkat,
        ] {
            assert!(read_write.contains(&right), "missing {right:?}");
        }
        assert!(!read_write.contains(&Right::LinkatSource));
        assert!(!read_write.contains(&Right::LinkatTarget));
        assert!(!read_write.contains(&Right::Symlinkat));

        assert!(workspace_rights(WorkspaceAccess::None).is_err());
        assert!(workspace_rights(WorkspaceAccess::TargetWrite).is_err());
    }

    #[test]
    fn external_descriptor_manifest_matches_the_assigned_fd_slots() {
        assert!(parse_external_descriptor_manifest(None, None).unwrap().is_empty());
        assert_eq!(
            parse_external_descriptor_manifest(Some("5,6"), Some("directory,file"))
                .expect("ordered descriptor manifest"),
            vec![(5, ExternalDescriptorKind::Directory), (6, ExternalDescriptorKind::File)]
        );
        assert!(parse_external_descriptor_manifest(Some("6"), Some("file")).is_err());
        assert!(parse_external_descriptor_manifest(Some("5,6"), Some("file")).is_err());
        assert!(parse_external_descriptor_manifest(Some("5"), Some("socket")).is_err());
        assert!(parse_external_descriptor_manifest(Some(""), Some("")).is_err());
        assert!(parse_external_descriptor_manifest(Some("5"), None).is_err());

        let descriptors = (0..MAX_EXTERNAL_ROOTS)
            .map(|index| (EXTERNAL_FD_START + index as RawFd).to_string())
            .collect::<Vec<_>>()
            .join(",");
        let kinds = vec!["directory"; MAX_EXTERNAL_ROOTS].join(",");
        assert_eq!(
            parse_external_descriptor_manifest(Some(&descriptors), Some(&kinds)).unwrap().len(),
            MAX_EXTERNAL_ROOTS
        );
        let too_many_descriptors =
            format!("{descriptors},{}", EXTERNAL_FD_START + MAX_EXTERNAL_ROOTS as RawFd);
        let too_many_kinds = format!("{kinds},directory");
        assert!(
            parse_external_descriptor_manifest(Some(&too_many_descriptors), Some(&too_many_kinds))
                .is_err()
        );
    }

    #[test]
    fn exact_external_file_rights_exclude_directory_mutations() {
        use capsicum::Right;

        let read_only = external_file_rights(WorkspaceAccess::ReadOnly).unwrap();
        for right in [Right::Read, Right::Pread, Right::Seek, Right::Fstat] {
            assert!(read_only.contains(&right), "missing {right:?}");
        }
        for right in [
            Right::Write,
            Right::Pwrite,
            Right::Ftruncate,
            Right::Lookup,
            Right::RenameatSource,
            Right::RenameatTarget,
            Right::Unlinkat,
        ] {
            assert!(!read_only.contains(&right), "unexpected {right:?}");
        }

        let read_write = external_file_rights(WorkspaceAccess::ReadWrite).unwrap();
        for right in [Right::Write, Right::Pwrite, Right::Ftruncate, Right::Fsync] {
            assert!(read_write.contains(&right), "missing {right:?}");
        }
        for right in [Right::Lookup, Right::RenameatSource, Right::RenameatTarget, Right::Unlinkat]
        {
            assert!(!read_write.contains(&right), "unexpected {right:?}");
        }
        assert!(external_file_rights(WorkspaceAccess::None).is_err());
    }

    #[test]
    fn external_root_opening_respects_approved_file_and_directory_kinds() {
        let directory = tempfile::tempdir().expect("external parent");
        let external_dir = directory.path().join("external");
        std::fs::create_dir(&external_dir).expect("external directory");
        let external_file = external_dir.join("approved.txt");
        std::fs::write(&external_file, "approved").expect("external file");

        let opened_dir = open_external_root(
            &neurust::tool::worker::ExternalWorkspaceRoot {
                origin: external_dir.canonicalize().unwrap(),
                alias: ".external/docs".into(),
                exact_file: false,
            },
            WorkspaceAccess::ReadOnly,
        )
        .expect("approved directory descriptor");
        assert!(opened_dir.metadata().unwrap().is_dir());

        let opened_file = open_external_root(
            &neurust::tool::worker::ExternalWorkspaceRoot {
                origin: external_file.canonicalize().unwrap(),
                alias: ".external/approved.txt".into(),
                exact_file: true,
            },
            WorkspaceAccess::ReadWrite,
        )
        .expect("approved exact-file descriptor");
        assert!(opened_file.metadata().unwrap().is_file());
        assert!(
            open_external_root(
                &neurust::tool::worker::ExternalWorkspaceRoot {
                    origin: external_file,
                    alias: ".external/approved.txt".into(),
                    exact_file: false,
                },
                WorkspaceAccess::ReadOnly,
            )
            .is_err()
        );
    }
}
