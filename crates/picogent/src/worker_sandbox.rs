//! Verified Linux worker sandbox primitives.
//!
//! The executor may use this module only after Bubblewrap and cgroup v2
//! controls have been verified. A Bubblewrap command plan on its own is not a
//! sandbox; the cgroup lease must contain the gated launcher before it runs.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use neurust::tool::worker::{McpServerSpec, WorkspaceAccess};
use neurust::tool::{
    ApprovedExternalPath, Tool, ToolContext, ToolExecutionCapabilities,
    worker::HardlinkWriteApproval,
};
#[cfg(target_os = "linux")]
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Mount layout selected by Picogent's Linux Bubblewrap backend.
mod linux_runtime {
    pub const DIRECTORY: &str = "/run/agent";
    pub const WORKER_EXECUTABLE: &str = "/run/agent/worker";
    pub const EXECUTABLES_DIRECTORY: &str = "/run/agent/executables";
}

/// Host setup required by workers launched in Bubblewrap's private network
/// namespace. The only interface enabled here is namespace-local loopback for
/// the daemon's broker proxy; workers still have no direct network route.
#[cfg(target_os = "linux")]
pub struct LinuxWorkerRuntimeHost;

#[cfg(target_os = "linux")]
impl neurust_tools::worker_runtime::WorkerRuntimeHost for LinuxWorkerRuntimeHost {
    fn prepare_broker_network(&self) -> Result<(), String> {
        enable_worker_loopback()
    }

    fn worker_workspace_root(&self) -> Option<PathBuf> {
        Some(PathBuf::from("/workspace"))
    }
}

/// Runtime host for Picogent's offline FreeBSD Capsicum and OpenBSD workers.
#[cfg(any(target_os = "freebsd", target_os = "openbsd"))]
pub struct BsdWorkerRuntimeHost;

#[cfg(any(target_os = "freebsd", target_os = "openbsd"))]
impl neurust_tools::worker_runtime::WorkerRuntimeHost for BsdWorkerRuntimeHost {
    fn prepare_broker_network(&self) -> Result<(), String> {
        Err("Picogent's BSD worker profiles do not provide brokered egress".into())
    }

    fn worker_workspace_root(&self) -> Option<PathBuf> {
        Some(PathBuf::from("/workspace"))
    }
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
fn enable_worker_loopback() -> Result<(), String> {
    // SAFETY: this opens a datagram socket solely for namespace-local ioctl;
    // the returned descriptor is checked and closed on all result paths.
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err("cannot open a socket to configure sandbox loopback".into());
    }
    let result = (|| {
        // SAFETY: an all-zero `ifreq` is initialized before its name and flags
        // are populated for the interface ioctls below.
        let mut request: libc::ifreq = unsafe { std::mem::zeroed() };
        let interface = c"lo";
        // SAFETY: `ifr_name` is a fixed-size array large enough for this
        // static NUL-terminated interface name; the ranges do not overlap.
        unsafe {
            std::ptr::copy_nonoverlapping(
                interface.as_ptr(),
                request.ifr_name.as_mut_ptr(),
                interface.to_bytes_with_nul().len(),
            );
        }
        // SAFETY: `request` is an initialized `ifreq`; ioctl writes the
        // interface flags into that live value for the duration of this call.
        if unsafe { libc::ioctl(fd, libc::SIOCGIFFLAGS, &mut request) } < 0 {
            return Err("cannot inspect sandbox loopback interface".into());
        }
        // SAFETY: successful SIOCGIFFLAGS initialized the flags union field,
        // which we update and pass back to SIOCSIFFLAGS.
        unsafe {
            request.ifr_ifru.ifru_flags |= (libc::IFF_UP | libc::IFF_RUNNING) as libc::c_short;
        }
        // SAFETY: the request contains the interface name and initialized
        // flags and remains valid for the duration of the ioctl.
        if unsafe { libc::ioctl(fd, libc::SIOCSIFFLAGS, &request) } < 0 {
            return Err("cannot enable sandbox loopback interface".into());
        }
        Ok(())
    })();
    // SAFETY: `fd` is the live descriptor returned above and this is its
    // single close site, reached regardless of the ioctl result.
    unsafe { libc::close(fd) };
    result
}

const MIN_MEMORY_BYTES: u64 = 16 * 1024 * 1024;
const MAX_MEMORY_BYTES: u64 = 16 * 1024 * 1024 * 1024;
const MAX_PROCESS_COUNT: u32 = 256;
const MAX_CGROUP_PROCESS_COUNT: u32 = MAX_PROCESS_COUNT + BUBBLEWRAP_PROCESS_OVERHEAD;
// The outer Bubblewrap monitor and the PID-namespace init process share the
// worker cgroup with the tool tree. Keep those fixed launcher processes outside
// the user-selected worker process budget.
const BUBBLEWRAP_PROCESS_OVERHEAD: u32 = 2;
#[cfg(target_os = "linux")]
static NEXT_CGROUP: AtomicU64 = AtomicU64::new(1);

/// Host-installed limits for one call, already selected from the session or
/// scheduled-task policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WorkerLimits {
    pub memory_bytes: u64,
    pub process_count: u32,
    pub timeout: Duration,
    pub output_bytes: usize,
}

impl WorkerLimits {
    /// The cgroup limit includes Bubblewrap's monitor and PID-namespace init.
    /// `process_count` remains the budget for the worker process tree itself.
    pub(crate) fn cgroup_process_limit(self) -> u32 {
        self.process_count.saturating_add(BUBBLEWRAP_PROCESS_OVERHEAD)
    }

    pub(crate) fn validate(self) -> Result<Self, String> {
        if !(MIN_MEMORY_BYTES..=MAX_MEMORY_BYTES).contains(&self.memory_bytes) {
            return Err("worker memory limit is outside 16 MiB to 16 GiB".to_owned());
        }
        if !(1..=MAX_PROCESS_COUNT).contains(&self.process_count)
            || self.cgroup_process_limit() > MAX_CGROUP_PROCESS_COUNT
        {
            return Err("worker process limit is outside 1 to 256".to_owned());
        }
        if self.timeout < Duration::from_secs(1) || self.timeout > Duration::from_secs(86_400) {
            return Err("worker timeout is outside 1 second to 24 hours".to_owned());
        }
        if self.output_bytes == 0 || self.output_bytes > 16 * 1024 * 1024 {
            return Err("worker output limit is outside 1 byte to 16 MiB".to_owned());
        }
        Ok(self)
    }
}

/// A daemon-verified workspace grant. Fields remain private so callers cannot
/// substitute an arbitrary mount root after permission admission.
pub(crate) struct WorkspaceGrant {
    root: Option<PathBuf>,
    access: WorkspaceAccess,
    external_files: Vec<ExternalPathGrant>,
    executable_files: Vec<PinnedExecutableGrant>,
    sensitive_files: Vec<SensitiveWorkspaceMount>,
    approved_sensitive_paths: Vec<PathBuf>,
    _scratch_workspace: Option<tempfile::TempDir>,
}

/// Validated paths for the container executor's direct workspace bind.
#[derive(Clone)]
pub(crate) struct ContainerWorkspacePlan {
    pub root: PathBuf,
    pub writable: bool,
    pub external_mounts: Vec<(PathBuf, PathBuf)>,
    pub secret_masks: Vec<PathBuf>,
}

/// Rescan every admitted write root before a worker starts and require the
/// exact file identities captured during permission admission.
pub(crate) fn verify_hardlink_write_snapshot(
    tool: &dyn Tool,
    context: &ToolContext,
    input: &serde_json::Value,
    capabilities: &ToolExecutionCapabilities,
) -> Result<(), String> {
    let external_roots = capabilities
        .approved_external_paths
        .iter()
        .map(|path| path.host_path.clone())
        .collect::<Vec<_>>();
    let current = neurust::tool::worker::hardlinked_write_approval_snapshot(
        tool,
        context,
        input,
        &external_roots,
    )?;
    validate_hardlink_write_snapshot(
        &current,
        &capabilities.approved_hardlink_paths,
        capabilities.allow_hardlink_writes,
    )
}

fn validate_hardlink_write_snapshot(
    current: &[HardlinkWriteApproval],
    admitted: &[HardlinkWriteApproval],
    allow_hardlink_writes: bool,
) -> Result<(), String> {
    if current != admitted {
        return Err(
            "workspace hard-link state changed after permission admission; retry the tool call"
                .to_owned(),
        );
    }
    if !current.is_empty() && !allow_hardlink_writes {
        return Err("hard-linked writes have not been approved for this execution".to_owned());
    }
    Ok(())
}

/// Find one pre-existing regular file with another hard link. A writable bind
/// mount preserves the inode, so an MCP server could otherwise modify data
/// reachable outside this workspace.
#[cfg(target_os = "linux")]
pub(crate) fn first_workspace_hardlink(root: &Path) -> Result<Option<PathBuf>, String> {
    use std::os::unix::fs::MetadataExt;

    let root = root
        .canonicalize()
        .map_err(|error| format!("cannot resolve workspace for hard-link scan: {error}"))?;
    let mut pending = vec![root.clone()];
    while let Some(directory) = pending.pop() {
        let entries = std::fs::read_dir(&directory).map_err(|error| {
            format!("cannot inspect workspace directory {}: {error}", directory.display())
        })?;
        for entry in entries {
            let entry = entry.map_err(|error| format!("cannot read workspace entry: {error}"))?;
            let path = entry.path();
            let metadata = std::fs::symlink_metadata(&path).map_err(|error| {
                format!("cannot inspect workspace entry {}: {error}", path.display())
            })?;
            if metadata.file_type().is_symlink() {
                continue;
            }
            if metadata.is_dir() {
                pending.push(path);
            } else if metadata.is_file() && metadata.nlink() > 1 {
                return Ok(Some(path.strip_prefix(&root).unwrap_or(&path).to_path_buf()));
            }
        }
    }
    Ok(None)
}

/// Find every workspace file whose inode has another hard link. A finite cap
/// keeps warning requests bounded; exceeding it fails closed for writes.
#[cfg(target_os = "linux")]
pub(crate) fn workspace_hardlinks(root: &Path) -> Result<Vec<PathBuf>, String> {
    use std::os::unix::fs::MetadataExt;

    const MAX_WARNINGS: usize = 64;
    let root = root
        .canonicalize()
        .map_err(|error| format!("cannot resolve workspace for hard-link scan: {error}"))?;
    let mut pending = vec![root.clone()];
    let mut found = Vec::new();
    while let Some(directory) = pending.pop() {
        let entries = std::fs::read_dir(&directory).map_err(|error| {
            format!("cannot inspect workspace directory {}: {error}", directory.display())
        })?;
        for entry in entries {
            let entry = entry.map_err(|error| format!("cannot read workspace entry: {error}"))?;
            let path = entry.path();
            let metadata = std::fs::symlink_metadata(&path).map_err(|error| {
                format!("cannot inspect workspace entry {}: {error}", path.display())
            })?;
            if metadata.file_type().is_symlink() {
                continue;
            }
            if metadata.is_dir() {
                pending.push(path);
            } else if metadata.is_file() && metadata.nlink() > 1 {
                found.push(path.strip_prefix(&root).unwrap_or(&path).to_path_buf());
                if found.len() > MAX_WARNINGS {
                    return Err(format!(
                        "workspace contains more than {MAX_WARNINGS} hard-linked files; remove hard links before writing"
                    ));
                }
            }
        }
    }
    found.sort();
    Ok(found)
}

struct SensitiveWorkspaceMount {
    path: PathBuf,
}

struct ExternalPathGrant {
    source_path: PathBuf,
    mount_path: PathBuf,
    #[cfg(target_os = "linux")]
    source: std::fs::File,
}

struct PinnedExecutableGrant {
    mount_path: PathBuf,
    #[cfg(target_os = "linux")]
    source: std::fs::File,
}

fn normalized_workspace_file(root: &Path, path: &Path, label: &str) -> Result<PathBuf, String> {
    let candidate = if path.is_absolute() {
        path.to_path_buf()
    } else {
        if path.as_os_str().is_empty()
            || path.components().any(|part| !matches!(part, std::path::Component::Normal(_)))
        {
            return Err(format!("{label} must be a normalized workspace-relative path"));
        }
        root.join(path)
    };
    let resolved = candidate
        .canonicalize()
        .map_err(|error| format!("cannot resolve {label} {}: {error}", candidate.display()))?;
    let relative = resolved
        .strip_prefix(root)
        .map_err(|_| format!("{label} resolves outside the workspace"))?;
    if !resolved.is_file() {
        return Err(format!("{label} {} is not a regular file", relative.display()));
    }
    Ok(relative.to_path_buf())
}

fn copy_formatter_workspace(source_root: &Path, scratch_root: &Path) -> Result<(), String> {
    fn copy_directory(
        source_root: &Path,
        source: &Path,
        scratch_root: &Path,
    ) -> Result<(), String> {
        let entries = std::fs::read_dir(source)
            .map_err(|error| format!("cannot read formatter workspace directory: {error}"))?;
        for entry in entries {
            let entry =
                entry.map_err(|error| format!("cannot read formatter workspace entry: {error}"))?;
            let path = entry.path();
            let relative = path
                .strip_prefix(source_root)
                .map_err(|_| "formatter workspace entry escaped its root".to_owned())?;
            let file_type = entry
                .file_type()
                .map_err(|error| format!("cannot inspect formatter workspace entry: {error}"))?;
            if file_type.is_symlink() {
                continue;
            }
            let destination = scratch_root.join(relative);
            if file_type.is_dir() {
                std::fs::create_dir_all(&destination).map_err(|error| {
                    format!("cannot prepare formatter workspace directory: {error}")
                })?;
                copy_directory(source_root, &path, scratch_root)?;
            } else if file_type.is_file()
                && !neurust::tool::worker::is_sensitive_workspace_file(source_root, &path)
            {
                let resolved = path.canonicalize().map_err(|error| {
                    format!(
                        "cannot resolve formatter workspace file {}: {error}",
                        relative.display()
                    )
                })?;
                if !resolved.starts_with(source_root) {
                    continue;
                }
                if let Some(parent) = destination.parent() {
                    std::fs::create_dir_all(parent).map_err(|error| {
                        format!("cannot prepare formatter workspace directory: {error}")
                    })?;
                }
                std::fs::copy(resolved, destination).map_err(|error| {
                    format!("cannot copy formatter workspace file {}: {error}", relative.display())
                })?;
            }
        }
        Ok(())
    }

    copy_directory(source_root, source_root, scratch_root)
}

impl WorkspaceGrant {
    #[cfg(target_os = "linux")]
    pub(crate) fn external_workspace_roots(
        &self,
    ) -> Result<Vec<neurust::tool::worker::ExternalWorkspaceRoot>, String> {
        let mut roots = Vec::with_capacity(self.external_files.len());
        for grant in &self.external_files {
            let metadata = grant
                .source
                .metadata()
                .map_err(|error| format!("cannot inspect pinned external root: {error}"))?;
            let Ok(alias) = grant.mount_path.strip_prefix("/workspace") else {
                continue;
            };
            roots.push(neurust::tool::worker::ExternalWorkspaceRoot {
                origin: grant.source_path.clone(),
                alias: alias.to_path_buf(),
                exact_file: metadata.is_file(),
            });
        }
        Ok(roots)
    }

    #[cfg(not(target_os = "linux"))]
    pub(crate) fn external_workspace_roots(
        &self,
    ) -> Result<Vec<neurust::tool::worker::ExternalWorkspaceRoot>, String> {
        if self.external_files.is_empty() {
            Ok(Vec::new())
        } else {
            Err("external workspace roots require the verified Linux sandbox".to_owned())
        }
    }

    pub(crate) fn from_admitted_path(
        path: &Path,
        access: WorkspaceAccess,
        approved_external_paths: &[ApprovedExternalPath],
        approved_sensitive_paths: &[PathBuf],
    ) -> Result<Self, String> {
        Self::from_admitted_path_with_executables(
            path,
            access,
            approved_external_paths,
            approved_sensitive_paths,
            &[],
        )
    }

    pub(crate) fn from_admitted_path_with_executables(
        path: &Path,
        access: WorkspaceAccess,
        approved_external_paths: &[ApprovedExternalPath],
        approved_sensitive_paths: &[PathBuf],
        executables: &[PathBuf],
    ) -> Result<Self, String> {
        let executable_files = pin_executables(executables)?;
        if access == WorkspaceAccess::None {
            if !approved_external_paths.is_empty() || !approved_sensitive_paths.is_empty() {
                return Err("workspace file grants require workspace access".to_owned());
            }
            return Ok(Self {
                root: None,
                access,
                external_files: Vec::new(),
                executable_files,
                sensitive_files: Vec::new(),
                approved_sensitive_paths: Vec::new(),
                _scratch_workspace: None,
            });
        }
        let root = path
            .canonicalize()
            .map_err(|error| format!("cannot resolve admitted workspace: {error}"))?;
        if !root.is_dir() {
            return Err("admitted workspace is not a directory".to_owned());
        }
        let external_files = admitted_external_files(&root, access, approved_external_paths)?;
        let sensitive_files = sensitive_workspace_mounts(&root, &external_files)?;
        let mut canonical_approved_sensitive_paths = Vec::new();
        for approved in approved_sensitive_paths {
            if approved.is_absolute()
                || approved
                    .components()
                    .any(|part| !matches!(part, std::path::Component::Normal(_)))
            {
                return Err(format!(
                    "sensitive workspace approval {} is not a normalized relative path",
                    approved.display()
                ));
            }
            let resolved = root.join(approved).canonicalize().map_err(|error| {
                format!(
                    "cannot resolve sensitive workspace approval {}: {error}",
                    approved.display()
                )
            })?;
            let relative = resolved.strip_prefix(&root).map_err(|_| {
                format!(
                    "sensitive workspace approval {} resolves outside the workspace",
                    approved.display()
                )
            })?;
            if !resolved.is_file()
                || !(neurust::tool::worker::is_sensitive_workspace_file(
                    &root,
                    &root.join(approved),
                ) || neurust::tool::worker::sensitive_workspace_path(approved))
                || !sensitive_files
                    .iter()
                    .any(|mount| mount.path == Path::new("/workspace").join(relative))
            {
                return Err(format!(
                    "sensitive workspace approval {} does not name a detected secret file",
                    approved.display()
                ));
            }
            if !canonical_approved_sensitive_paths.iter().any(|existing| existing == relative) {
                canonical_approved_sensitive_paths.push(relative.to_path_buf());
            }
        }
        Ok(Self {
            root: Some(root),
            access,
            external_files,
            executable_files,
            sensitive_files,
            approved_sensitive_paths: canonical_approved_sensitive_paths,
            _scratch_workspace: None,
        })
    }

