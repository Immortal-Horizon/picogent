//! Linux Bubblewrap and cgroup v2 sandbox primitives.

use neurust::tool::worker::{McpServerSpec, WorkspaceAccess};
use picogent_sandbox::worker_sandbox::*;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

#[cfg(test)]
const MAX_PROCESS_COUNT: u32 = 256;
#[cfg(test)]
const MAX_CGROUP_PROCESS_COUNT: u32 = MAX_PROCESS_COUNT + 2;
mod linux_runtime {
    pub const DIRECTORY: &str = "/run/agent";
    pub const WORKER_EXECUTABLE: &str = "/run/agent/worker";
}

fn protected_runtime_path(path: &Path) -> bool {
    ["/usr", "/bin", "/sbin", "/lib", "/lib64", "/etc", "/opt", "/proc", "/dev", "/run"]
        .iter()
        .any(|root| path.starts_with(root))
}

fn fixed_runtime_directory(path: &Path) -> bool {
    ["/etc", "/etc/ssl", "/opt", "/workspace", "/run", "/run/agent", "/tmp", "/proc", "/dev"]
        .iter()
        .any(|directory| path == Path::new(directory))
}

/// Validate a host workspace root before Bubblewrap exposes it in a worker.
pub fn validate_workspace_origin_mount(origin: &Path) -> Result<(), String> {
    const RESERVED: &[&str] = &[
        "/usr",
        "/bin",
        "/sbin",
        "/lib",
        "/lib64",
        "/etc",
        "/opt",
        "/proc",
        "/dev",
        "/run",
        "/tmp",
        "/workspace",
    ];
    if !origin.is_absolute()
        || origin.components().any(|component| {
            !matches!(component, std::path::Component::RootDir | std::path::Component::Normal(_))
        })
        || origin == Path::new("/")
        || RESERVED.iter().any(|reserved| {
            let reserved = Path::new(reserved);
            (reserved != Path::new("/tmp") && origin.starts_with(reserved))
                || reserved.starts_with(origin)
        })
    {
        return Err(format!(
            "workspace origin {} overlaps a reserved worker mount",
            origin.display()
        ));
    }
    Ok(())
}

pub fn cgroup_process_limit(limits: WorkerLimits) -> u32 {
    limits.process_count.saturating_add(2)
}

static NEXT_CGROUP: AtomicU64 = AtomicU64::new(1);

/// A verified daemon-created private Unix socket path for one execution.
pub struct BrokerSocket(PathBuf);

impl BrokerSocket {
    #[cfg(unix)]
    pub fn verify(path: &Path) -> Result<Self, String> {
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
    pub fn verify(_path: &Path) -> Result<Self, String> {
        Err("this worker broker transport is not available on this platform".to_owned())
    }
}

/// The running Picogent binary, canonicalized and checked before it is made
/// executable inside a worker namespace.
pub struct VerifiedWorker(PathBuf);

impl VerifiedWorker {
    pub fn current_executable() -> Result<Self, String> {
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
pub struct VerifiedBubblewrap(PathBuf);

/// Fixed, already validated command plan. Its fields cannot be populated by
/// the daemon request path or any code outside this module.
pub struct SandboxCommand {
    program: PathBuf,
    args: Vec<std::ffi::OsString>,
    environment: Vec<(std::ffi::OsString, std::ffi::OsString)>,
    working_directory: Option<PathBuf>,
    inherited_fds: Vec<std::os::fd::RawFd>,
    _pinned_files: PinnedWorkspaceFiles,
}

#[derive(Default)]
struct PinnedWorkspaceFiles {
    external: Vec<File>,
    executables: Vec<File>,
}

impl PinnedWorkspaceFiles {
    fn for_grant(workspace: &WorkspaceGrant) -> Result<Self, String> {
        let external = workspace
            .external_path_grants()
            .iter()
            .map(|grant| pin_path(grant.source_path(), false))
            .collect::<Result<Vec<_>, _>>()?;
        let executables = workspace
            .executable_grants()
            .iter()
            .map(|grant| pin_path(grant.path(), true))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self { external, executables })
    }

    fn raw_fds(&self) -> Vec<std::os::fd::RawFd> {
        use std::os::fd::AsRawFd;

        self.external.iter().chain(&self.executables).map(AsRawFd::as_raw_fd).collect()
    }
}

fn pin_path(path: &Path, executable: bool) -> Result<File, String> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};

