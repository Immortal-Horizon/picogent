//! Portable workspace grants, execution routing, and worker resource limits.
//!
//! Linux Bubblewrap and cgroup v2 launch primitives are isolated in
//! [`linux_backend`]. Workspace grants and policy helpers are consumed by all
//! platform adapters.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use neurust::tool::worker::WorkspaceAccess;
use neurust::tool::{
    ApprovedExternalPath, Tool, ToolContext, ToolExecutionCapabilities,
    worker::HardlinkWriteApproval,
};
#[cfg(target_os = "linux")]
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Mount layout selected by Picogent's Linux Bubblewrap backend.
mod linux_runtime {
    pub const DIRECTORY: &str = "/run/agent";
    pub const WORKER_EXECUTABLE: &str = "/run/agent/worker";
    pub const EXECUTABLES_DIRECTORY: &str = "/run/agent/executables";
}

const MIN_MEMORY_BYTES: u64 = 16 * 1024 * 1024;
const MAX_MEMORY_BYTES: u64 = 16 * 1024 * 1024 * 1024;
const MAX_PROCESS_COUNT: u32 = 256;
const MAX_CGROUP_PROCESS_COUNT: u32 = MAX_PROCESS_COUNT + BUBBLEWRAP_PROCESS_OVERHEAD;
// The outer Bubblewrap monitor and the PID-namespace init process share the
// worker cgroup with the tool tree. Keep those fixed launcher processes outside
// the user-selected worker process budget.
const BUBBLEWRAP_PROCESS_OVERHEAD: u32 = 2;
/// Host-installed limits for one call, already selected from the session or
/// scheduled-task policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WorkerLimits {
    pub memory_bytes: u64,
    pub process_count: u32,
    pub timeout: Duration,
    pub output_bytes: usize,
}

impl WorkerLimits {
    /// The cgroup limit includes Bubblewrap's monitor and PID-namespace init.
    /// `process_count` remains the budget for the worker process tree itself.
    pub fn cgroup_process_limit(self) -> u32 {
        self.process_count.saturating_add(BUBBLEWRAP_PROCESS_OVERHEAD)
    }

    pub fn validate(self) -> Result<Self, String> {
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
pub struct WorkspaceGrant {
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
pub struct ContainerWorkspacePlan {
    pub root: PathBuf,
    pub writable: bool,
    pub external_mounts: Vec<(PathBuf, PathBuf)>,
    pub secret_masks: Vec<PathBuf>,
}

/// Rescan every admitted write root before a worker starts and require the
/// exact file identities captured during permission admission.
pub fn verify_hardlink_write_snapshot(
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
pub fn first_workspace_hardlink(root: &Path) -> Result<Option<PathBuf>, String> {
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
pub fn workspace_hardlinks(root: &Path) -> Result<Vec<PathBuf>, String> {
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
    pub fn external_workspace_roots(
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
    pub fn external_workspace_roots(
        &self,
    ) -> Result<Vec<neurust::tool::worker::ExternalWorkspaceRoot>, String> {
        if self.external_files.is_empty() {
            Ok(Vec::new())
        } else {
            Err("external workspace roots require the verified Linux sandbox".to_owned())
        }
    }

    pub fn from_admitted_path(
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

    pub fn from_admitted_path_with_executables(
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
    pub fn formatter_scratch(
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

    pub fn container_plan(&self) -> Result<ContainerWorkspacePlan, String> {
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
    pub fn with_checkpoint_git_dir(mut self, git_dir: Option<&Path>) -> Result<Self, String> {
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
    pub fn with_checkpoint_git_dir(self, git_dir: Option<&Path>) -> Result<Self, String> {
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
pub fn admitted_worker_cwd(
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
pub enum ToolExecutionRoute {
    Worker,
    DaemonService,
    ContainerService,
    Reject,
}

pub fn execution_route(tool: &dyn Tool, input: &serde_json::Value) -> ToolExecutionRoute {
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

#[cfg(target_os = "linux")]
mod linux_backend;
#[cfg(target_os = "linux")]
pub use linux_backend::*;