    /// Build a private read-only snapshot of workspace inputs for the formatter.
    /// All writes stay in this temporary tree; the daemon applies only the
    /// formatter result for the admitted target.
    pub(crate) fn formatter_scratch(
        workspace_path: &Path,
        target: &Path,
        executables: &[PathBuf],
    ) -> Result<(Self, PathBuf, bool, Vec<u8>), String> {
        let root = workspace_path
            .canonicalize()
            .map_err(|error| format!("cannot resolve formatter workspace: {error}"))?;
        let target = normalized_workspace_file(&root, target, "formatter target")?;
        if neurust::tool::worker::is_sensitive_workspace_file(&root, &root.join(&target)) {
            return Err("formatter target is a protected secret file".to_owned());
        }

        let scratch = tempfile::Builder::new()
            .prefix("picogent-formatter-")
            .tempdir()
            .map_err(|error| format!("cannot create formatter scratch workspace: {error}"))?;
        copy_formatter_workspace(&root, scratch.path())?;
        if !scratch.path().join(&target).is_file() {
            return Err(
                "formatter target is unavailable in the protected workspace snapshot".into()
            );
        }
        let target_bytes = std::fs::read(scratch.path().join(&target))
            .map_err(|error| format!("cannot read formatter target from scratch: {error}"))?;
        let bom = target_bytes.starts_with(&neurust::util::bom::BYTES);

        let grant = Self {
            root: Some(scratch.path().to_path_buf()),
            access: WorkspaceAccess::TargetWrite,
            external_files: Vec::new(),
            executable_files: pin_executables(executables)?,
            sensitive_files: Vec::new(),
            approved_sensitive_paths: Vec::new(),
            _scratch_workspace: Some(scratch),
        };
        Ok((grant, target, bom, target_bytes))
    }

    pub(crate) fn container_plan(&self) -> Result<ContainerWorkspacePlan, String> {
        let root = self
            .root
            .clone()
            .ok_or_else(|| "container execution requires a workspace mount".to_owned())?;
        let external_mounts = self
            .external_files
            .iter()
            .map(|grant| (grant.source_path.clone(), grant.mount_path.clone()))
            .collect();
        let mut secret_masks: Vec<PathBuf> = self
            .sensitive_files
            .iter()
            .filter(|secret| {
                !self
                    .approved_sensitive_paths
                    .iter()
                    .any(|approved| secret.path == Path::new("/workspace").join(approved))
            })
            .map(|secret| secret.path.clone())
            .collect();
        let workspace_secret_masks = secret_masks.clone();
        for secret in &workspace_secret_masks {
            for grant in &self.external_files {
                let Ok(relative) = secret.strip_prefix(&grant.mount_path) else { continue };
                secret_masks.push(grant.source_path.join(relative));
            }
        }
        secret_masks.sort();
        secret_masks.dedup();
        Ok(ContainerWorkspacePlan {
            root,
            writable: self.access == WorkspaceAccess::ReadWrite,
            external_mounts,
            secret_masks,
        })
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn with_checkpoint_git_dir(
        mut self,
        git_dir: Option<&Path>,
    ) -> Result<Self, String> {
        let Some(git_dir) = git_dir else { return Ok(self) };
        let root = self
            .root
            .as_deref()
            .ok_or_else(|| "external Git metadata requires a workspace grant".to_owned())?;
        let canonical = git_dir
            .canonicalize()
            .map_err(|error| format!("cannot resolve approved Git metadata directory: {error}"))?;
        if !canonical.is_dir() || canonical.starts_with(root) {
            return Err("approved Git metadata directory is not external to the workspace".into());
        }
        let mount_path = validated_external_mount_path(&canonical)?;
        if protected_runtime_path(&canonical) {
            return Err("approved Git metadata directory overlaps a protected runtime path".into());
        }
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        let source = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_CLOEXEC | libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&canonical)
            .map_err(|error| format!("cannot pin approved Git metadata directory: {error}"))?;
        let opened = source
            .metadata()
            .map_err(|error| format!("cannot verify pinned Git metadata directory: {error}"))?;
        let resolved = std::fs::metadata(&canonical)
            .map_err(|error| format!("cannot recheck approved Git metadata directory: {error}"))?;
        if opened.dev() != resolved.dev() || opened.ino() != resolved.ino() {
            return Err(
                "Git metadata directory changed while its sandbox mount was prepared".into()
            );
        }
        self.external_files.push(ExternalPathGrant { source_path: canonical, mount_path, source });
        Ok(self)
    }

    #[cfg(not(target_os = "linux"))]
    pub(crate) fn with_checkpoint_git_dir(self, git_dir: Option<&Path>) -> Result<Self, String> {
        if git_dir.is_some() {
            Err("external Git metadata mounts require the verified Linux sandbox".to_owned())
        } else {
            Ok(self)
        }
    }
}

/// Map a resolved cwd into the worker's workspace view.
///
/// Outside directories are usable only when the session admitted that exact
/// directory (or one of its parents) and assigned it a mount path below
/// `/workspace`. The worker receives only the mapped path.
pub(crate) fn admitted_worker_cwd(
    workspace_root: &Path,
    workdir: &Path,
    approved_external_paths: &[ApprovedExternalPath],
) -> Result<PathBuf, String> {
    let root = workspace_root
        .canonicalize()
        .map_err(|error| format!("cannot resolve admitted workspace: {error}"))?;
    let workdir = workdir
        .canonicalize()
        .map_err(|error| format!("cannot resolve admitted working directory: {error}"))?;
    if let Ok(relative) = workdir.strip_prefix(&root) {
        return Ok(Path::new("/workspace").join(relative));
    }

    let mut matches = Vec::new();
    for grant in approved_external_paths {
        let host_path = grant.host_path.canonicalize().map_err(|error| {
            format!("cannot resolve approved external path {}: {error}", grant.host_path.display())
        })?;
        if !host_path.is_dir() {
            continue;
        }
        let Ok(relative) = workdir.strip_prefix(&host_path) else { continue };
        let mount_relative = grant
            .tool_path
            .strip_prefix(Path::new("/workspace"))
            .map_err(|_| "approved shell directory must be mounted below /workspace".to_owned())?;
        if mount_relative.as_os_str().is_empty()
            || mount_relative.is_absolute()
            || mount_relative
                .components()
                .any(|part| !matches!(part, std::path::Component::Normal(_)))
        {
            return Err("approved shell directory has an invalid workspace mount path".to_owned());
        }
        matches.push((
            host_path.components().count(),
            Path::new("/workspace").join(mount_relative).join(relative),
        ));
    }
    matches
        .into_iter()
        .max_by_key(|(depth, _)| *depth)
        .map(|(_, path)| path)
        .ok_or_else(|| "working directory is outside the granted workspace".to_owned())
}

fn sensitive_workspace_mounts(
    root: &Path,
    external_files: &[ExternalPathGrant],
) -> Result<Vec<SensitiveWorkspaceMount>, String> {
    const MAX_ENTRIES: usize = 250_000;
    const MAX_DEPTH: usize = 128;

    let mut candidates = Vec::new();
    let mut scan_roots = vec![(root.to_path_buf(), PathBuf::from("/workspace"))];
    for grant in external_files {
        if grant.source_path.is_dir() && grant.mount_path.starts_with(Path::new("/workspace")) {
            scan_roots.push((grant.source_path.clone(), grant.mount_path.clone()));
        } else if grant.source_path.is_file()
            && grant.mount_path.starts_with(Path::new("/workspace"))
            && neurust::tool::worker::is_sensitive_workspace_file(
                grant.source_path.parent().unwrap_or(Path::new("/")),
                &grant.source_path,
            )
        {
            candidates.push(grant.mount_path.clone());
        }
    }
    #[cfg(unix)]
    let mut all_files = Vec::new();
    #[cfg(unix)]
    let mut sensitive_hard_link_ids = std::collections::HashSet::new();
    let mut visited = 0usize;
    for (source_root, mount_root) in &scan_roots {
        let mut stack = vec![(source_root.clone(), 0usize)];
        while let Some((directory, depth)) = stack.pop() {
            if depth > MAX_DEPTH {
                return Err(format!("workspace secret scan exceeds {MAX_DEPTH} directory levels"));
            }
            let entries = std::fs::read_dir(&directory).map_err(|error| {
                format!("cannot inspect workspace directory {}: {error}", directory.display())
            })?;
            for entry in entries {
                let entry = entry.map_err(|error| {
                    format!("cannot inspect workspace entry in {}: {error}", directory.display())
                })?;
                visited = visited.saturating_add(1);
                if visited > MAX_ENTRIES {
                    return Err(format!("workspace secret scan exceeds {MAX_ENTRIES} entries"));
                }
                let path = entry.path();
                let metadata = std::fs::symlink_metadata(&path).map_err(|error| {
                    format!("cannot inspect workspace entry {}: {error}", path.display())
                })?;
                let relative = path.strip_prefix(source_root).map_err(|_| {
                    format!("workspace entry escaped during scan: {}", path.display())
                })?;
                let mount_path = mount_root.join(relative);
                if metadata.file_type().is_symlink() {
                    let lexical_sensitive =
                        neurust::tool::worker::sensitive_workspace_path(relative);
                    let Ok(resolved) = path.canonicalize() else {
                        if lexical_sensitive {
                            return Err(format!(
                                "cannot resolve sensitive workspace symlink {}",
                                path.display()
                            ));
                        }
                        continue;
                    };
                    let sensitive = lexical_sensitive
                        || scan_roots.iter().any(|(candidate_root, _)| {
                            neurust::tool::worker::is_sensitive_workspace_file(
                                candidate_root,
                                &resolved,
                            )
                        });
                    if sensitive && resolved.is_dir() {
                        return Err(format!(
                            "cannot safely mask sensitive workspace directory symlink {}",
                            path.display()
                        ));
                    }
                    if sensitive && resolved.is_file() {
                        let mapped = scan_roots
                            .iter()
                            .find_map(|(candidate_root, candidate_mount)| {
                                resolved
                                    .strip_prefix(candidate_root)
                                    .ok()
                                    .map(|relative| candidate_mount.join(relative))
                            })
                            .ok_or_else(|| {
                                format!(
                                    "sensitive workspace symlink resolves outside granted mounts: {}",
                                    path.display()
                                )
                            })?;
                        candidates.push(mapped);
                    }
                    continue;
                }
                let sensitive = neurust::tool::worker::sensitive_workspace_path(relative);
                if metadata.is_dir() {
                    stack.push((path.clone(), depth + 1));
                }
                if !metadata.is_file() {
                    continue;
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    let id = (metadata.dev(), metadata.ino());
                    all_files.push((mount_path.clone(), id));
                    if sensitive && metadata.nlink() > 1 {
                        sensitive_hard_link_ids.insert(id);
                    }
                }
                if sensitive {
                    candidates.push(mount_path);
                }
            }
        }
    }

    #[cfg(unix)]
    for (mount_path, inode) in all_files {
        if sensitive_hard_link_ids.contains(&inode) && !candidates.contains(&mount_path) {
            candidates.push(mount_path);
        }
    }

    let mut mounts =
        candidates.into_iter().map(|path| SensitiveWorkspaceMount { path }).collect::<Vec<_>>();
    mounts.sort_by(|left, right| left.path.cmp(&right.path));
    mounts.dedup_by(|left, right| left.path == right.path);
    Ok(mounts)
}

fn admitted_external_files(
    workspace: &Path,
    access: WorkspaceAccess,
    approved_paths: &[ApprovedExternalPath],
) -> Result<Vec<ExternalPathGrant>, String> {
    #[cfg(target_os = "linux")]
    let _ = access;

    #[cfg(not(target_os = "linux"))]
    if !approved_paths.is_empty() {
        let _ = (workspace, access);
        return Err(
            "approved external file mounts are available only with the Linux sandbox".into()
        );
    }

    let mut grants: Vec<ExternalPathGrant> = Vec::with_capacity(approved_paths.len());
    for approved in approved_paths {
        let canonical = approved.host_path.canonicalize().map_err(|error| {
            format!(
                "cannot resolve approved external target {}: {error}",
                approved.host_path.display()
            )
        })?;
        let mount_path = validated_external_mount_path(&approved.tool_path)?;
        if canonical.starts_with(workspace) {
            continue;
        }
        let metadata = std::fs::metadata(&canonical).map_err(|error| {
            format!("cannot inspect approved external target {}: {error}", canonical.display())
        })?;
        if !canonical.is_absolute() || (!metadata.is_file() && !metadata.is_dir()) {
            return Err(format!(
                "approved external target {} must be an existing regular file or directory",
                canonical.display()
            ));
        }
        if protected_runtime_path(&canonical)
            || canonical == Path::new("/workspace")
            || canonical.starts_with("/workspace")
            || reserved_worker_mount_path(&mount_path)
        {
            return Err(format!(
                "approved external target {} overlaps a host-owned runtime mount",
                mount_path.display()
            ));
        }
        if grants.iter().any(|grant: &ExternalPathGrant| {
            grant.source_path == canonical && grant.mount_path == mount_path
        }) {
            continue;
        }
        #[cfg(target_os = "linux")]
        let source = {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_PATH | libc::O_CLOEXEC)
                .open(&canonical)
                .map_err(|error| {
                    format!("cannot pin approved external target {}: {error}", canonical.display())
                })?
        };
        #[cfg(not(target_os = "linux"))]
        let _ = access;
        grants.push(ExternalPathGrant {
            source_path: canonical,
            mount_path,
            #[cfg(target_os = "linux")]
            source,
        });
    }
    Ok(grants)
}

fn pin_executables(paths: &[PathBuf]) -> Result<Vec<PinnedExecutableGrant>, String> {
    if paths.len() > 8 {
        return Err("a worker may pin at most eight executables".to_owned());
    }
    #[cfg(not(target_os = "linux"))]
    if !paths.is_empty() {
        return Err("pinned executables are available only with the Linux sandbox".to_owned());
    }

    let mut grants = Vec::with_capacity(paths.len());
    for (index, path) in paths.iter().enumerate() {
        let canonical = path.canonicalize().map_err(|error| {
            format!("cannot resolve approved executable {}: {error}", path.display())
        })?;
        if !path.is_absolute() || canonical != *path {
            return Err(format!(
                "approved executable {} must already be canonical and absolute",
                path.display()
            ));
        }
        let metadata = std::fs::metadata(&canonical).map_err(|error| {
            format!("cannot inspect approved executable {}: {error}", canonical.display())
        })?;
        if !metadata.is_file() {
            return Err(format!(
                "approved executable {} is not a regular file",
                canonical.display()
            ));
        }
        #[cfg(target_os = "linux")]
        let source = {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_PATH | libc::O_CLOEXEC)
                .open(&canonical)
                .map_err(|error| {
                    format!("cannot pin approved executable {}: {error}", canonical.display())
                })?
        };
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let opened = source.metadata().map_err(|error| {
                format!("cannot inspect pinned executable {}: {error}", canonical.display())
            })?;
            if !opened.is_file()
                || (opened.dev(), opened.ino()) != (metadata.dev(), metadata.ino())
                || opened.permissions().mode() & 0o111 == 0
            {
                return Err(format!(
                    "approved executable {} changed while it was being pinned or is not executable",
                    canonical.display()
                ));
            }
        }
        grants.push(PinnedExecutableGrant {
            mount_path: Path::new("/run/agent/executables").join(index.to_string()),
            #[cfg(target_os = "linux")]
            source,
        });
    }
    Ok(grants)
}

fn protected_runtime_path(path: &Path) -> bool {
    ["/usr", "/bin", "/sbin", "/lib", "/lib64", "/etc", "/opt", "/proc", "/dev", "/run"]
        .iter()
        .any(|root| path.starts_with(root))
}

fn reserved_worker_mount_path(path: &Path) -> bool {
    protected_runtime_path(path) || path == Path::new("/workspace") || path.starts_with("/tmp")
}

fn validated_external_mount_path(path: &Path) -> Result<PathBuf, String> {
    let text = path
        .to_str()
        .ok_or_else(|| "approved external worker path must be valid UTF-8".to_owned())?;
    if !text.starts_with('/') || text == "/" {
        return Err("approved external target has an invalid worker path".into());
    }
    if text[1..].split('/').any(|component| matches!(component, "" | "." | "..")) {
        return Err("approved external worker path must be normalized".into());
    }
    if reserved_worker_mount_path(path) {
        return Err(format!(
            "approved external worker path {} overlaps a reserved mount",
            path.display()
        ));
    }
    Ok(path.to_path_buf())
}