    let before = std::fs::metadata(path)
        .map_err(|error| format!("cannot inspect sandbox grant {}: {error}", path.display()))?;
    if !before.is_file() && !before.is_dir() {
        return Err(format!("sandbox grant {} is not a regular file or directory", path.display()));
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open(path)
        .map_err(|error| format!("cannot pin sandbox grant {}: {error}", path.display()))?;
    let opened = file.metadata().map_err(|error| {
        format!("cannot inspect pinned sandbox grant {}: {error}", path.display())
    })?;
    if (opened.dev(), opened.ino()) != (before.dev(), before.ino()) {
        return Err(format!("sandbox grant {} changed while being pinned", path.display()));
    }
    if executable && (!opened.is_file() || opened.permissions().mode() & 0o111 == 0) {
        return Err(format!("approved executable {} is not executable", path.display()));
    }
    Ok(file)
}

#[cfg(target_os = "linux")]
impl VerifiedBubblewrap {
    pub async fn discover_and_verify() -> Result<Self, String> {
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
pub struct CgroupLease {
    root: PathBuf,
    path: PathBuf,
    recovery_record: PathBuf,
}

/// A launcher whose first instruction after `fork` waits for the daemon to
/// attach it to its cgroup. Dropping the handle kills the process and its
/// descendants; normal completion must call [`Self::wait_and_reap`].
#[cfg(target_os = "linux")]
pub struct GatedWorker {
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
pub fn append_cleanup_failure(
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
    pub fn abort(mut self) -> Result<(), String> {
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

    pub fn take_stdin(&mut self) -> Option<tokio::process::ChildStdin> {
        self.child.stdin.take()
    }

    pub fn take_stdout(&mut self) -> Option<tokio::process::ChildStdout> {
        self.child.stdout.take()
    }

    pub fn take_stderr(&mut self) -> Option<tokio::process::ChildStderr> {
        self.child.stderr.take()
    }

    pub async fn wait_and_reap(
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

    pub async fn terminate_and_reap(mut self) -> Result<(), String> {
        let _ = self.child.start_kill();
        let _ = self.child.wait().await;
        if let Some(cgroup) = self.cgroup.take() {
            cgroup.kill_and_remove().await?;
        }
        Ok(())
    }

    pub async fn wait_to_completion(mut self) -> Result<std::process::ExitStatus, String> {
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
pub async fn spawn_gated(
    command_plan: SandboxCommand,
    cgroup: CgroupLease,
) -> Result<GatedWorker, String> {
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;
    use tokio::process::Command;

    let inherited_fds = command_plan.inherited_fds;
    let environment = command_plan.environment;
    let working_directory = command_plan.working_directory;
    let mut command = Command::new("/bin/sh");
    let gate_script = "IFS= read -r gate_release || exit 125; [ \"$gate_release\" = go ] || exit 125; exec \"$@\"";
    command
        .arg("-c")
        .arg(gate_script)
        .arg("picogent-worker-gate")
        .arg(command_plan.program)
        .args(command_plan.args)
        .env_clear()
        .envs(environment)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(directory) = working_directory {
        command.current_dir(directory);
    }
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
    pub fn create(limits: WorkerLimits, state_dir: &Path) -> Result<Self, String> {
        let limits = limits.validate()?;
        let (root, recovery_record) = create_registered_delegated_run_root(state_dir)?;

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
            write_cgroup_value(&path.join("pids.max"), &cgroup_process_limit(limits).to_string())?;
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
    pub fn attach_gated_pid(&self, pid: u32) -> Result<(), String> {
        if pid == 0 {
            return Err("worker launcher PID must be nonzero".to_owned());
        }
        write_cgroup_value(&self.path.join("cgroup.procs"), &pid.to_string())
    }

    /// Kill every descendant and remove the cgroup after the kernel reports it
    /// empty. A caller must treat timeout as a failed cleanup and keep the
    /// execution fenced.
    pub async fn kill_and_remove(self) -> Result<(), String> {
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
fn create_registered_delegated_run_root(state_dir: &Path) -> Result<(PathBuf, PathBuf), String> {
    let marker_dir = worker_cgroup_record_dir_for_state_dir(state_dir)?;
    let scope = worker_cgroup_scope_for_state_dir(state_dir);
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
pub async fn recover_orphaned_worker_cgroups(state_dir: &Path) -> Result<usize, String> {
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
    pub async fn discover_and_verify() -> Result<Self, String> {
        Err("Bubblewrap worker sandbox is available only on Linux".to_owned())
    }
}

/// Build only the fixed Picogent worker command. Runtime mounts are owned by
/// this module; tool input travels over stdin and never becomes an argument.
pub fn bubblewrap_arguments(
    bwrap: &VerifiedBubblewrap,
    worker: &VerifiedWorker,
    workspace: &WorkspaceGrant,
    broker: &BrokerSocket,
) -> Result<SandboxCommand, String> {
    bubblewrap_arguments_with_entrypoint(bwrap, worker, workspace, Some(broker), "__worker", false)
}

/// Build a host-process plan for an explicitly acknowledged Off profile.
/// Bubblewrap is omitted, while the caller still attaches the worker to a
/// resource cgroup and supervises its worker protocol and output.
pub fn unsandboxed_worker_arguments(
    worker: &VerifiedWorker,
    entrypoint: &str,
    workspace_root: Option<&Path>,
    broker: Option<&BrokerSocket>,
) -> Result<SandboxCommand, String> {
    if !matches!(entrypoint, "__worker" | "__browser_worker" | "__lsp_worker" | "__shell_job") {
        return Err("unsandboxed worker entrypoint is not permitted".into());
    }
    let workspace_root = workspace_root
        .map(|path| {
            let canonical = path
                .canonicalize()
                .map_err(|error| format!("cannot resolve unsandboxed workspace: {error}"))?;
            if !canonical.is_dir() {
                return Err("unsandboxed workspace root is not a directory".to_owned());
            }
            Ok(canonical)
        })
        .transpose()?;
    let mut environment = vec![
        ("HOME".into(), "/tmp".into()),
        ("TMPDIR".into(), "/tmp".into()),
        ("PATH".into(), "/usr/bin".into()),
        ("PICOGENT_SANDBOX_MODE".into(), "off".into()),
    ];
    if let Some(root) = &workspace_root {
        environment.push(("NEURUST_WORKSPACE_ROOT".into(), root.as_os_str().to_owned()));
    }
    if let Some(broker) = broker {
        let broker = BrokerSocket::verify(&broker.0)?;
        environment.push(("PICOGENT_WORKER_BROKER_SOCKET".into(), broker.0.as_os_str().to_owned()));
    }
    Ok(SandboxCommand {
        program: worker.0.clone(),
        args: vec![entrypoint.into()],
        environment,
        working_directory: workspace_root.or_else(|| Some(PathBuf::from("/tmp"))),
        inherited_fds: Vec::new(),
        _pinned_files: PinnedWorkspaceFiles::default(),
    })
}

/// Build the brokered browser worker with its daemon egress socket mounted.
#[cfg(target_os = "linux")]
pub fn bubblewrap_browser_brokered_arguments(
    bwrap: &VerifiedBubblewrap,
    worker: &VerifiedWorker,
    workspace: &WorkspaceGrant,
    broker: &BrokerSocket,
) -> Result<SandboxCommand, String> {
    bubblewrap_arguments_with_entrypoint(
        bwrap,
        worker,
        workspace,
        Some(broker),
        "__browser_worker",
        false,
    )
}

/// Build a direct-network browser worker. Bubblewrap shares the host network;
/// destination-class filtering remains in the browser process and is therefore
/// a Minimal-profile control with a known bypass if that process is compromised.
#[cfg(target_os = "linux")]
pub fn bubblewrap_browser_direct_arguments(
    bwrap: &VerifiedBubblewrap,
    worker: &VerifiedWorker,
    workspace: &WorkspaceGrant,
) -> Result<SandboxCommand, String> {
    bubblewrap_arguments_with_entrypoint(bwrap, worker, workspace, None, "__browser_worker", true)
}

/// Build the same fixed sandbox for a long-lived shell-job runner.
pub fn bubblewrap_shell_job_arguments(
    bwrap: &VerifiedBubblewrap,
    worker: &VerifiedWorker,
    workspace: &WorkspaceGrant,
    broker: &BrokerSocket,
) -> Result<SandboxCommand, String> {
    bubblewrap_arguments_with_entrypoint(
        bwrap,
        worker,
        workspace,
        Some(broker),
        "__shell_job",
        false,
    )
}

/// Build the fixed launcher for one persistent MCP server. The configured
/// executable is pinned as the only executable grant and appears at the
/// protocol's numeric host-owned mount path.
pub fn bubblewrap_mcp_arguments(
    bwrap: &VerifiedBubblewrap,
    worker: &VerifiedWorker,
    workspace: &WorkspaceGrant,
    broker: &BrokerSocket,
) -> Result<SandboxCommand, String> {
    if workspace.executable_grants().len() != 1 {
        return Err("MCP worker requires exactly one pinned server executable".to_owned());
    }
    if workspace.access() != WorkspaceAccess::ReadWrite || workspace.root().is_none() {
        return Err("MCP worker requires a read-write workspace grant".to_owned());
    }
    bubblewrap_arguments_with_entrypoint(
        bwrap,
        worker,
        workspace,
        Some(broker),
        "__mcp_worker",
        false,
    )
}

/// Validate the Linux mount paths Picogent assigns to a persistent MCP server.
/// Neurust treats these paths as backend-owned namespace values.
pub fn validate_mcp_namespace_paths(server: &McpServerSpec) -> Result<(), String> {
    let executable = Path::new(crate::EXECUTABLES_DIRECTORY).join("0");
    if server.command.first().map(Path::new) != Some(executable.as_path()) {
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
pub fn bubblewrap_checkpoint_arguments(
    bwrap: &VerifiedBubblewrap,
    worker: &VerifiedWorker,
    workspace: &WorkspaceGrant,
) -> Result<SandboxCommand, String> {
    if workspace.access() == WorkspaceAccess::None || workspace.root().is_none() {
        return Err("checkpoint worker requires workspace access".to_owned());
    }
    if workspace.executable_grants().len() != 1 {
        return Err("checkpoint worker requires exactly one pinned Git executable".to_owned());
    }
    bubblewrap_arguments_with_entrypoint(
        bwrap,
        worker,
        workspace,
        None,
        "__checkpoint_worker",
        false,
    )
}

/// Build the closed, read-only Git status query used to add repository context
/// to an agent turn. Git and its repository config run inside the same network-
/// isolated workspace view and cgroup controls as other workers.
#[cfg(target_os = "linux")]
pub fn bubblewrap_git_status_arguments(
    bwrap: &VerifiedBubblewrap,
    workspace: &WorkspaceGrant,
    working_directory: &Path,
) -> Result<SandboxCommand, String> {
    use std::os::fd::AsRawFd;

    if workspace.access() != WorkspaceAccess::ReadOnly || workspace.root().is_none() {
        return Err("Git status requires a read-only workspace grant".to_owned());
    }
    if workspace.executable_grants().len() != 1 {
        return Err("Git status requires exactly one pinned executable".to_owned());
    }
    let pinned = PinnedWorkspaceFiles::for_grant(workspace)?;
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
    let root = workspace.root().expect("validated workspace root");
    args.extend([
        "--ro-bind".into(),
        root.as_os_str().to_owned(),
        "/workspace".into(),
        "--dir".into(),
        crate::EXECUTABLES_DIRECTORY.into(),
        "--ro-bind-fd".into(),
        pinned.executables[0].as_raw_fd().to_string().into(),
        Path::new(crate::EXECUTABLES_DIRECTORY).join("0").into_os_string(),
    ]);
    for secret in workspace.sensitive_mounts() {
        args.extend(["--ro-bind".into(), "/dev/null".into(), secret.path().as_os_str().to_owned()]);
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
        Path::new(crate::EXECUTABLES_DIRECTORY).join("0").into_os_string(),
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
        environment: Vec::new(),
        working_directory: None,
        inherited_fds: vec![pinned.executables[0].as_raw_fd()],
        _pinned_files: pinned,
    })
}

fn bubblewrap_arguments_with_entrypoint(
    bwrap: &VerifiedBubblewrap,
    worker: &VerifiedWorker,
    workspace: &WorkspaceGrant,
    broker: Option<&BrokerSocket>,
    entrypoint: &str,
    share_network: bool,
) -> Result<SandboxCommand, String> {
    let broker = broker.map(|broker| BrokerSocket::verify(&broker.0)).transpose()?;
    let pinned = PinnedWorkspaceFiles::for_grant(workspace)?;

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

    if share_network {
        let unshare_all = args
            .iter()
            .position(|argument| argument == "--unshare-all")
            .ok_or_else(|| "Bubblewrap plan omitted its private namespace setup".to_owned())?;
        args.insert(unshare_all + 1, "--share-net".into());
    }

    append_runtime_mounts(&mut args);
    args.extend([
        "--ro-bind".into(),
        worker.0.as_os_str().into(),
        linux_runtime::WORKER_EXECUTABLE.into(),
    ]);
    match (workspace.access(), workspace.root()) {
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
        .root()
        .filter(|_| workspace.access() != WorkspaceAccess::None)
        .map(Path::to_path_buf);
    if let Some(origin) = workspace_origin.as_deref()
        && origin != Path::new("/workspace")
    {
        validate_workspace_origin_mount(origin)?;
        let mut created_directories = std::collections::HashSet::new();
        append_mount_parent_directories(&mut args, origin, &mut created_directories);
        args.extend(["--dir".into(), origin.as_os_str().into()]);
        let bind_flag =
            if workspace.access() == WorkspaceAccess::ReadOnly { "--ro-bind" } else { "--bind" };
        args.extend([bind_flag.into(), origin.as_os_str().into(), origin.as_os_str().into()]);
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;

        if !workspace.executable_grants().is_empty() {
            args.extend(["--dir".into(), crate::EXECUTABLES_DIRECTORY.into()]);
        }
        for (index, _) in workspace.executable_grants().iter().enumerate() {
            let mount_path = Path::new(crate::EXECUTABLES_DIRECTORY).join(index.to_string());
            args.extend([
                "--ro-bind-fd".into(),
                pinned.executables[index].as_raw_fd().to_string().into(),
                mount_path.as_os_str().into(),
            ]);
        }
        let mut created_directories = std::collections::HashSet::new();
        for (index, grant) in workspace.external_path_grants().iter().enumerate() {
            let mut ancestors = grant.mount_path().ancestors().collect::<Vec<_>>();
            ancestors.reverse();
            for ancestor in
                ancestors.into_iter().skip(1).take_while(|path| *path != grant.mount_path())
            {
                if !protected_runtime_path(ancestor)
                    && !fixed_runtime_directory(ancestor)
                    && created_directories.insert(ancestor.to_path_buf())
                {
                    args.extend(["--dir".into(), ancestor.as_os_str().into()]);
                }
            }
            let bind_flag = if workspace.access() == WorkspaceAccess::ReadWrite {
                "--bind-fd"
            } else {
                "--ro-bind-fd"
            };
            args.extend([
                bind_flag.into(),
                pinned.external[index].as_raw_fd().to_string().into(),
                grant.mount_path().as_os_str().into(),
            ]);
            if grant.source_path() != grant.mount_path() {
                let mut ancestors = grant.source_path().ancestors().collect::<Vec<_>>();
                ancestors.reverse();
                for ancestor in
                    ancestors.into_iter().skip(1).take_while(|path| *path != grant.source_path())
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
                    pinned.external[index].as_raw_fd().to_string().into(),
                    grant.source_path().as_os_str().into(),
                ]);
            }
            if let Some(origin) = workspace_origin.as_deref()
                && grant.mount_path().starts_with(Path::new("/workspace"))
            {
                let relative = grant
                    .mount_path()
                    .strip_prefix(Path::new("/workspace"))
                    .map_err(|_| "external worker mount is outside /workspace".to_owned())?;
                if !relative.as_os_str().is_empty() {
                    let origin_mount = origin.join(relative);
                    args.extend([
                        bind_flag.into(),
                        pinned.external[index].as_raw_fd().to_string().into(),
                        origin_mount.as_os_str().into(),
                    ]);
                }
            }
        }
    }
    for secret in workspace.sensitive_mounts() {
        if workspace
            .approved_sensitive_paths()
            .iter()
            .any(|approved| secret.path() == Path::new("/workspace").join(approved))
        {
            continue;
        }
        args.extend(["--ro-bind".into(), "/dev/null".into(), secret.path().as_os_str().into()]);
        for grant in workspace.external_path_grants() {
            let Ok(relative) = secret.path().strip_prefix(&grant.mount_path()) else { continue };
            let external_secret = grant.source_path().join(relative);
            args.extend(["--ro-bind".into(), "/dev/null".into(), external_secret.into()]);
        }
        if let Some(origin) = workspace_origin.as_deref() {
            let relative = secret
                .path()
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
            crate::WORKER_BROKER_SOCKET.into(),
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
        if workspace.access() == WorkspaceAccess::None { "/tmp" } else { "/workspace" }.into(),
        "--".into(),
        linux_runtime::WORKER_EXECUTABLE.into(),
        entrypoint.into(),
    ]);
    let inherited_fds = { pinned.raw_fds() };
    Ok(SandboxCommand {
        program: bwrap.0.clone(),
        args,
        environment: Vec::new(),
        working_directory: None,
        inherited_fds,
        _pinned_files: pinned,
    })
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

#[cfg(test)]
include!("tests.rs");