fn fixed_runtime_directory(path: &Path) -> bool {
    ["/etc", "/etc/ssl", "/opt", "/workspace", "/run", "/run/agent", "/tmp", "/proc", "/dev"]
        .iter()
        .any(|directory| path == Path::new(directory))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ToolExecutionRoute {
    Worker,
    DaemonService,
    ContainerService,
    Reject,
}

pub(crate) fn execution_route(tool: &dyn Tool, input: &serde_json::Value) -> ToolExecutionRoute {
    if tool.container_run_request(input).is_some() {
        ToolExecutionRoute::ContainerService
    } else if tool.runs_in_daemon_for_input(input) {
        ToolExecutionRoute::DaemonService
    } else if tool.worker_spec().is_some() {
        ToolExecutionRoute::Worker
    } else if tool.runs_in_daemon() {
        ToolExecutionRoute::DaemonService
    } else {
        ToolExecutionRoute::Reject
    }
}

/// A verified daemon-created private Unix socket path for one execution.
pub(crate) struct BrokerSocket(PathBuf);

impl BrokerSocket {
    #[cfg(unix)]
    pub(crate) fn verify(path: &Path) -> Result<Self, String> {
        use std::os::unix::fs::{FileTypeExt, PermissionsExt};

        let metadata = std::fs::symlink_metadata(path)
            .map_err(|error| format!("cannot inspect worker broker socket: {error}"))?;
        if !metadata.file_type().is_socket() {
            return Err("worker broker endpoint is not a Unix socket".to_owned());
        }
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err("worker broker socket permissions must exclude group and other".to_owned());
        }
        let parent = path
            .parent()
            .ok_or_else(|| "worker broker socket has no parent directory".to_owned())?;
        let parent_metadata = std::fs::symlink_metadata(parent)
            .map_err(|error| format!("cannot inspect worker broker directory: {error}"))?;
        if !parent_metadata.is_dir() || parent_metadata.permissions().mode() & 0o077 != 0 {
            return Err("worker broker directory must be private".to_owned());
        }
        Ok(Self(path.to_path_buf()))
    }

    #[cfg(not(unix))]
    pub(crate) fn verify(_path: &Path) -> Result<Self, String> {
        Err("this worker broker transport is not available on this platform".to_owned())
    }
}

/// The running Picogent binary, canonicalized and checked before it is made
/// executable inside a worker namespace.
pub(crate) struct VerifiedWorker(PathBuf);

impl VerifiedWorker {
    pub(crate) fn current_executable() -> Result<Self, String> {
        let executable = std::env::current_exe()
            .map_err(|error| format!("cannot resolve Picogent executable: {error}"))?
            .canonicalize()
            .map_err(|error| format!("cannot canonicalize Picogent executable: {error}"))?;
        let metadata = std::fs::metadata(&executable)
            .map_err(|error| format!("cannot inspect Picogent executable: {error}"))?;
        if !metadata.is_file() {
            return Err("Picogent worker executable is not a regular file".to_owned());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if metadata.permissions().mode() & 0o022 != 0 {
                return Err("Picogent worker executable is writable by group or other".to_owned());
            }
        }
        Ok(Self(executable))
    }

    #[cfg(test)]
    fn for_test(path: &Path) -> Result<Self, String> {
        let path = path
            .canonicalize()
            .map_err(|error| format!("cannot resolve worker executable: {error}"))?;
        let metadata = std::fs::metadata(&path)
            .map_err(|error| format!("cannot inspect worker executable: {error}"))?;
        if !metadata.is_file() {
            return Err("worker executable is not a regular file".to_owned());
        }
        Ok(Self(path))
    }
}

/// The executable passed verification and can establish the required
/// namespaces and mount controls on this host.
pub(crate) struct VerifiedBubblewrap(PathBuf);

/// Fixed, already validated command plan. Its fields cannot be populated by
/// the daemon request path or any code outside this module.
pub(crate) struct SandboxCommand {
    program: PathBuf,
    args: Vec<std::ffi::OsString>,
    #[cfg(target_os = "linux")]
    inherited_fds: Vec<std::os::fd::RawFd>,
}

#[cfg(target_os = "linux")]
impl VerifiedBubblewrap {
    pub(crate) async fn discover_and_verify() -> Result<Self, String> {
        use std::os::unix::fs::PermissionsExt;
        use tokio::process::Command;

        let executable = find_executable("bwrap")?;
        let executable = executable
            .canonicalize()
            .map_err(|error| format!("cannot resolve Bubblewrap executable: {error}"))?;
        let metadata = std::fs::metadata(&executable)
            .map_err(|error| format!("cannot inspect Bubblewrap executable: {error}"))?;
        if !metadata.is_file() || metadata.permissions().mode() & 0o022 != 0 {
            return Err("Bubblewrap must be a regular file not writable by group or other".into());
        }

        let version = tokio::time::timeout(
            Duration::from_secs(5),
            Command::new(&executable).env_clear().arg("--version").output(),
        )
        .await
        .map_err(|_| "Bubblewrap version check timed out".to_owned())?
        .map_err(|error| format!("cannot run Bubblewrap: {error}"))?;
        if !version.status.success()
            || !String::from_utf8_lossy(&version.stdout).contains("bubblewrap")
        {
            return Err("Bubblewrap version check failed".to_owned());
        }
        let help = tokio::time::timeout(
            Duration::from_secs(5),
            Command::new(&executable).env_clear().arg("--help").output(),
        )
        .await
        .map_err(|_| "Bubblewrap capability check timed out".to_owned())?
        .map_err(|error| format!("cannot inspect Bubblewrap capabilities: {error}"))?;
        let help = format!(
            "{}{}",
            String::from_utf8_lossy(&help.stdout),
            String::from_utf8_lossy(&help.stderr)
        );
        if !help.contains("--ro-bind-fd") || !help.contains("--bind-fd") {
            return Err("Bubblewrap must support pinned file-descriptor bind mounts".into());
        }

        let mut probe_args: Vec<std::ffi::OsString> = [
            "--die-with-parent",
            "--new-session",
            "--unshare-all",
            "--clearenv",
            "--proc",
            "/proc",
            "--dev",
            "/dev",
            "--tmpfs",
            "/tmp",
        ]
        .into_iter()
        .map(Into::into)
        .collect();
        append_runtime_mounts(&mut probe_args);
        probe_args.extend(["--".into(), "/usr/bin/true".into()]);

        let probe = tokio::time::timeout(
            Duration::from_secs(5),
            Command::new(&executable).env_clear().args(probe_args).output(),
        )
        .await
        .map_err(|_| "Bubblewrap namespace probe timed out".to_owned())?
        .map_err(|error| format!("cannot run Bubblewrap namespace probe: {error}"))?;
        if !probe.status.success() {
            return Err("Bubblewrap cannot establish the required Linux sandbox controls".into());
        }
        Ok(Self(executable))
    }
}

/// One delegated cgroup v2 child containing a gated worker launcher.
///
/// The parent must attach the blocked launcher with [`Self::attach_gated_pid`]
/// before releasing its start gate. That ordering prevents any worker code
/// from running outside the configured memory and process ceilings.
#[cfg(target_os = "linux")]
pub(crate) struct CgroupLease {
    root: PathBuf,
    path: PathBuf,
    recovery_record: PathBuf,
}

/// A launcher whose first instruction after `fork` waits for the daemon to
/// attach it to its cgroup. Dropping the handle kills the process and its
/// descendants; normal completion must call [`Self::wait_and_reap`].
#[cfg(target_os = "linux")]
pub(crate) struct GatedWorker {
    child: tokio::process::Child,
    cgroup: Option<CgroupLease>,
}

#[cfg(any(target_os = "linux", test))]
fn wait_cleanup_error(wait_error: &std::io::Error, cleanup: Result<(), String>) -> String {
    match cleanup {
        Ok(()) => format!("cannot wait for sandbox worker: {wait_error}"),
        Err(cleanup_error) => format!(
            "cannot wait for sandbox worker: {wait_error}; cannot confirm sandbox cleanup: {cleanup_error}"
        ),
    }
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn append_cleanup_failure(
    primary: String,
    cleanup: Result<(), String>,
    operation: &str,
) -> String {
    match cleanup {
        Ok(()) => primary,
        Err(error) => format!("{primary}; {operation}: {error}"),
    }
}

#[cfg(target_os = "linux")]
impl GatedWorker {
    pub(crate) fn abort(mut self) -> Result<(), String> {
        let mut errors = Vec::new();
        if let Some(cgroup) = self.cgroup.as_ref()
            && let Err(error) = write_cgroup_value(&cgroup.root.join("cgroup.kill"), "1")
        {
            errors.push(format!("cannot signal worker cgroup termination: {error}"));
        }
        if let Err(error) = self.child.start_kill()
            && error.kind() != std::io::ErrorKind::InvalidInput
        {
            errors.push(format!("cannot signal worker termination: {error}"));
        }
        if errors.is_empty() { Ok(()) } else { Err(errors.join("; ")) }
    }

    pub(crate) fn take_stdin(&mut self) -> Option<tokio::process::ChildStdin> {
        self.child.stdin.take()
    }

    pub(crate) fn take_stdout(&mut self) -> Option<tokio::process::ChildStdout> {
        self.child.stdout.take()
    }

    pub(crate) fn take_stderr(&mut self) -> Option<tokio::process::ChildStderr> {
        self.child.stderr.take()
    }

    pub(crate) async fn wait_and_reap(
        mut self,
        timeout: Duration,
    ) -> Result<std::process::ExitStatus, String> {
        let status = match tokio::time::timeout(timeout, self.child.wait()).await {
            Ok(Ok(status)) => status,
            Ok(Err(error)) => {
                let _ = self.child.start_kill();
                let _ = self.child.wait().await;
                let cleanup = match self.cgroup.take() {
                    Some(cgroup) => cgroup.kill_and_remove().await,
                    None => Ok(()),
                };
                return Err(wait_cleanup_error(&error, cleanup));
            }
            Err(_) => {
                let _ = self.child.start_kill();
                let _ = self.child.wait().await;
                if let Some(cgroup) = self.cgroup.take() {
                    cgroup.kill_and_remove().await?;
                }
                return Err("sandbox worker did not exit after its response".to_owned());
            }
        };
        if let Some(cgroup) = self.cgroup.take() {
            cgroup.kill_and_remove().await?;
        }
        Ok(status)
    }

    pub(crate) async fn terminate_and_reap(mut self) -> Result<(), String> {
        let _ = self.child.start_kill();
        let _ = self.child.wait().await;
        if let Some(cgroup) = self.cgroup.take() {
            cgroup.kill_and_remove().await?;
        }
        Ok(())
    }

    pub(crate) async fn wait_to_completion(mut self) -> Result<std::process::ExitStatus, String> {
        let status = match self.child.wait().await {
            Ok(status) => status,
            Err(error) => {
                let _ = self.child.start_kill();
                let _ = self.child.wait().await;
                let cleanup = match self.cgroup.take() {
                    Some(cgroup) => cgroup.kill_and_remove().await,
                    None => Ok(()),
                };
                return Err(wait_cleanup_error(&error, cleanup));
            }
        };
        if let Some(cgroup) = self.cgroup.take() {
            cgroup.kill_and_remove().await?;
        }
        Ok(status)
    }
}

#[cfg(target_os = "linux")]
impl Drop for GatedWorker {
    fn drop(&mut self) {
        let Some(cgroup) = self.cgroup.take() else { return };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                if let Err(error) = cgroup.kill_and_remove().await {
                    tracing::error!(target: "picogent::sandbox", %error, "dropped worker cgroup cleanup failed");
                }
            });
        } else {
            tracing::error!(
                target: "picogent::sandbox",
                "dropped worker without an active runtime; cgroup kill was requested but could not be confirmed"
            );
        }
    }
}

/// Start the already-verified Bubblewrap command behind a private gate, attach
/// its blocked PID to the prepared resource cgroup, and only then release it.
#[cfg(target_os = "linux")]
pub(crate) async fn spawn_gated(
    command_plan: SandboxCommand,
    cgroup: CgroupLease,
) -> Result<GatedWorker, String> {
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;
    use tokio::process::Command;

    let inherited_fds = command_plan.inherited_fds;
    let mut command = Command::new("/bin/sh");
    let gate_script = "IFS= read -r gate_release || exit 125; [ \"$gate_release\" = go ] || exit 125; exec \"$@\"";
    command
        .arg("-c")
        .arg(gate_script)
        .arg("picogent-worker-gate")
        .arg(command_plan.program)
        .args(command_plan.args)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // SAFETY: this child hook adjusts close-on-exec flags on daemon-owned file
    // descriptors only. It performs no allocation and does not wait; the shell
    // gate blocks on its piped stdin after exec returns control to the parent,
    // which can then attach the process to its cgroup.
    unsafe {
        command.as_std_mut().pre_exec(move || {
            for fd in &inherited_fds {
                let flags = libc::fcntl(*fd, libc::F_GETFD);
                if flags < 0 || libc::fcntl(*fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }

            Ok(())
        });
    }

    let mut child =
        command.spawn().map_err(|error| format!("cannot start Bubblewrap worker: {error}"))?;

    let Some(pid) = child.id() else {
        let error =
            cleanup_failed_spawn(&mut child, cgroup, "sandbox worker has no process ID".to_owned())
                .await;
        return Err(error);
    };
    if let Err(error) = cgroup.attach_gated_pid(pid) {
        return Err(cleanup_failed_spawn(&mut child, cgroup, error).await);
    }
    let Some(stdin) = child.stdin.as_mut() else {
        return Err(cleanup_failed_spawn(
            &mut child,
            cgroup,
            "sandbox worker start gate has no stdin pipe".to_owned(),
        )
        .await);
    };
    if let Err(error) = stdin.write_all(b"go\n").await {
        return Err(cleanup_failed_spawn(
            &mut child,
            cgroup,
            format!("cannot release sandbox worker start gate: {error}"),
        )
        .await);
    }
    Ok(GatedWorker { child, cgroup: Some(cgroup) })
}

#[cfg(target_os = "linux")]
async fn cleanup_failed_spawn(
    child: &mut tokio::process::Child,
    cgroup: CgroupLease,
    mut error: String,
) -> String {
    let kill = child.start_kill();
    if let Err(wait_error) = child.wait().await {
        error = append_cleanup_failure(
            error,
            kill.map_err(|kill_error| kill_error.to_string()),
            "sandbox worker kill failed",
        );
        error = append_cleanup_failure(
            error,
            Err(wait_error.to_string()),
            "sandbox worker reap failed",
        );
    }
    append_cleanup_failure(error, cgroup.kill_and_remove().await, "cgroup cleanup failed")
}

#[cfg(target_os = "linux")]
impl CgroupLease {
    pub(crate) fn create(limits: WorkerLimits) -> Result<Self, String> {
        let limits = limits.validate()?;
        let (root, recovery_record) = create_registered_delegated_run_root()?;

        let path = root.join("worker");
        if let Err(error) = std::fs::create_dir(&path) {
            if std::fs::remove_dir(&root).is_ok() {
                let _ = std::fs::remove_file(&recovery_record);
            }
            return Err(format!("cannot create worker cgroup {}: {error}", path.display()));
        }

        let configured = (|| {
            require_cgroup_file(&path, "memory.max")?;
            require_cgroup_file(&path, "pids.max")?;
            require_cgroup_file(&path, "cgroup.kill")?;
            write_cgroup_value(&path.join("memory.max"), &limits.memory_bytes.to_string())?;
            write_cgroup_value(&path.join("pids.max"), &limits.cgroup_process_limit().to_string())?;
            write_cgroup_value(&path.join("memory.oom.group"), "1")?;
            Ok::<(), String>(())
        })();
        if let Err(error) = configured {
            if remove_cgroup_tree(&root, &path).is_ok() {
                let _ = std::fs::remove_file(&recovery_record);
            }
            return Err(error);
        }
        Ok(Self { root, path, recovery_record })
    }

    /// Move a launcher that is blocked on its start gate into this cgroup.
    pub(crate) fn attach_gated_pid(&self, pid: u32) -> Result<(), String> {
        if pid == 0 {
            return Err("worker launcher PID must be nonzero".to_owned());
        }
        write_cgroup_value(&self.path.join("cgroup.procs"), &pid.to_string())
    }

    /// Kill every descendant and remove the cgroup after the kernel reports it
    /// empty. A caller must treat timeout as a failed cleanup and keep the
    /// execution fenced.
    pub(crate) async fn kill_and_remove(self) -> Result<(), String> {
        write_cgroup_value(&self.root.join("cgroup.kill"), "1")?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let events = std::fs::read_to_string(self.root.join("cgroup.events"))
                .map_err(|error| format!("cannot read worker cgroup root events: {error}"))?;
            if events.lines().any(|line| line == "populated 0") {
                remove_cgroup_tree(&self.root, &self.path)?;
                std::fs::remove_file(&self.recovery_record).map_err(|error| {
                    format!("cannot remove worker cgroup recovery record: {error}")
                })?;
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                return Err("worker cgroup remained populated after kill".to_owned());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for CgroupLease {
    fn drop(&mut self) {
        if write_cgroup_value(&self.root.join("cgroup.kill"), "1").is_ok()
            && cgroup_is_empty(&self.root).unwrap_or(false)
            && remove_cgroup_tree(&self.root, &self.path).is_ok()
        {
            let _ = std::fs::remove_file(&self.recovery_record);
        }
    }
}

#[cfg(target_os = "linux")]
fn delegated_cgroup_candidates() -> Result<Vec<PathBuf>, String> {
    let membership_contents = std::fs::read_to_string("/proc/self/cgroup")
        .map_err(|error| format!("cannot read daemon cgroup membership: {error}"))?;
    let membership = membership_contents
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .ok_or_else(|| "daemon is not running in a unified cgroup v2 hierarchy".to_owned())?;
    let membership = Path::new(membership);
    if membership.components().any(|part| {
        !matches!(part, std::path::Component::RootDir | std::path::Component::Normal(_))
    }) {
        return Err("daemon cgroup membership path is invalid".to_owned());
    }
    let mountinfo = std::fs::read_to_string("/proc/self/mountinfo")
        .map_err(|error| format!("cannot read cgroup mount information: {error}"))?;
    let (mount_root, mount_point) = find_cgroup2_mount(&mountinfo)?;
    let relative = membership.strip_prefix(&mount_root).map_err(|_| {
        "daemon cgroup membership is outside the visible cgroup v2 mount".to_owned()
    })?;
    let mount = mount_point
        .canonicalize()
        .map_err(|error| format!("cannot resolve the cgroup v2 mount point: {error}"))?;
    let current = mount
        .join(relative)
        .canonicalize()
        .map_err(|error| format!("cannot resolve delegated cgroup subtree: {error}"))?;
    if !current.starts_with(&mount) || !current.is_dir() {
        return Err("daemon cgroup is outside the cgroup v2 mount".to_owned());
    }
    let mut candidates = Vec::new();
    let mut candidate = current;
    loop {
        candidates.push(candidate.clone());
        if candidate == mount || !candidate.pop() || !candidate.starts_with(&mount) {
            break;
        }
    }
    Ok(candidates)
}

#[cfg(target_os = "linux")]
fn create_registered_delegated_run_root() -> Result<(PathBuf, PathBuf), String> {
    let marker_dir = worker_cgroup_record_dir()?;
    let scope = worker_cgroup_scope();
    let mut failures = Vec::new();
    for parent in delegated_cgroup_candidates()? {
        let suffix = NEXT_CGROUP.fetch_add(1, Ordering::Relaxed);
        let root = parent.join(format!("picogent-run-{scope}-{}-{suffix}", std::process::id()));
        let root_name = root
            .file_name()
            .ok_or_else(|| "worker cgroup root has no directory name".to_owned())?;
        let record = marker_dir.join(format!("{}.record", root_name.to_string_lossy()));
        publish_cgroup_record(&record, &root)?;
        match std::fs::create_dir(&root) {
            Ok(()) => {}
            Err(error) => {
                std::fs::remove_file(&record).map_err(|cleanup| {
                    format!("cannot remove unused worker cgroup recovery record: {cleanup}")
                })?;
                failures.push(format!("{}: {error}", parent.display()));
                continue;
            }
        }
        let ready = enable_required_controllers(&root).and_then(|()| {
            require_cgroup_file(&root, "cgroup.kill")?;
            require_cgroup_file(&root, "cgroup.events")
        });
        match ready {
            Ok(()) => return Ok((root, record)),
            Err(error) => {
                if let Err(cleanup) = std::fs::remove_dir(&root) {
                    return Err(format!(
                        "cannot initialize delegated worker subtree ({error}) or remove {} ({cleanup})",
                        root.display()
                    ));
                }
                std::fs::remove_file(&record).map_err(|cleanup| {
                    format!("cannot remove failed worker cgroup recovery record: {cleanup}")
                })?;
                failures.push(format!("{}: {error}", root.display()));
            }
        }
    }
    Err(format!(
        "no writable delegated cgroup v2 subtree exposes memory and pids controllers ({})",
        failures.join("; ")
    ))
}

/// Kill workers left by a previous daemon process before accepting clients.
/// The private recovery records bind cleanup to this Picogent state directory.
#[cfg(target_os = "linux")]
pub(crate) async fn recover_orphaned_worker_cgroups() -> Result<usize, String> {
    recover_orphaned_worker_cgroups_for_state_dir(&crate::paths::state_dir()).await
}

#[cfg(target_os = "linux")]
async fn recover_orphaned_worker_cgroups_for_state_dir(state_dir: &Path) -> Result<usize, String> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};

    let marker_dir = worker_cgroup_record_dir_for_state_dir(state_dir)?;
    let metadata = match std::fs::symlink_metadata(&marker_dir) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => {
            return Err(format!("cannot inspect worker cgroup record directory: {error}"));
        }
    };
    // SAFETY: `geteuid` takes no pointers and reads the current effective UID.
    let effective_uid = unsafe { libc::geteuid() };
    if !metadata.file_type().is_dir() || metadata.uid() != effective_uid {
        return Err(format!(
            "refusing unsafe worker cgroup record directory {}",
            marker_dir.display()
        ));
    }
    std::fs::set_permissions(&marker_dir, std::fs::Permissions::from_mode(0o700))
        .map_err(|error| format!("cannot protect worker cgroup record directory: {error}"))?;

    let scope = worker_cgroup_scope_for_state_dir(state_dir);
    let expected_prefix = format!("picogent-run-{scope}-");
    let mut records = std::fs::read_dir(&marker_dir)
        .map_err(|error| format!("cannot list worker cgroup recovery records: {error}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("cannot read worker cgroup recovery record entry: {error}"))?;
    records.sort_by_key(std::fs::DirEntry::file_name);
    if records.is_empty() {
        return Ok(0);
    }
    let allowed_parents = delegated_cgroup_candidates()?;

    let mut recovered = 0;
    for entry in records {
        let record = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(root_name) = name.strip_suffix(".record") else {
            return Err(format!(
                "unexpected file in worker cgroup record directory: {}",
                record.display()
            ));
        };
        if !root_name.starts_with(&expected_prefix)
            || !valid_worker_cgroup_suffix(
                root_name.strip_prefix(&expected_prefix).unwrap_or_default(),
            )
        {
            return Err(format!("invalid worker cgroup recovery record name: {name}"));
        }
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(&record)
            .map_err(|error| format!("cannot open worker cgroup recovery record: {error}"))?;
        let metadata = file
            .metadata()
            .map_err(|error| format!("cannot inspect worker cgroup recovery record: {error}"))?;
        if !metadata.file_type().is_file()
            || metadata.uid() != effective_uid
            || metadata.nlink() != 1
            || metadata.len() > 4096
        {
            return Err(format!(
                "refusing unsafe worker cgroup recovery record {}",
                record.display()
            ));
        }
        let mut root_bytes = Vec::with_capacity(metadata.len() as usize);
        let mut bounded_record = std::io::Read::take(file, 4097);
        std::io::Read::read_to_end(&mut bounded_record, &mut root_bytes)
            .map_err(|error| format!("cannot read worker cgroup recovery record: {error}"))?;
        if root_bytes.len() > 4096 {
            return Err(format!(
                "worker cgroup recovery record exceeds its size limit: {}",
                record.display()
            ));
        }
        let recorded_root = path_from_record(&root_bytes)?;
        let root = match validate_recorded_cgroup_root(&recorded_root, root_name, &allowed_parents)?
        {
            Some(root) => root,
            None => {
                std::fs::remove_file(&record).map_err(|error| {
                    format!("cannot remove stale worker cgroup recovery record: {error}")
                })?;
                continue;
            }
        };
        let worker = root.join("worker");
        match std::fs::symlink_metadata(&worker) {
            Ok(worker_metadata) => {
                if !worker_metadata.file_type().is_dir() {
                    return Err(format!(
                        "refusing non-directory worker cgroup {}",
                        worker.display()
                    ));
                }
                require_cgroup_file(&root, "cgroup.kill")?;
                require_cgroup_file(&root, "cgroup.events")?;
                write_cgroup_value(&root.join("cgroup.kill"), "1")?;
                wait_for_empty_cgroup(&root).await?;
                remove_cgroup_tree(&root, &worker)?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                require_cgroup_file(&root, "cgroup.kill")?;
                require_cgroup_file(&root, "cgroup.events")?;
                write_cgroup_value(&root.join("cgroup.kill"), "1")?;
                wait_for_empty_cgroup(&root).await?;
                std::fs::remove_dir(&root)
                    .map_err(|error| format!("cannot remove empty worker cgroup root: {error}"))?;
            }
            Err(error) => return Err(format!("cannot inspect recorded worker cgroup: {error}")),
        }
        std::fs::remove_file(&record)
            .map_err(|error| format!("cannot remove recovered worker cgroup record: {error}"))?;
        recovered += 1;
    }
    Ok(recovered)
}

#[cfg(any(target_os = "linux", test))]
fn validate_recorded_cgroup_root(
    root: &Path,
    expected_name: &str,
    allowed_parents: &[PathBuf],
) -> Result<Option<PathBuf>, String> {
    if root.file_name().is_none_or(|file_name| file_name != std::ffi::OsStr::new(expected_name)) {
        return Err("worker cgroup record name does not match its path".to_owned());
    }
    let canonical = match root.canonicalize() {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("cannot resolve recorded worker cgroup: {error}")),
    };
    if canonical.as_path() != root
        || canonical
            .file_name()
            .is_none_or(|file_name| file_name != std::ffi::OsStr::new(expected_name))
    {
        return Err("recorded worker cgroup path changed during resolution".to_owned());
    }
    let parent = canonical
        .parent()
        .ok_or_else(|| "recorded worker cgroup has no parent".to_owned())?
        .canonicalize()
        .map_err(|error| format!("cannot resolve recorded worker cgroup parent: {error}"))?;
    if !allowed_parents.iter().any(|candidate| candidate == &parent) {
        return Err(format!(
            "recorded worker cgroup is outside delegated candidates: {}",
            canonical.display()
        ));
    }
    Ok(Some(canonical))
}

#[cfg(target_os = "linux")]
fn worker_cgroup_scope() -> String {
    worker_cgroup_scope_for_state_dir(&crate::paths::state_dir())
}

#[cfg(target_os = "linux")]
fn worker_cgroup_scope_for_state_dir(state_dir: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;

    let digest = Sha256::digest(state_dir.as_os_str().as_bytes());
    digest[..8].iter().fold(String::with_capacity(16), |mut scope, byte| {
        use std::fmt::Write as _;
        let _ = write!(scope, "{byte:02x}");
        scope
    })
}

#[cfg(target_os = "linux")]
fn worker_cgroup_record_dir() -> Result<PathBuf, String> {
    worker_cgroup_record_dir_for_state_dir(&crate::paths::state_dir())
}

#[cfg(target_os = "linux")]
fn worker_cgroup_record_dir_for_state_dir(state_dir: &Path) -> Result<PathBuf, String> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let path = state_dir.join("runtime").join("worker-cgroups");
    std::fs::create_dir_all(&path)
        .map_err(|error| format!("cannot create worker cgroup record directory: {error}"))?;
    let metadata = std::fs::symlink_metadata(&path)
        .map_err(|error| format!("cannot inspect worker cgroup record directory: {error}"))?;
    // SAFETY: `geteuid` takes no pointers and reads the current effective UID.
    let effective_uid = unsafe { libc::geteuid() };
    if !metadata.file_type().is_dir() || metadata.uid() != effective_uid {
        return Err(format!("refusing unsafe worker cgroup record directory {}", path.display()));
    }
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
        .map_err(|error| format!("cannot protect worker cgroup record directory: {error}"))?;
    Ok(path)
}

#[cfg(target_os = "linux")]
fn publish_cgroup_record(record: &Path, root: &Path) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;

    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(record)
        .map_err(|error| format!("cannot create worker cgroup recovery record: {error}"))?;
    if let Err(error) = file.write_all(root.as_os_str().as_bytes()).and_then(|()| file.sync_all()) {
        let _ = std::fs::remove_file(record);
        return Err(format!("cannot persist worker cgroup recovery record: {error}"));
    }
    let directory = std::fs::File::open(
        record
            .parent()
            .ok_or_else(|| "worker cgroup recovery record has no parent directory".to_owned())?,
    )
    .map_err(|error| format!("cannot open worker cgroup recovery directory: {error}"))?;
    if let Err(error) = directory.sync_all() {
        let _ = std::fs::remove_file(record);
        return Err(format!("cannot persist worker cgroup recovery directory: {error}"));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn path_from_record(bytes: &[u8]) -> Result<PathBuf, String> {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    validate_worker_cgroup_record_bytes(bytes)?;
    let path = PathBuf::from(OsString::from_vec(bytes.to_vec()));
    if !path.is_absolute()
        || path.components().any(|component| {
            !matches!(component, std::path::Component::RootDir | std::path::Component::Normal(_))
        })
    {
        return Err(
            "worker cgroup recovery record path is not a normalized absolute path".to_owned()
        );
    }
    Ok(path)
}

#[cfg(any(target_os = "linux", test))]
fn validate_worker_cgroup_record_bytes(bytes: &[u8]) -> Result<(), String> {
    if bytes.is_empty() || bytes.len() > 4096 || bytes.contains(&0) || bytes.contains(&b'\n') {
        return Err("worker cgroup recovery record contains an invalid path".to_owned());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn valid_worker_cgroup_suffix(suffix: &str) -> bool {
    let mut parts = suffix.split('-');
    matches!((parts.next(), parts.next(), parts.next()), (Some(pid), Some(sequence), None)
        if !pid.is_empty() && !sequence.is_empty()
            && pid.bytes().all(|byte| byte.is_ascii_digit())
            && sequence.bytes().all(|byte| byte.is_ascii_digit()))
}

#[cfg(target_os = "linux")]
async fn wait_for_empty_cgroup(path: &Path) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if cgroup_is_empty(path)? {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!("worker cgroup remained populated after kill: {}", path.display()));
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[cfg(target_os = "linux")]
fn cgroup_is_empty(path: &Path) -> Result<bool, String> {
    let events = std::fs::read_to_string(path.join("cgroup.events"))
        .map_err(|error| format!("cannot read worker cgroup events: {error}"))?;
    Ok(events.lines().any(|line| line == "populated 0"))
}

#[cfg(target_os = "linux")]
fn remove_cgroup_tree(root: &Path, worker: &Path) -> Result<(), String> {
    if worker.exists() {
        std::fs::remove_dir(worker)
            .map_err(|error| format!("cannot remove worker cgroup: {error}"))?;
    }
    std::fs::remove_dir(root)
        .map_err(|error| format!("cannot remove worker cgroup parent: {error}"))
}

fn find_cgroup2_mount(mountinfo: &str) -> Result<(PathBuf, PathBuf), String> {
    for line in mountinfo.lines() {
        let Some((left, right)) = line.split_once(" - ") else { continue };
        let left = left.split_whitespace().collect::<Vec<_>>();
        let right = right.split_whitespace().collect::<Vec<_>>();
        if right.first() != Some(&"cgroup2") || left.len() < 5 {
            continue;
        }
        let root = decode_mountinfo_path(left[3])?;
        let mount_point = decode_mountinfo_path(left[4])?;
        return Ok((PathBuf::from(root), PathBuf::from(mount_point)));
    }
    Err("no cgroup v2 mount is visible to the daemon".to_owned())
}

fn decode_mountinfo_path(value: &str) -> Result<String, String> {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\\' {
            if index + 3 >= bytes.len() {
                return Err("cgroup mount path has an incomplete escape".to_owned());
            }
            let digits = std::str::from_utf8(&bytes[index + 1..index + 4])
                .map_err(|_| "cgroup mount path has an invalid escape".to_owned())?;
            let byte = u8::from_str_radix(digits, 8)
                .map_err(|_| "cgroup mount path has an invalid escape".to_owned())?;
            if !matches!(byte, b' ' | b'\t' | b'\n' | b'\\') {
                return Err("cgroup mount path contains an unsupported escape".to_owned());
            }
            decoded.push(byte);
            index += 4;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).map_err(|_| "cgroup mount path is not valid UTF-8".to_owned())
}

#[cfg(target_os = "linux")]
fn enable_required_controllers(parent: &Path) -> Result<(), String> {
    let available = std::fs::read_to_string(parent.join("cgroup.controllers"))
        .map_err(|error| format!("cannot read delegated cgroup controllers: {error}"))?;
    for controller in ["memory", "pids"] {
        if !available.split_whitespace().any(|name| name == controller) {
            return Err(format!("delegated cgroup does not provide the {controller} controller"));
        }
    }
    let active = std::fs::read_to_string(parent.join("cgroup.subtree_control"))
        .map_err(|error| format!("cannot read cgroup subtree controls: {error}"))?;
    let missing = ["memory", "pids"]
        .into_iter()
        .filter(|controller| !active.split_whitespace().any(|name| name == *controller))
        .map(|controller| format!("+{controller}"))
        .collect::<Vec<_>>();
    if !missing.is_empty() {
        write_cgroup_value(&parent.join("cgroup.subtree_control"), &missing.join(" "))?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn require_cgroup_file(directory: &Path, name: &str) -> Result<(), String> {
    if directory.join(name).exists() {
        Ok(())
    } else {
        Err(format!("delegated worker cgroup does not expose {name}"))
    }
}

#[cfg(target_os = "linux")]
fn write_cgroup_value(path: &Path, value: &str) -> Result<(), String> {
    use std::io::Write;

    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .map_err(|error| format!("cannot open cgroup control {}: {error}", path.display()))?;
    file.write_all(value.as_bytes())
        .map_err(|error| format!("cannot set cgroup control {}: {error}", path.display()))
}

#[cfg(not(target_os = "linux"))]
impl VerifiedBubblewrap {
    pub(crate) async fn discover_and_verify() -> Result<Self, String> {
        Err("Bubblewrap worker sandbox is available only on Linux".to_owned())
    }
}

/// Build only the fixed Picogent worker command. Runtime mounts are owned by
/// this module; tool input travels over stdin and never becomes an argument.
pub(crate) fn bubblewrap_arguments(
    bwrap: &VerifiedBubblewrap,
    worker: &VerifiedWorker,
    workspace: &WorkspaceGrant,
    broker: &BrokerSocket,
) -> Result<SandboxCommand, String> {
    bubblewrap_arguments_with_entrypoint(bwrap, worker, workspace, Some(broker), "__worker")
}

/// Build the same fixed sandbox for a long-lived shell-job runner.
pub(crate) fn bubblewrap_shell_job_arguments(
    bwrap: &VerifiedBubblewrap,
    worker: &VerifiedWorker,
    workspace: &WorkspaceGrant,
    broker: &BrokerSocket,
) -> Result<SandboxCommand, String> {
    bubblewrap_arguments_with_entrypoint(bwrap, worker, workspace, Some(broker), "__shell_job")
}

/// Build the fixed launcher for one persistent MCP server. The configured
/// executable is pinned as the only executable grant and appears at the
/// protocol's numeric host-owned mount path.
pub(crate) fn bubblewrap_mcp_arguments(
    bwrap: &VerifiedBubblewrap,
    worker: &VerifiedWorker,
    workspace: &WorkspaceGrant,
    broker: &BrokerSocket,
) -> Result<SandboxCommand, String> {
    if workspace.executable_files.len() != 1 {
        return Err("MCP worker requires exactly one pinned server executable".to_owned());
    }
    if workspace.access != WorkspaceAccess::ReadWrite || workspace.root.is_none() {
        return Err("MCP worker requires a read-write workspace grant".to_owned());
    }
    bubblewrap_arguments_with_entrypoint(bwrap, worker, workspace, Some(broker), "__mcp_worker")
}

/// Validate the Linux mount paths Picogent assigns to a persistent MCP server.
/// Neurust treats these paths as backend-owned namespace values.
pub(crate) fn validate_mcp_namespace_paths(server: &McpServerSpec) -> Result<(), String> {
    if server.command.first().map(String::as_str) != Some("/run/agent/executables/0") {
        return Err("Picogent MCP executable is not at its pinned runtime mount".to_owned());
    }
    let valid_cwd = server.cwd.as_deref().is_some_and(|cwd| {
        let relative = cwd.strip_prefix("/workspace");
        let Some(relative) = relative else { return false };
        let relative_components = relative.strip_prefix('/').unwrap_or(relative);
        (relative.is_empty()
            || (relative.starts_with('/')
                && !relative_components.is_empty()
                && relative_components.split('/').all(|component| !component.is_empty())))
            && !cwd.contains('\\')
            && !cwd.chars().any(char::is_control)
            && relative_components.split('/').all(|component| component != "." && component != "..")
    });
    if !valid_cwd {
        return Err("Picogent MCP working directory is outside its workspace mount".to_owned());
    }
    Ok(())
}

/// Build the fixed, network-isolated launcher for a single Git checkpoint
/// operation. Checkpoint workers receive the minimum workspace access needed
/// by their closed operation and never receive an egress broker.
#[cfg(target_os = "linux")]
pub(crate) fn bubblewrap_checkpoint_arguments(
    bwrap: &VerifiedBubblewrap,
    worker: &VerifiedWorker,
    workspace: &WorkspaceGrant,
) -> Result<SandboxCommand, String> {
    if workspace.access == WorkspaceAccess::None || workspace.root.is_none() {
        return Err("checkpoint worker requires workspace access".to_owned());
    }
    if workspace.executable_files.len() != 1 {
        return Err("checkpoint worker requires exactly one pinned Git executable".to_owned());
    }
    bubblewrap_arguments_with_entrypoint(bwrap, worker, workspace, None, "__checkpoint_worker")
}

/// Build the closed, read-only Git status query used to add repository context
/// to an agent turn. Git and its repository config run inside the same network-
/// isolated workspace view and cgroup controls as other workers.
#[cfg(target_os = "linux")]
pub(crate) fn bubblewrap_git_status_arguments(
    bwrap: &VerifiedBubblewrap,
    workspace: &WorkspaceGrant,
    working_directory: &Path,
) -> Result<SandboxCommand, String> {
    use std::os::fd::AsRawFd;

    if workspace.access != WorkspaceAccess::ReadOnly || workspace.root.is_none() {
        return Err("Git status requires a read-only workspace grant".to_owned());
    }
    if workspace.executable_files.len() != 1 {
        return Err("Git status requires exactly one pinned executable".to_owned());
    }
    let mut components = working_directory.components();
    let rooted_at_workspace = matches!(components.next(), Some(std::path::Component::RootDir))
        && matches!(
            components.next(),
            Some(std::path::Component::Normal(name)) if name == "workspace"
        );
    if !working_directory.is_absolute()
        || !rooted_at_workspace
        || components.any(|component| !matches!(component, std::path::Component::Normal(_)))
    {
        return Err("Git status working directory must be below /workspace".to_owned());
    }

    let mut args: Vec<std::ffi::OsString> = [
        "--die-with-parent",
        "--new-session",
        "--unshare-all",
        "--clearenv",
        "--proc",
        "/proc",
        "--dev",
        "/dev",
        "--tmpfs",
        "/tmp",
        "--dir",
        "/run",
        "--dir",
        linux_runtime::DIRECTORY,
    ]
    .into_iter()
    .map(Into::into)
    .collect();
    append_runtime_mounts(&mut args);
    let root = workspace.root.as_ref().expect("validated workspace root");
    args.extend([
        "--ro-bind".into(),
        root.as_os_str().to_owned(),
        "/workspace".into(),
        "--dir".into(),
        linux_runtime::EXECUTABLES_DIRECTORY.into(),
        "--ro-bind-fd".into(),
        workspace.executable_files[0].source.as_raw_fd().to_string().into(),
        workspace.executable_files[0].mount_path.as_os_str().to_owned(),
    ]);
    for secret in &workspace.sensitive_files {
        args.extend(["--ro-bind".into(), "/dev/null".into(), secret.path.as_os_str().to_owned()]);
    }
    args.extend([
        "--setenv".into(),
        "HOME".into(),
        "/tmp".into(),
        "--setenv".into(),
        "TMPDIR".into(),
        "/tmp".into(),
        "--setenv".into(),
        "PATH".into(),
        "/usr/bin".into(),
        "--setenv".into(),
        "GIT_CONFIG_NOSYSTEM".into(),
        "1".into(),
        "--setenv".into(),
        "GIT_CONFIG_GLOBAL".into(),
        "/dev/null".into(),
        "--setenv".into(),
        "GIT_OPTIONAL_LOCKS".into(),
        "0".into(),
        "--chdir".into(),
        "/workspace".into(),
        "--".into(),
    ]);
    args.extend([
        workspace.executable_files[0].mount_path.as_os_str().to_owned(),
        "-C".into(),
        working_directory.as_os_str().to_owned(),
        "-c".into(),
        "core.fsmonitor=false".into(),
        "status".into(),
        "--porcelain=v1".into(),
        "--branch".into(),
        "-z".into(),
        "--untracked-files=normal".into(),
    ]);
    Ok(SandboxCommand {
        program: bwrap.0.clone(),
        args,
        inherited_fds: workspace
            .executable_files
            .iter()
            .map(|grant| grant.source.as_raw_fd())
            .collect(),
    })
}

fn bubblewrap_arguments_with_entrypoint(
    bwrap: &VerifiedBubblewrap,
    worker: &VerifiedWorker,
    workspace: &WorkspaceGrant,
    broker: Option<&BrokerSocket>,
    entrypoint: &str,
) -> Result<SandboxCommand, String> {
    let broker = broker.map(|broker| BrokerSocket::verify(&broker.0)).transpose()?;

    let mut args: Vec<std::ffi::OsString> = [
        "--die-with-parent",
        "--new-session",
        "--unshare-all",
        "--clearenv",
        "--proc",
        "/proc",
        "--dev",
        "/dev",
        "--tmpfs",
        "/tmp",
        "--dir",
        "/run",
        "--dir",
        linux_runtime::DIRECTORY,
    ]
    .into_iter()
    .map(Into::into)
    .collect();

    append_runtime_mounts(&mut args);
    args.extend([
        "--ro-bind".into(),
        worker.0.as_os_str().into(),
        linux_runtime::WORKER_EXECUTABLE.into(),
    ]);
    match (workspace.access, workspace.root.as_ref()) {
        (WorkspaceAccess::ReadOnly, Some(root)) => {
            args.extend(["--ro-bind".into(), root.as_os_str().into(), "/workspace".into()])
        }
        (WorkspaceAccess::ReadWrite, Some(root)) => {
            args.extend(["--bind".into(), root.as_os_str().into(), "/workspace".into()])
        }
        // This root is a daemon-created scratch copy containing the formatter
        // target and admitted config files, never the user's real workspace.
        (WorkspaceAccess::TargetWrite, Some(root)) => {
            args.extend(["--bind".into(), root.as_os_str().into(), "/workspace".into()])
        }
        (WorkspaceAccess::None, None) => {}
        _ => return Err("workspace grant does not match its resolved path".to_owned()),
    }
    let workspace_origin = workspace
        .root
        .as_deref()
        .filter(|_| workspace.access != WorkspaceAccess::None)
        .map(Path::to_path_buf);
    if let Some(origin) = workspace_origin.as_deref()
        && origin != Path::new("/workspace")
    {
        validate_workspace_origin_mount(origin)?;
        let mut created_directories = std::collections::HashSet::new();
        append_mount_parent_directories(&mut args, origin, &mut created_directories);
        args.extend(["--dir".into(), origin.as_os_str().into()]);
        let bind_flag =
            if workspace.access == WorkspaceAccess::ReadOnly { "--ro-bind" } else { "--bind" };
        args.extend([bind_flag.into(), origin.as_os_str().into(), origin.as_os_str().into()]);
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;

        if !workspace.executable_files.is_empty() {
            args.extend(["--dir".into(), "/run/agent/executables".into()]);
        }
        for grant in &workspace.executable_files {
            args.extend([
                "--ro-bind-fd".into(),
                grant.source.as_raw_fd().to_string().into(),
                grant.mount_path.as_os_str().into(),
            ]);
        }
        let mut created_directories = std::collections::HashSet::new();
        for grant in &workspace.external_files {
            let mut ancestors = grant.mount_path.ancestors().collect::<Vec<_>>();
            ancestors.reverse();
            for ancestor in
                ancestors.into_iter().skip(1).take_while(|path| *path != grant.mount_path)
            {
                if !protected_runtime_path(ancestor)
                    && !fixed_runtime_directory(ancestor)
                    && created_directories.insert(ancestor.to_path_buf())
                {
                    args.extend(["--dir".into(), ancestor.as_os_str().into()]);
                }
            }
            let bind_flag = if workspace.access == WorkspaceAccess::ReadWrite {
                "--bind-fd"
            } else {
                "--ro-bind-fd"
            };
            args.extend([
                bind_flag.into(),
                grant.source.as_raw_fd().to_string().into(),
                grant.mount_path.as_os_str().into(),
            ]);
            if grant.source_path != grant.mount_path {
                let mut ancestors = grant.source_path.ancestors().collect::<Vec<_>>();
                ancestors.reverse();
                for ancestor in
                    ancestors.into_iter().skip(1).take_while(|path| *path != grant.source_path)
                {
                    if !protected_runtime_path(ancestor)
                        && !fixed_runtime_directory(ancestor)
                        && created_directories.insert(ancestor.to_path_buf())
                    {
                        args.extend(["--dir".into(), ancestor.as_os_str().into()]);
                    }
                }
                args.extend([
                    bind_flag.into(),
                    grant.source.as_raw_fd().to_string().into(),
                    grant.source_path.as_os_str().into(),
                ]);
            }
            if let Some(origin) = workspace_origin.as_deref()
                && grant.mount_path.starts_with(Path::new("/workspace"))
            {
                let relative = grant
                    .mount_path
                    .strip_prefix(Path::new("/workspace"))
                    .map_err(|_| "external worker mount is outside /workspace".to_owned())?;
                if !relative.as_os_str().is_empty() {
                    let origin_mount = origin.join(relative);
                    args.extend([
                        bind_flag.into(),
                        grant.source.as_raw_fd().to_string().into(),
                        origin_mount.as_os_str().into(),
                    ]);
                }
            }
        }
    }
    for secret in &workspace.sensitive_files {
        if workspace
            .approved_sensitive_paths
            .iter()
            .any(|approved| secret.path == Path::new("/workspace").join(approved))
        {
            continue;
        }
        args.extend(["--ro-bind".into(), "/dev/null".into(), secret.path.as_os_str().into()]);
        for grant in &workspace.external_files {
            let Ok(relative) = secret.path.strip_prefix(&grant.mount_path) else { continue };
            let external_secret = grant.source_path.join(relative);
            args.extend(["--ro-bind".into(), "/dev/null".into(), external_secret.into()]);
        }
        if let Some(origin) = workspace_origin.as_deref() {
            let relative = secret
                .path
                .strip_prefix(Path::new("/workspace"))
                .map_err(|_| "sensitive worker mount is outside /workspace".to_owned())?;
            if !relative.as_os_str().is_empty() {
                args.extend([
                    "--ro-bind".into(),
                    "/dev/null".into(),
                    origin.join(relative).as_os_str().into(),
                ]);
            }
        }
    }
    if let Some(broker) = broker {
        args.extend([
            "--bind".into(),
            broker.0.as_os_str().into(),
            crate::worker_broker::WORKER_BROKER_SOCKET.into(),
        ]);
    }
    args.extend([
        "--setenv".into(),
        "HOME".into(),
        "/tmp".into(),
        "--setenv".into(),
        "TMPDIR".into(),
        "/tmp".into(),
        "--setenv".into(),
        "PATH".into(),
        "/usr/bin".into(),
        "--chdir".into(),
        if workspace.access == WorkspaceAccess::None { "/tmp" } else { "/workspace" }.into(),
        "--".into(),
        linux_runtime::WORKER_EXECUTABLE.into(),
        entrypoint.into(),
    ]);
    #[cfg(target_os = "linux")]
    let inherited_fds = {
        use std::os::fd::AsRawFd;
        workspace
            .external_files
            .iter()
            .map(|grant| grant.source.as_raw_fd())
            .chain(workspace.executable_files.iter().map(|grant| grant.source.as_raw_fd()))
            .collect()
    };
    Ok(SandboxCommand {
        program: bwrap.0.clone(),
        args,
        #[cfg(target_os = "linux")]
        inherited_fds,
    })
}

pub(crate) fn validate_workspace_origin_mount(origin: &Path) -> Result<(), String> {
    if !origin.is_absolute()
        || origin.components().any(|component| {
            !matches!(component, std::path::Component::RootDir | std::path::Component::Normal(_))
        })
        || origin == Path::new("/")
        || origin == Path::new("/tmp")
        || origin.starts_with(Path::new("/workspace"))
        || Path::new("/workspace").starts_with(origin)
        || protected_runtime_path(origin)
        || ["/usr", "/bin", "/sbin", "/lib", "/lib64", "/etc", "/opt", "/proc", "/dev", "/run"]
            .iter()
            .any(|reserved| Path::new(reserved).starts_with(origin))
    {
        return Err(format!(
            "workspace origin {} overlaps a reserved worker mount",
            origin.display()
        ));
    }
    Ok(())
}

fn append_mount_parent_directories(
    args: &mut Vec<std::ffi::OsString>,
    target: &Path,
    created: &mut std::collections::HashSet<PathBuf>,
) {
    let mut ancestors = target.ancestors().collect::<Vec<_>>();
    ancestors.reverse();
    for ancestor in ancestors.into_iter().skip(1).take_while(|path| *path != target) {
        if !protected_runtime_path(ancestor)
            && !fixed_runtime_directory(ancestor)
            && created.insert(ancestor.to_path_buf())
        {
            args.extend(["--dir".into(), ancestor.as_os_str().into()]);
        }
    }
}

fn append_runtime_mounts(args: &mut Vec<std::ffi::OsString>) {
    // This fixed host-owned runtime list covers merged and split-/usr Linux
    // layouts. Destinations are constants; callers cannot add mounts.
    for root in ["/usr", "/bin", "/sbin", "/lib", "/lib64"] {
        if Path::new(root).exists() {
            args.extend(["--dir".into(), root.into()]);
            args.extend(["--ro-bind".into(), root.into(), root.into()]);
        }
    }
    let cert_roots = ["/etc/ssl/certs", "/etc/ca-certificates"];
    if cert_roots.iter().any(|path| Path::new(path).is_dir()) {
        args.extend(["--dir".into(), "/etc".into()]);
    }
    if Path::new("/etc/ssl/certs").is_dir() {
        args.extend(["--dir".into(), "/etc/ssl".into()]);
    }
    for certs in cert_roots {
        if Path::new(certs).is_dir() {
            args.extend(["--ro-bind".into(), certs.into(), certs.into()]);
        }
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn find_executable(name: &str) -> Result<PathBuf, String> {
    let path = std::env::var_os("PATH").ok_or_else(|| "PATH is not set".to_owned())?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
        .ok_or_else(|| format!("executable `{name}` was not found on PATH"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleanup_failures_are_retained_with_the_original_worker_error() {
        assert_eq!(
            append_cleanup_failure(
                "worker call timed out".into(),
                Err("cgroup remained populated".into()),
                "worker shutdown failed",
            ),
            "worker call timed out; worker shutdown failed: cgroup remained populated"
        );
        assert_eq!(
            append_cleanup_failure("worker call timed out".into(), Ok(()), "shutdown failed"),
            "worker call timed out"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn bubblewrap_runtime_mountpoints_exist_before_binding() {
        let mut args = Vec::new();
        append_runtime_mounts(&mut args);

        for root in ["/usr", "/bin", "/sbin", "/lib", "/lib64"] {
            if !Path::new(root).exists() {
                continue;
            }
            let directory = args
                .windows(2)
                .position(|pair| pair[0] == "--dir" && pair[1] == root)
                .unwrap_or_else(|| panic!("Bubblewrap does not create mountpoint {root}"));
            let bind = args
                .windows(3)
                .position(|triple| {
                    triple[0] == "--ro-bind" && triple[1] == root && triple[2] == root
                })
                .unwrap_or_else(|| panic!("Bubblewrap does not bind runtime path {root}"));
            assert!(directory < bind, "Bubblewrap binds {root} before creating its mountpoint");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn repository_status_query_includes_branch_inside_the_sandbox() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().expect("temporary root");
        let workspace = directory.path().join("workspace");
        std::fs::create_dir(&workspace).expect("workspace directory");
        let git_path = directory.path().join("git");
        std::fs::write(&git_path, b"git").expect("Git executable");
        std::fs::set_permissions(&git_path, std::fs::Permissions::from_mode(0o700))
            .expect("Git executable mode");
        let grant = WorkspaceGrant::from_admitted_path_with_executables(
            &workspace,
            WorkspaceAccess::ReadOnly,
            &[],
            &[],
            &[git_path.canonicalize().expect("canonical Git executable")],
        )
        .expect("read-only Git workspace grant");

        let plan = bubblewrap_git_status_arguments(
            &VerifiedBubblewrap(directory.path().join("bwrap")),
            &grant,
            Path::new("/workspace/project"),
        )
        .expect("sandboxed Git status plan");
        let args = plan.args.iter().map(|arg| arg.to_string_lossy()).collect::<Vec<_>>();
        let status_args =
            args.windows(5).find(|window| window[0] == "status").expect("Git status arguments");

        assert_eq!(
            status_args,
            ["status", "--porcelain=v1", "--branch", "-z", "--untracked-files=normal"]
        );
        assert!(args.iter().any(|arg| arg == "--unshare-all"));
    }

    #[test]
    fn picogent_mcp_mount_contract_stays_in_the_linux_host_layer() {
        let mut server = McpServerSpec {
            server_id: "mcp_search".into(),
            command: vec!["/run/agent/executables/0".into()],
            cwd: Some("/workspace/project".into()),
            environment: Default::default(),
            workspace: WorkspaceAccess::ReadWrite,
            memory_bytes: 512 * 1024 * 1024,
            process_count: 16,
            timeout_ms: 30_000,
        };
        assert!(validate_mcp_namespace_paths(&server).is_ok());

        server.command[0] = "/usr/bin/untrusted-server".into();
        assert!(validate_mcp_namespace_paths(&server).is_err());
        server.command[0] = "/run/agent/executables/0".into();

        for cwd in [
            "/workspace/../outside",
            "/workspace//project",
            "/workspace/project/",
            "/tmp",
            "/workspacesibling",
            "/workspace\\secret",
        ] {
            server.cwd = Some(cwd.into());
            assert!(validate_mcp_namespace_paths(&server).is_err(), "accepted {cwd}");
        }
    }

    #[test]
    fn worker_wait_errors_report_unconfirmed_cgroup_cleanup() {
        let wait_error = std::io::Error::other("wait failed");

        assert_eq!(
            wait_cleanup_error(&wait_error, Ok(())),
            "cannot wait for sandbox worker: wait failed"
        );
        assert_eq!(
            wait_cleanup_error(&wait_error, Err("cgroup is still populated".into())),
            "cannot wait for sandbox worker: wait failed; cannot confirm sandbox cleanup: cgroup is still populated"
        );
    }

    #[test]
    fn write_capability_requires_the_admitted_hardlink_snapshot() {
        let admitted = HardlinkWriteApproval {
            path: PathBuf::from("src/data.txt"),
            identity: neurust::tool::worker::HardlinkFileIdentity {
                device: 1,
                inode: 2,
                link_count: 2,
            },
        };
        let replaced = HardlinkWriteApproval {
            identity: neurust::tool::worker::HardlinkFileIdentity {
                inode: 3,
                ..admitted.identity.clone()
            },
            ..admitted.clone()
        };
        let admitted_slice = std::slice::from_ref(&admitted);

        assert!(validate_hardlink_write_snapshot(admitted_slice, admitted_slice, true).is_ok());
        assert!(validate_hardlink_write_snapshot(admitted_slice, admitted_slice, false).is_err());
        assert!(validate_hardlink_write_snapshot(&[replaced], admitted_slice, true).is_err());
        assert!(validate_hardlink_write_snapshot(&[], admitted_slice, true).is_err());
        assert!(validate_hardlink_write_snapshot(&[], &[], false).is_ok());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn workspace_hardlink_scan_returns_sorted_relative_paths() {
        let directory = tempfile::tempdir().expect("temporary root");
        let workspace = directory.path().join("workspace");
        std::fs::create_dir(&workspace).expect("workspace directory");
        std::fs::write(workspace.join("z.txt"), "linked z").expect("first file");
        std::fs::write(workspace.join("a.txt"), "linked a").expect("second file");
        std::fs::hard_link(workspace.join("z.txt"), directory.path().join("outside-z"))
            .expect("first external hard link");
        std::fs::hard_link(workspace.join("a.txt"), directory.path().join("outside-a"))
            .expect("second external hard link");

        assert_eq!(
            workspace_hardlinks(&workspace).expect("hard-link scan"),
            vec![PathBuf::from("a.txt"), PathBuf::from("z.txt")]
        );
    }

    #[test]
    fn external_working_directories_require_an_explicit_workspace_mount() {
        let directory = tempfile::tempdir().expect("temporary root");
        let workspace = directory.path().join("workspace");
        let external = directory.path().join("external");
        std::fs::create_dir(&workspace).expect("workspace directory");
        std::fs::create_dir_all(external.join("nested")).expect("external nested directory");
        let workdir = external.join("nested");

        assert!(admitted_worker_cwd(&workspace, &workdir, &[]).is_err());

        let approved = ApprovedExternalPath {
            host_path: external.clone(),
            tool_path: PathBuf::from("/workspace/approved-link"),
        };
        let mapped = admitted_worker_cwd(&workspace, &workdir, &[approved])
            .expect("approved external directory maps into the workspace view");
        assert_eq!(mapped, PathBuf::from("/workspace/approved-link/nested"));

        let internal = workspace.join("src");
        std::fs::create_dir(&internal).expect("internal directory");
        assert_eq!(
            admitted_worker_cwd(&workspace, &internal, &[]).expect("workspace cwd"),
            PathBuf::from("/workspace/src")
        );
    }

    struct RouteFixture {
        worker: Option<neurust::tool::worker::WorkerSpec>,
        container_service: bool,
        daemon_service: bool,
        daemon_for_flagged_input: bool,
    }

    impl Tool for RouteFixture {
        fn name(&self) -> &'static str {
            "route_fixture"
        }

        fn description(&self) -> &'static str {
            "execution route fixture"
        }

        fn worker_spec(&self) -> Option<neurust::tool::worker::WorkerSpec> {
            self.worker.clone()
        }

        fn container_run_request(
            &self,
            _input: &serde_json::Value,
        ) -> Option<Result<neurust::tool::ContainerRunRequest, String>> {
            self.container_service.then(|| {
                Ok(neurust::tool::ContainerRunRequest {
                    image:
                        "sha256:0000000000000000000000000000000000000000000000000000000000000000"
                            .into(),
                    language: "python".into(),
                    argv: vec!["python3".into(), "-e".into(), "print(1)".into()],
                    network: false,
                    read_write_workspace: false,
                    memory_mb: 256,
                    cpu_cores: 1.0,
                    process_count: 1,
                    timeout_ms: 30_000,
                })
            })
        }

        fn runs_in_daemon(&self) -> bool {
            self.daemon_service
        }

        fn runs_in_daemon_for_input(&self, input: &serde_json::Value) -> bool {
            self.daemon_service
                || (self.daemon_for_flagged_input
                    && input.get("daemonRead").and_then(serde_json::Value::as_bool) == Some(true))
        }

        fn schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        fn execute<'a>(
            &'a self,
            _context: &'a neurust::tool::ToolContext,
            _input: serde_json::Value,
        ) -> futures_util::future::BoxFuture<'a, neurust::Result<neurust::tool::ToolOutput>>
        {
            Box::pin(async { Ok(neurust::tool::ToolOutput::default()) })
        }
    }

    #[test]
    fn only_explicit_daemon_services_can_bypass_the_worker() {
        let ordinary = RouteFixture {
            worker: None,
            container_service: false,
            daemon_service: false,
            daemon_for_flagged_input: false,
        };
        let question = RouteFixture {
            worker: None,
            container_service: false,
            daemon_service: true,
            daemon_for_flagged_input: false,
        };
        let worker = RouteFixture {
            worker: Some(neurust_tools::worker::spec(
                neurust_tools::worker::READ,
                serde_json::Value::Null,
                WorkspaceAccess::ReadOnly,
                256 * 1024 * 1024,
                1,
                4 * 1024 * 1024,
                30_000,
                120_000,
            )),
            container_service: false,
            daemon_service: false,
            daemon_for_flagged_input: false,
        };
        let dynamic = RouteFixture {
            worker: Some(neurust_tools::worker::spec(
                neurust_tools::worker::READ,
                serde_json::Value::Null,
                WorkspaceAccess::ReadOnly,
                256 * 1024 * 1024,
                1,
                4 * 1024 * 1024,
                30_000,
                120_000,
            )),
            container_service: false,
            daemon_service: false,
            daemon_for_flagged_input: true,
        };
        let dual_contract = RouteFixture {
            worker: Some(neurust_tools::worker::spec(
                neurust_tools::worker::READ,
                serde_json::Value::Null,
                WorkspaceAccess::ReadOnly,
                256 * 1024 * 1024,
                1,
                4 * 1024 * 1024,
                30_000,
                120_000,
            )),
            container_service: true,
            daemon_service: false,
            daemon_for_flagged_input: true,
        };
        let websearch = RouteFixture {
            worker: Some(neurust_tools::worker::spec(
                neurust_tools::worker::WEBSEARCH,
                serde_json::to_value(neurust_tools::worker::WebSearchWorkerConfig {
                    provider: None,
                    providers: std::collections::HashMap::new(),
                    user_agent: "agent-test/1".into(),
                })
                .unwrap(),
                WorkspaceAccess::None,
                256 * 1024 * 1024,
                1,
                512 * 1024,
                30_000,
                120_000,
            )),
            container_service: false,
            daemon_service: false,
            daemon_for_flagged_input: false,
        };

        let input = serde_json::Value::Null;
        assert_eq!(execution_route(&ordinary, &input), ToolExecutionRoute::Reject);
        assert_eq!(execution_route(&question, &input), ToolExecutionRoute::DaemonService);
        assert_eq!(execution_route(&worker, &input), ToolExecutionRoute::Worker);
        assert_eq!(execution_route(&dual_contract, &input), ToolExecutionRoute::ContainerService);
        assert_eq!(
            execution_route(&dual_contract, &serde_json::json!({"daemonRead": true})),
            ToolExecutionRoute::ContainerService
        );
        assert_eq!(execution_route(&websearch, &input), ToolExecutionRoute::Worker);
        assert_eq!(
            execution_route(&dynamic, &serde_json::json!({"daemonRead": true})),
            ToolExecutionRoute::DaemonService
        );
    }

    #[test]
    fn preloaded_skill_lookup_uses_the_bounded_daemon_service_route() {
        let skill = neurust_tools::tool::skill::SkillTool::new(Vec::new());
        assert_eq!(
            execution_route(&skill, &serde_json::json!({"id": "release"})),
            ToolExecutionRoute::DaemonService
        );
    }

    #[test]
    fn container_sandbox_tool_uses_a_distinct_runtime_service_route() {
        let sandbox = neurust_tools::tool::sandbox::SandboxTool::default();
        for input in [
            serde_json::json!({"code": "print(1)"}),
            serde_json::json!({"code": "print(1)", "network": true}),
            serde_json::json!({"code": "print(1)", "readWriteWorkspace": true}),
            serde_json::Value::Null,
        ] {
            assert_eq!(
                execution_route(&sandbox, &input),
                ToolExecutionRoute::ContainerService,
                "container sandbox request must use its dedicated route: {input}"
            );
        }
    }

    #[test]
    fn worker_limits_reject_unbounded_or_zero_values() {
        let valid = WorkerLimits {
            memory_bytes: 256 * 1024 * 1024,
            process_count: 1,
            timeout: Duration::from_secs(30),
            output_bytes: 256 * 1024,
        };
        assert!(valid.validate().is_ok());
        assert!(WorkerLimits { process_count: 0, ..valid }.validate().is_err());
        assert!(WorkerLimits { memory_bytes: 1, ..valid }.validate().is_err());
        assert!(WorkerLimits { output_bytes: 17 * 1024 * 1024, ..valid }.validate().is_err());
    }

    #[test]
    fn cgroup_process_limit_reserves_bubblewrap_infrastructure() {
        let limits = WorkerLimits {
            memory_bytes: 256 * 1024 * 1024,
            process_count: 1,
            timeout: Duration::from_secs(30),
            output_bytes: 256 * 1024,
        };
        assert_eq!(limits.cgroup_process_limit(), 3);
        assert_eq!(WorkerLimits { process_count: 64, ..limits }.cgroup_process_limit(), 66);
        let maximum = WorkerLimits { process_count: MAX_PROCESS_COUNT, ..limits };
        assert_eq!(maximum.cgroup_process_limit(), MAX_CGROUP_PROCESS_COUNT);
        assert!(
            WorkerLimits { process_count: MAX_PROCESS_COUNT + 1, ..limits }.validate().is_err()
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires verified Bubblewrap and delegated cgroup v2 controllers"]
    async fn bubblewrap_worker_enforces_workspace_and_cgroup_limits_and_reaps_descendants() {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

        let bwrap = VerifiedBubblewrap::discover_and_verify()
            .await
            .expect("host must provide verified Bubblewrap namespaces");
        let limits = WorkerLimits {
            memory_bytes: 128 * 1024 * 1024,
            process_count: 8,
            timeout: Duration::from_secs(30),
            output_bytes: 4096,
        }
        .validate()
        .expect("integration limits are valid");
        let cgroup = CgroupLease::create(limits).expect("delegated memory and pids cgroup");
        let cgroup_path = cgroup.path.clone();

        let host_temp =
            tempfile::Builder::new().tempfile_in("/tmp").expect("host-only marker under host /tmp");
        let marker_name = host_temp
            .path()
            .file_name()
            .and_then(|name| name.to_str())
            .expect("temporary file name is UTF-8");
        let host_workspace = tempfile::tempdir().expect("host workspace root");
        let workspace = host_workspace.path().join("workspace");
        std::fs::create_dir(&workspace).expect("create workspace");
        std::fs::write(workspace.join("visible.txt"), "workspace-visible")
            .expect("workspace marker");
        let outside = host_workspace.path().join("outside-secret.txt");
        std::fs::write(&outside, "outside-secret").expect("outside marker");
        std::os::unix::fs::symlink(&outside, workspace.join("escape"))
            .expect("workspace escape symlink");
        let workspace = workspace.canonicalize().expect("canonical workspace");
        let script = format!(
            r#"test ! -r /tmp/{marker_name} || exit 41
test "$(/usr/bin/cat /workspace/visible.txt)" = workspace-visible || exit 42
test ! -r /workspace/escape || exit 43
/usr/bin/touch /workspace/write-denied 2>/dev/null && exit 44
echo WORKSPACE_BOUND
/usr/bin/sleep 60 &
/usr/bin/sh -c 'i=0; while [ "$i" -lt 32 ]; do /usr/bin/sleep 60 & i=$((i + 1)); done; wait' &
wait"#
        );
        let mut args = [
            "--die-with-parent",
            "--new-session",
            "--unshare-all",
            "--clearenv",
            "--proc",
            "/proc",
            "--dev",
            "/dev",
            "--tmpfs",
            "/tmp",
        ]
        .into_iter()
        .map(std::ffi::OsString::from)
        .collect::<Vec<_>>();
        append_runtime_mounts(&mut args);
        args.extend(["--ro-bind".into(), workspace.as_os_str().to_owned(), "/workspace".into()]);
        args.extend(["--", "/usr/bin/sh", "-c", &script].into_iter().map(std::ffi::OsString::from));

        let mut worker = spawn_gated(
            SandboxCommand { program: bwrap.0.clone(), args, inherited_fds: Vec::new() },
            cgroup,
        )
        .await
        .expect("worker must enter its delegated cgroup before starting");
        assert_eq!(
            std::fs::read_to_string(cgroup_path.join("memory.max")).unwrap().trim(),
            limits.memory_bytes.to_string()
        );
        assert_eq!(
            std::fs::read_to_string(cgroup_path.join("pids.max")).unwrap().trim(),
            limits.cgroup_process_limit().to_string()
        );

        let stdout = worker.take_stdout().expect("worker stdout pipe");
        let mut stdout = BufReader::new(stdout);
        let mut boundary_result = String::new();
        tokio::time::timeout(Duration::from_secs(5), stdout.read_line(&mut boundary_result))
            .await
            .expect("worker boundary check deadline")
            .expect("read worker boundary result");
        assert_eq!(boundary_result.trim(), "WORKSPACE_BOUND");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let (sleepers, denied_processes) = loop {
            let process_ids = std::fs::read_to_string(cgroup_path.join("cgroup.procs"))
                .expect("read worker cgroup membership")
                .lines()
                .map(str::to_owned)
                .collect::<Vec<_>>();
            if process_ids.is_empty() {
                let status = worker.child.try_wait();
                let mut stderr = String::new();
                if let Some(mut reader) = worker.take_stderr() {
                    let _ = reader.read_to_string(&mut stderr).await;
                }
                panic!(
                    "worker cgroup is empty; events: {}; launcher status: {status:?}; stderr: {stderr}",
                    std::fs::read_to_string(cgroup_path.join("cgroup.events")).unwrap_or_default(),
                );
            }
            assert!(process_ids.len() <= limits.cgroup_process_limit() as usize);

            let sleepers = process_ids
                .iter()
                .filter(|pid| {
                    std::fs::read_to_string(format!("/proc/{pid}/comm"))
                        .is_ok_and(|name| name.trim() == "sleep")
                })
                .cloned()
                .collect::<Vec<_>>();
            let denied_processes = std::fs::read_to_string(cgroup_path.join("pids.events"))
                .expect("read PID-limit events")
                .lines()
                .find_map(|line| {
                    let (event, count) = line.split_once(' ')?;
                    if event == "max" { count.parse::<u64>().ok() } else { None }
                })
                .unwrap_or_default();
            if !sleepers.is_empty() && denied_processes > 0 {
                break (sleepers, denied_processes);
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "workers must hit the PID ceiling after starting descendants"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert!(denied_processes > 0, "pids.max must reject excess descendants");

        drop(stdout);
        worker.terminate_and_reap().await.expect("termination must empty and remove the cgroup");
        assert!(!cgroup_path.exists(), "the empty worker cgroup must be removed");
        assert!(!workspace.join("write-denied").exists(), "read-only workspace was modified");
        assert_eq!(
            std::fs::read_to_string(&outside).expect("outside marker remains available"),
            "outside-secret"
        );

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        for sleeper in &sleepers {
            while std::path::Path::new("/proc").join(sleeper).exists()
                && tokio::time::Instant::now() < deadline
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(
                !std::path::Path::new("/proc").join(sleeper).exists(),
                "sandbox descendants must not survive lease cleanup"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires verified Bubblewrap and delegated cgroup v2 controllers"]
    async fn bubblewrap_worker_is_killed_when_memory_limit_is_exceeded() {
        let bwrap = VerifiedBubblewrap::discover_and_verify()
            .await
            .expect("host must provide verified Bubblewrap namespaces");
        let limits = WorkerLimits {
            memory_bytes: 128 * 1024 * 1024,
            process_count: 8,
            timeout: Duration::from_secs(30),
            output_bytes: 4096,
        }
        .validate()
        .expect("integration limits are valid");
        let cgroup = CgroupLease::create(limits).expect("delegated memory and pids cgroup");
        let cgroup_path = cgroup.path.clone();
        let mut args = [
            "--die-with-parent",
            "--new-session",
            "--unshare-all",
            "--clearenv",
            "--proc",
            "/proc",
            "--dev",
            "/dev",
            "--tmpfs",
            "/tmp",
        ]
        .into_iter()
        .map(std::ffi::OsString::from)
        .collect::<Vec<_>>();
        append_runtime_mounts(&mut args);
        args.extend(
            ["--", "/usr/bin/dd", "if=/dev/zero", "of=/tmp/memory-pressure", "bs=1M", "count=256"]
                .into_iter()
                .map(std::ffi::OsString::from),
        );
        let mut worker = spawn_gated(
            SandboxCommand { program: bwrap.0.clone(), args, inherited_fds: Vec::new() },
            cgroup,
        )
        .await
        .expect("worker must enter its delegated cgroup before starting");

        assert_eq!(
            std::fs::read_to_string(cgroup_path.join("memory.max")).unwrap().trim(),
            limits.memory_bytes.to_string()
        );
        let status = tokio::time::timeout(Duration::from_secs(10), worker.child.wait())
            .await
            .expect("memory pressure must resolve within the test deadline")
            .expect("wait for the OOM-killed worker");
        let oom_kills = std::fs::read_to_string(cgroup_path.join("memory.events"))
            .expect("read memory-limit events")
            .lines()
            .find_map(|line| {
                let (event, count) = line.split_once(' ')?;
                if event == "oom_kill" { count.parse::<u64>().ok() } else { None }
            })
            .unwrap_or_default();
        worker.terminate_and_reap().await.expect("OOM cleanup must empty and remove the cgroup");

        assert!(!status.success(), "memory pressure must terminate the worker cgroup");
        assert!(oom_kills > 0, "the kernel must record an OOM kill for the worker cgroup");
        assert!(!cgroup_path.exists(), "the empty worker cgroup must be removed");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires delegated cgroup v2 memory and pids controllers"]
    async fn orphaned_worker_cgroup_is_killed_after_owner_death() {
        use std::process::{Child, Command, Stdio};

        struct ChildGuard(Option<Child>);

        impl ChildGuard {
            fn child(&mut self) -> &mut Child {
                self.0.as_mut().expect("child remains owned until it exits")
            }

            fn kill_and_wait(&mut self) {
                if let Some(mut child) = self.0.take() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }

        impl Drop for ChildGuard {
            fn drop(&mut self) {
                self.kill_and_wait();
            }
        }

        struct CgroupGuard {
            root: PathBuf,
            worker: PathBuf,
            recovery_record: PathBuf,
            armed: bool,
        }

        impl Drop for CgroupGuard {
            fn drop(&mut self) {
                if !self.armed {
                    return;
                }
                let _ = write_cgroup_value(&self.root.join("cgroup.kill"), "1");
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                while !cgroup_is_empty(&self.root).unwrap_or(false)
                    && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                if cgroup_is_empty(&self.root).unwrap_or(false)
                    && remove_cgroup_tree(&self.root, &self.worker).is_ok()
                {
                    let _ = std::fs::remove_file(&self.recovery_record);
                }
            }
        }

        let state_dir = tempfile::tempdir().expect("isolated state directory");
        let ready_path = state_dir.path().join("orphaned-worker-ready");
        let executable = std::env::current_exe().expect("test executable");
        let child = Command::new(executable)
            .args([
                "--ignored",
                "--exact",
                "worker_sandbox::tests::orphaned_cgroup_owner_child",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("PICOGENT_STATE", state_dir.path())
            .env("PICOGENT_ORPHAN_CGROUP_CHILD", "1")
            .env("PICOGENT_ORPHAN_CGROUP_READY", &ready_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start isolated daemon-owner process");
        let mut child = ChildGuard(Some(child));

        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let readiness = loop {
            if let Some(status) = child.child().try_wait().expect("poll child process") {
                break Err(format!("cgroup owner exited before readiness: {status}"));
            }
            match std::fs::read_to_string(&ready_path) {
                Ok(ready) => break Ok(ready),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => break Err(format!("cannot read worker readiness record: {error}")),
            }
            if tokio::time::Instant::now() >= deadline {
                break Err("cgroup owner did not publish readiness before the deadline".into());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        let ready = match readiness {
            Ok(ready) => ready,
            Err(error) => {
                child.kill_and_wait();
                let recovery = recover_orphaned_worker_cgroups_for_state_dir(state_dir.path())
                    .await
                    .map_err(|cleanup| format!("; recovery failed: {cleanup}"));
                panic!("{error}{}", recovery.err().unwrap_or_default());
            }
        };
        let worker_cgroup = PathBuf::from(ready.trim());
        let root_name = worker_cgroup
            .file_name()
            .expect("child publishes a cgroup directory name")
            .to_string_lossy();
        let cgroup_record_dir = state_dir.path().join("runtime/worker-cgroups");
        let mut cgroup_guard = CgroupGuard {
            root: worker_cgroup.clone(),
            worker: worker_cgroup.join("worker"),
            recovery_record: cgroup_record_dir.join(format!("{root_name}.record")),
            armed: true,
        };
        assert!(worker_cgroup.is_absolute(), "child publishes an absolute cgroup path");
        let worker_pid = std::fs::read_to_string(state_dir.path().join("orphaned-worker-pid"))
            .expect("worker PID record")
            .trim()
            .parse::<u32>()
            .expect("worker PID is numeric");
        assert!(
            Path::new("/proc").join(worker_pid.to_string()).exists(),
            "worker is alive before daemon-owner death"
        );

        child.kill_and_wait();
        assert!(
            Path::new("/proc").join(worker_pid.to_string()).exists(),
            "worker must outlive its daemon owner before recovery"
        );
        assert_eq!(
            std::fs::read_dir(state_dir.path().join("runtime/worker-cgroups"))
                .expect("worker recovery directory")
                .count(),
            1,
            "abrupt owner death must leave its durable cgroup recovery record"
        );

        let recovered = recover_orphaned_worker_cgroups_for_state_dir(state_dir.path())
            .await
            .expect("daemon startup recovers the orphaned worker");
        cgroup_guard.armed = false;
        assert_eq!(recovered, 1);
        assert!(!worker_cgroup.exists(), "recovery removes the empty cgroup subtree");
        assert_eq!(
            std::fs::read_dir(state_dir.path().join("runtime/worker-cgroups"))
                .expect("worker recovery directory")
                .count(),
            0,
            "successful recovery removes the durable record"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "launched as a child by orphaned_worker_cgroup_is_killed_after_owner_death"]
    fn orphaned_cgroup_owner_child() {
        if std::env::var_os("PICOGENT_ORPHAN_CGROUP_CHILD").as_deref()
            != Some(std::ffi::OsStr::new("1"))
        {
            return;
        }

        struct WorkerProcess(Option<std::process::Child>);

        impl WorkerProcess {
            fn id(&self) -> u32 {
                self.0.as_ref().expect("worker remains owned").id()
            }

            fn kill_and_wait(&mut self) {
                if let Some(mut worker) = self.0.take() {
                    let _ = worker.kill();
                    let _ = worker.wait();
                }
            }
        }

        impl Drop for WorkerProcess {
            fn drop(&mut self) {
                self.kill_and_wait();
            }
        }

        let limits = WorkerLimits {
            memory_bytes: 64 * 1024 * 1024,
            process_count: 1,
            timeout: Duration::from_secs(30),
            output_bytes: 4096,
        }
        .validate()
        .expect("child limits are valid");
        let cgroup = CgroupLease::create(limits).expect("create orphan recovery cgroup");
        let root = cgroup.root.clone();
        let state_dir = crate::paths::state_dir();
        let worker = std::process::Command::new("/usr/bin/sleep")
            .arg("600")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("start orphan worker");
        let mut worker = WorkerProcess(Some(worker));
        let worker_pid = worker.id();
        if let Err(error) = cgroup.attach_gated_pid(worker_pid) {
            worker.kill_and_wait();
            panic!("attach worker to recovery cgroup: {error}");
        }
        std::fs::write(state_dir.join("orphaned-worker-pid"), worker_pid.to_string())
            .expect("publish worker PID");
        let ready_path = std::env::var_os("PICOGENT_ORPHAN_CGROUP_READY")
            .map(PathBuf::from)
            .expect("parent provides readiness path");
        std::fs::write(ready_path, root.display().to_string()).expect("publish cgroup readiness");

        loop {
            std::thread::sleep(Duration::from_secs(60));
        }
    }

    #[test]
    fn cgroup_mount_parser_supports_delegated_mount_roots_and_escaped_paths() {
        let mountinfo = "29 23 0:26 /user.slice/user-1000.slice /sys/fs/cgroup/user.slice/user-1000.slice rw,nosuid,nodev - cgroup2 cgroup rw";
        let (root, mount) = find_cgroup2_mount(mountinfo).expect("cgroup2 mount");
        assert_eq!(root, PathBuf::from("/user.slice/user-1000.slice"));
        assert_eq!(mount, PathBuf::from("/sys/fs/cgroup/user.slice/user-1000.slice"));

        let escaped = "29 23 0:26 / /sys/fs/cgroup/user\\040slice rw - cgroup2 cgroup rw";
        let (_, mount) = find_cgroup2_mount(escaped).expect("escaped mount path");
        assert_eq!(mount, PathBuf::from("/sys/fs/cgroup/user slice"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn worker_cgroup_recovery_records_reject_path_traversal_and_bad_names() {
        assert!(path_from_record(b"/sys/fs/cgroup/user/picogent-run-a1-42-1").is_ok());
        assert!(path_from_record(b"/sys/fs/cgroup/../system.slice/victim").is_err());
        assert!(path_from_record(b"relative/picogent-run-a1-42-1").is_err());
        assert!(path_from_record(b"/sys/fs/cgroup/victim\n").is_err());
        assert!(path_from_record(&vec![b'a'; 4097]).is_err());

        assert!(valid_worker_cgroup_suffix("42-1"));
        assert!(!valid_worker_cgroup_suffix("42-1-extra"));
        assert!(!valid_worker_cgroup_suffix("42-x"));
    }

    #[test]
    fn worker_cgroup_recovery_path_must_be_an_exact_delegated_child() {
        let directory = tempfile::tempdir().expect("temporary cgroup mount");
        let delegated = directory.path().join("delegated");
        let other = directory.path().join("other");
        std::fs::create_dir(&delegated).expect("delegated directory");
        std::fs::create_dir(&other).expect("other directory");
        let delegated = delegated.canonicalize().expect("canonical delegated directory");
        let allowed = delegated.clone();
        let name = "picogent-run-scope-42-1";
        let root = delegated.join(name);
        std::fs::create_dir(&root).expect("recorded cgroup");

        assert_eq!(
            validate_recorded_cgroup_root(&root, name, std::slice::from_ref(&allowed))
                .expect("valid recorded cgroup"),
            Some(root.canonicalize().expect("canonical recorded cgroup"))
        );
        assert!(
            validate_recorded_cgroup_root(
                &root,
                "picogent-run-scope-43-1",
                std::slice::from_ref(&allowed)
            )
            .is_err()
        );

        let other = other.canonicalize().expect("canonical other directory");
        let outside_root = other.join(name);
        std::fs::create_dir(&outside_root).expect("outside cgroup");
        assert!(
            validate_recorded_cgroup_root(&outside_root, name, std::slice::from_ref(&allowed))
                .is_err()
        );

        #[cfg(unix)]
        {
            let alias = delegated.join("picogent-run-scope-44-1");
            std::os::unix::fs::symlink(&root, &alias).expect("cgroup alias");
            assert!(
                validate_recorded_cgroup_root(
                    &alias,
                    "picogent-run-scope-44-1",
                    std::slice::from_ref(&allowed)
                )
                .is_err()
            );
        }

        let absent = delegated.join("picogent-run-scope-45-1");
        assert_eq!(
            validate_recorded_cgroup_root(&absent, "picogent-run-scope-45-1", &[allowed])
                .expect("missing cgroup is stale"),
            None
        );
    }

    #[test]
    fn worker_cgroup_recovery_record_bytes_are_bounded_and_unambiguous() {
        assert!(validate_worker_cgroup_record_bytes(b"/sys/fs/cgroup/worker").is_ok());
        assert!(validate_worker_cgroup_record_bytes(b"").is_err());
        assert!(validate_worker_cgroup_record_bytes(&vec![b'a'; 4097]).is_err());
        assert!(validate_worker_cgroup_record_bytes(b"/sys/fs/cgroup\0/worker").is_err());
        assert!(validate_worker_cgroup_record_bytes(b"/sys/fs/cgroup\n/worker").is_err());
    }

    #[test]
    fn workspace_grant_resolves_a_real_directory_and_rejects_none() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        assert!(
            WorkspaceGrant::from_admitted_path(
                directory.path(),
                WorkspaceAccess::ReadOnly,
                &[],
                &[],
            )
            .is_ok()
        );
        assert!(
            WorkspaceGrant::from_admitted_path(directory.path(), WorkspaceAccess::None, &[], &[],)
                .expect("no-workspace capability")
                .root
                .is_none()
        );
    }

    #[test]
    fn formatter_scratch_contains_workspace_inputs_but_masks_secrets_and_symlinks() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        let source_dir = directory.path().join("src");
        std::fs::create_dir(&source_dir).expect("source directory");
        let target = source_dir.join("main.rs");
        let config = directory.path().join("rustfmt.toml");
        std::fs::write(&target, "fn main(){}\n").expect("target file");
        std::fs::write(&config, "edition = \"2024\"\n").expect("formatter config");
        std::fs::write(directory.path().join(".env"), "secret=value").expect("secret file");
        std::fs::write(directory.path().join("notes.txt"), "not admitted").expect("other file");
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            directory.path().join(".env"),
            directory.path().join("secret-link"),
        )
        .expect("secret symlink");

        let (grant, relative, bom, _) =
            WorkspaceGrant::formatter_scratch(directory.path(), &target, &[])
                .expect("formatter scratch workspace");
        let scratch = grant.root.as_deref().expect("scratch root");
        assert_eq!(grant.access, WorkspaceAccess::TargetWrite);
        assert!(!bom);
        assert_ne!(scratch, directory.path());
        assert_eq!(relative, PathBuf::from("src/main.rs"));
        assert_eq!(std::fs::read_to_string(scratch.join(&relative)).unwrap(), "fn main(){}\n");
        assert_eq!(
            std::fs::read_to_string(scratch.join("rustfmt.toml")).unwrap(),
            "edition = \"2024\"\n"
        );
        assert!(!scratch.join(".env").exists());
        assert!(!scratch.join("secret-link").exists());
        assert_eq!(std::fs::read_to_string(scratch.join("notes.txt")).unwrap(), "not admitted");

        std::fs::write(scratch.join(&relative), "fn main() {}\n").expect("change scratch copy");
        assert_eq!(std::fs::read_to_string(target).unwrap(), "fn main(){}\n");
    }

    #[test]
    fn workspace_grant_masks_secret_files_and_allows_only_exact_approved_reads() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        let env = directory.path().join(".env");
        std::fs::write(&env, "token=secret").expect("secret file");
        let ssh = directory.path().join(".ssh");
        std::fs::create_dir(&ssh).expect("private key directory");
        std::fs::write(ssh.join("id_ed25519"), "private key").expect("private key");
        let gpg = directory.path().join(".gnupg/private-keys-v1.d");
        std::fs::create_dir_all(&gpg).expect("GnuPG private key directory");
        std::fs::write(gpg.join("key"), "private key").expect("GnuPG private key");
        let azure = directory.path().join(".azure");
        std::fs::create_dir(&azure).expect("Azure credential directory");
        std::fs::write(azure.join("accessTokens.json"), "access token")
            .expect("Azure access token cache");
        let aws_sso = directory.path().join(".aws/sso/cache");
        std::fs::create_dir_all(&aws_sso).expect("AWS SSO cache directory");
        std::fs::write(aws_sso.join("token.json"), "refresh token").expect("AWS SSO token cache");
        std::fs::write(directory.path().join("notes.txt"), "ordinary file").expect("ordinary file");

        let grant = WorkspaceGrant::from_admitted_path(
            directory.path(),
            WorkspaceAccess::ReadOnly,
            &[],
            &[PathBuf::from(".env")],
        )
        .expect("exact sensitive read grant");
        let masked = grant
            .sensitive_files
            .iter()
            .map(|mount| mount.path.as_path())
            .collect::<std::collections::HashSet<_>>();
        assert!(masked.contains(Path::new("/workspace/.ssh/id_ed25519")));
        assert!(masked.contains(Path::new("/workspace/.gnupg/private-keys-v1.d/key")));
        assert!(masked.contains(Path::new("/workspace/.azure/accessTokens.json")));
        assert!(masked.contains(Path::new("/workspace/.aws/sso/cache/token.json")));
        assert!(masked.contains(Path::new("/workspace/.env")));
        assert_eq!(grant.approved_sensitive_paths, [PathBuf::from(".env")]);
        let container_plan = grant.container_plan().expect("container workspace plan");
        assert!(!container_plan.writable);
        assert!(container_plan.secret_masks.contains(&PathBuf::from("/workspace/.ssh/id_ed25519")));
        assert!(!container_plan.secret_masks.contains(&PathBuf::from("/workspace/.env")));
        assert!(
            container_plan
                .secret_masks
                .contains(&PathBuf::from("/workspace/.gnupg/private-keys-v1.d/key"))
        );
        assert!(
            container_plan
                .secret_masks
                .contains(&PathBuf::from("/workspace/.azure/accessTokens.json"))
        );
        assert!(
            container_plan
                .secret_masks
                .contains(&PathBuf::from("/workspace/.aws/sso/cache/token.json"))
        );

        let writable_plan = WorkspaceGrant::from_admitted_path(
            directory.path(),
            WorkspaceAccess::ReadWrite,
            &[],
            &[],
        )
        .expect("writable workspace grant")
        .container_plan()
        .expect("writable container workspace plan");
        assert!(writable_plan.writable);

        assert!(
            WorkspaceGrant::from_admitted_path(
                directory.path(),
                WorkspaceAccess::ReadOnly,
                &[],
                &[PathBuf::from("notes.txt")],
            )
            .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn secret_symlink_approval_resolves_to_only_its_target() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().expect("temporary workspace");
        let target = directory.path().join("settings.txt");
        std::fs::write(&target, "token=secret").expect("secret target");
        symlink("settings.txt", directory.path().join(".env")).expect("secret-named symlink");

        let grant = WorkspaceGrant::from_admitted_path(
            directory.path(),
            WorkspaceAccess::ReadOnly,
            &[],
            &[PathBuf::from(".env")],
        )
        .expect("symlink read approval");

        assert_eq!(grant.approved_sensitive_paths, [PathBuf::from("settings.txt")]);
        assert_eq!(
            grant.sensitive_files.iter().map(|mount| mount.path.as_path()).collect::<Vec<_>>(),
            [Path::new("/workspace/settings.txt")]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn approved_external_directories_keep_secret_files_and_aliases_masked() {
        let directory = tempfile::tempdir().expect("temporary root");
        let workspace = directory.path().join("workspace");
        let external = directory.path().join("external");
        std::fs::create_dir(&workspace).expect("workspace directory");
        std::fs::create_dir(&external).expect("external directory");
        let secret = external.join(".env");
        std::fs::write(&secret, "token=secret").expect("secret file");
        std::fs::hard_link(&secret, workspace.join("public-alias")).expect("workspace hard link");

        let grant = WorkspaceGrant::from_admitted_path(
            &workspace,
            WorkspaceAccess::ReadWrite,
            &[ApprovedExternalPath {
                host_path: external,
                tool_path: PathBuf::from("/workspace/approved-link"),
            }],
            &[],
        )
        .expect("explicit external directory grant");
        let masked = grant
            .sensitive_files
            .iter()
            .map(|mount| mount.path.as_path())
            .collect::<std::collections::HashSet<_>>();
        assert!(masked.contains(Path::new("/workspace/approved-link/.env")));
        assert!(masked.contains(Path::new("/workspace/public-alias")));
    }

    #[test]
    fn external_mount_paths_must_be_normalized_and_avoid_reserved_mounts() {
        assert_eq!(
            validated_external_mount_path(Path::new("/workspace/.external/file.txt"))
                .expect("workspace alias is available"),
            PathBuf::from("/workspace/.external/file.txt")
        );
        for invalid in [
            Path::new("/"),
            Path::new("workspace/file.txt"),
            Path::new("/workspace/../../etc/passwd"),
            Path::new("/tmp/worker-file"),
            Path::new(crate::worker_broker::WORKER_BROKER_SOCKET),
        ] {
            assert!(
                validated_external_mount_path(invalid).is_err(),
                "accepted {}",
                invalid.display()
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn workspace_origin_mounts_reject_reserved_and_ambiguous_destinations() {
        for path in [
            Path::new("relative/workspace"),
            Path::new("/"),
            Path::new("/tmp"),
            Path::new("/workspace"),
            Path::new("/workspace/nested"),
            Path::new("/usr/local/project"),
            Path::new("/home/user/../other"),
        ] {
            assert!(validate_workspace_origin_mount(path).is_err(), "accepted {path:?}");
        }
        for path in [Path::new("/home/user/project"), Path::new("/tmp/project")] {
            assert!(validate_workspace_origin_mount(path).is_ok(), "rejected {path:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn command_plan_has_fixed_runtime_and_no_ambient_network_or_environment() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().expect("temporary root");
        let worker_path = directory.path().join("picogent-worker");
        std::fs::write(&worker_path, b"worker").expect("worker file");
        let worker = VerifiedWorker::for_test(&worker_path).expect("verified worker");
        let workspace = directory.path().join("workspace");
        std::fs::create_dir(&workspace).expect("workspace directory");
        std::fs::write(workspace.join(".env"), "approved secret").expect("secret file");
        std::fs::create_dir(workspace.join(".ssh")).expect("private key directory");
        std::fs::write(workspace.join(".ssh/id_ed25519"), "private key").expect("private key file");
        let socket = directory.path().join("broker.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).expect("broker socket");
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))
            .expect("private socket mode");
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700))
            .expect("private socket directory");
        let grant = WorkspaceGrant::from_admitted_path(
            &workspace,
            WorkspaceAccess::ReadOnly,
            &[],
            &[PathBuf::from(".env")],
        )
        .expect("workspace grant");

        let plan = bubblewrap_arguments(
            &VerifiedBubblewrap(directory.path().join("bwrap")),
            &worker,
            &grant,
            &BrokerSocket(socket.clone()),
        )
        .expect("fixed command plan");
        let args = plan.args;
        let args = args.iter().map(|arg| arg.to_string_lossy().into_owned()).collect::<Vec<_>>();

        assert!(args.iter().any(|arg| arg == "--unshare-all"));
        assert!(args.iter().any(|arg| arg == "--clearenv"));
        assert!(!args.iter().any(|arg| arg == "--share-net"));
        assert!(args.windows(3).any(|triple| triple == ["--ro-bind", "/usr", "/usr"]));
        assert!(
            args.windows(3).any(|triple| triple[0] == "--ro-bind" && triple[2] == "/workspace")
        );
        assert!(args.windows(3).any(|triple| {
            triple == ["--ro-bind", workspace.to_str().unwrap(), workspace.to_str().unwrap()]
        }));
        assert!(
            args.windows(3).any(|triple| {
                triple == ["--ro-bind", "/dev/null", "/workspace/.ssh/id_ed25519"]
            })
        );
        assert!(args.windows(3).any(|triple| {
            triple
                == ["--ro-bind", "/dev/null", workspace.join(".ssh/id_ed25519").to_str().unwrap()]
        }));
        assert!(
            !args
                .windows(3)
                .any(|triple| { triple == ["--ro-bind", "/dev/null", "/workspace/.env"] })
        );
        assert!(
            !args
                .windows(3)
                .any(|triple| triple == ["--bind", workspace.to_str().unwrap(), "/workspace"]),
            "a read-only capability must never create a writable workspace bind"
        );
        assert!(
            args.ends_with(&[linux_runtime::WORKER_EXECUTABLE.to_owned(), "__worker".to_owned()])
        );

        let job_plan = bubblewrap_shell_job_arguments(
            &VerifiedBubblewrap(directory.path().join("bwrap")),
            &worker,
            &grant,
            &BrokerSocket(socket),
        )
        .expect("fixed shell-job command plan");
        let job_args =
            job_plan.args.iter().map(|arg| arg.to_string_lossy().into_owned()).collect::<Vec<_>>();
        assert!(
            job_args.ends_with(&[
                linux_runtime::WORKER_EXECUTABLE.to_owned(),
                "__shell_job".to_owned()
            ])
        );

        #[cfg(target_os = "linux")]
        {
            let git_path = directory.path().join("git");
            std::fs::write(&git_path, b"git").expect("Git executable");
            std::fs::set_permissions(&git_path, std::fs::Permissions::from_mode(0o700))
                .expect("Git executable mode");
            let git_path = git_path.canonicalize().expect("canonical Git executable");
            let checkpoint_grant = WorkspaceGrant::from_admitted_path_with_executables(
                &workspace,
                WorkspaceAccess::ReadWrite,
                &[],
                &[],
                &[git_path],
            )
            .expect("checkpoint workspace grant");
            let checkpoint_plan = bubblewrap_checkpoint_arguments(
                &VerifiedBubblewrap(directory.path().join("bwrap")),
                &worker,
                &checkpoint_grant,
            )
            .expect("network-isolated checkpoint command plan");
            let checkpoint_args = checkpoint_plan
                .args
                .iter()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect::<Vec<_>>();

            assert!(checkpoint_args.iter().any(|arg| arg == "--unshare-all"));
            assert!(
                checkpoint_args.windows(3).any(|triple| {
                    triple == ["--bind", workspace.to_str().unwrap(), "/workspace"]
                })
            );
            assert!(checkpoint_args.windows(3).any(|triple| {
                triple == ["--bind", workspace.to_str().unwrap(), workspace.to_str().unwrap()]
            }));
            assert!(
                !checkpoint_args
                    .iter()
                    .any(|arg| { arg == crate::worker_broker::WORKER_BROKER_SOCKET })
            );
            assert!(checkpoint_args.ends_with(&[
                linux_runtime::WORKER_EXECUTABLE.to_owned(),
                "__checkpoint_worker".to_owned(),
            ]));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn external_approval_mounts_only_the_pinned_target() {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().expect("temporary root");
        let workspace = directory.path().join("workspace");
        std::fs::create_dir(&workspace).expect("workspace directory");
        let outside = directory.path().join("outside");
        std::fs::create_dir(&outside).expect("external directory");
        let secret = outside.join("approved.txt");
        std::fs::write(&secret, "approved").expect("approved file");
        let sibling = outside.join("sibling.txt");
        std::fs::write(&sibling, "not approved").expect("unapproved sibling");

        let executable = std::env::current_exe()
            .expect("test executable path")
            .canonicalize()
            .expect("canonical test executable");
        let grant = WorkspaceGrant::from_admitted_path_with_executables(
            &workspace,
            WorkspaceAccess::ReadOnly,
            &[ApprovedExternalPath {
                host_path: secret.clone(),
                tool_path: Path::new("/workspace/.external/approved.txt").to_path_buf(),
            }],
            &[],
            std::slice::from_ref(&executable),
        )
        .expect("exact external file grant");
        let broker_dir = directory.path().join("broker");
        std::fs::create_dir(&broker_dir).expect("broker directory");
        std::fs::set_permissions(&broker_dir, std::fs::Permissions::from_mode(0o700))
            .expect("private broker directory");
        let socket = broker_dir.join("broker.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).expect("broker socket");
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))
            .expect("private broker socket");
        let worker_path = directory.path().join("worker");
        std::fs::write(&worker_path, b"worker").expect("worker binary");
        let worker = VerifiedWorker::for_test(&worker_path).expect("verified test worker");

        let plan = bubblewrap_arguments(
            &VerifiedBubblewrap(directory.path().join("bwrap")),
            &worker,
            &grant,
            &BrokerSocket(socket),
        )
        .expect("pinned bind plan");
        let args =
            plan.args.iter().map(|arg| arg.to_string_lossy().into_owned()).collect::<Vec<_>>();
        let fd = grant.external_files[0].source.as_raw_fd().to_string();
        assert!(args.windows(3).any(|triple| {
            triple == ["--ro-bind-fd", fd.as_str(), "/workspace/.external/approved.txt"]
        }));
        assert!(args.windows(3).any(|triple| {
            triple
                == [
                    "--ro-bind-fd",
                    fd.as_str(),
                    workspace.join(".external/approved.txt").to_str().unwrap(),
                ]
        }));
        assert!(
            args.windows(3).any(|triple| {
                triple == ["--ro-bind-fd", fd.as_str(), secret.to_str().unwrap()]
            })
        );
        let executable_fd = grant.executable_files[0].source.as_raw_fd().to_string();
        assert!(args.windows(3).any(|triple| {
            triple == ["--ro-bind-fd", executable_fd.as_str(), "/run/agent/executables/0"]
        }));
        assert!(plan.inherited_fds.contains(&grant.external_files[0].source.as_raw_fd()));
        assert!(plan.inherited_fds.contains(&grant.executable_files[0].source.as_raw_fd()));
        assert!(!args.iter().any(|arg| arg == sibling.to_str().unwrap()));
        assert!(args.iter().any(|arg| arg == "--dir"));
        assert!(!args.windows(3).any(|triple| {
            matches!(triple[0].as_str(), "--bind" | "--ro-bind")
                && triple[1] == outside.to_str().unwrap()
        }));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linked_worktree_approval_mounts_only_the_pinned_common_directory() {
        use std::os::fd::AsRawFd;

        let directory = tempfile::Builder::new()
            .prefix("picogent-checkpoint-test-")
            .tempdir_in("/var/tmp")
            .expect("temporary root outside the reserved /tmp mount");
        let workspace = directory.path().join("worktree");
        let common = directory.path().join("main-repo").join(".git");
        std::fs::create_dir_all(&workspace).expect("workspace directory");
        std::fs::create_dir_all(&common).expect("Git common directory");
        let git = directory.path().join("git");
        std::fs::write(&git, b"git").expect("Git executable");
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o700))
            .expect("executable Git fixture");
        let git = git.canonicalize().expect("canonical Git executable");
        let grant = WorkspaceGrant::from_admitted_path_with_executables(
            &workspace,
            WorkspaceAccess::ReadWrite,
            &[],
            &[],
            &[git],
        )
        .expect("workspace grant")
        .with_checkpoint_git_dir(Some(&common))
        .expect("explicit external Git directory grant");
        let worker_file = directory.path().join("worker");
        std::fs::write(&worker_file, b"worker").expect("worker image");
        let worker = VerifiedWorker::for_test(&worker_file).expect("verified worker");
        let plan = bubblewrap_checkpoint_arguments(
            &VerifiedBubblewrap(directory.path().join("bwrap")),
            &worker,
            &grant,
        )
        .expect("checkpoint sandbox plan");
        let args =
            plan.args.iter().map(|arg| arg.to_string_lossy().into_owned()).collect::<Vec<_>>();
        let fd = grant.external_files[0].source.as_raw_fd().to_string();
        assert!(
            args.windows(3)
                .any(|triple| { triple == ["--bind-fd", fd.as_str(), common.to_str().unwrap()] })
        );
        assert!(plan.inherited_fds.contains(&grant.external_files[0].source.as_raw_fd()));
    }
}
