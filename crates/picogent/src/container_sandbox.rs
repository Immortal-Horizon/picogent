//! Rootless Podman route for the Neurust container sandbox tool.
//!
//! Runtime calls stay in the daemon. The model supplies code and a language,
//! never container flags, mounts, images to pull, or runtime arguments.

use neurust::tool::{ContainerRunRequest, ToolExecutionCapabilities};
#[cfg(target_os = "linux")]
use neurust::tool::{ToolContext, ToolOutput};
#[cfg(target_os = "linux")]
use serde_json::Value;
#[cfg(target_os = "linux")]
use std::collections::HashMap;
use std::path::Path;
#[cfg(target_os = "linux")]
use std::path::PathBuf;
#[cfg(target_os = "linux")]
use std::sync::Arc;
use std::time::Duration;
#[cfg(target_os = "linux")]
use tokio::io::{AsyncRead, AsyncReadExt};
#[cfg(target_os = "linux")]
use tokio::process::Command;

const INTERACTIVE_MEMORY_BYTES: u64 = 512 * 1024 * 1024;
const INTERACTIVE_PROCESS_COUNT: u32 = 16;
const MIN_MEMORY_BYTES: u64 = 64 * 1024 * 1024;
const MAX_MEMORY_BYTES: u64 = 16 * 1024 * 1024 * 1024;
const MAX_PROCESS_COUNT: u32 = 256;
#[cfg(target_os = "linux")]
const MAX_OUTPUT_BYTES: usize = 64 * 1024;
#[cfg(target_os = "linux")]
const MAX_INSPECT_BYTES: usize = 1024 * 1024;
#[cfg(target_os = "linux")]
const MAX_RUN_ENTRIES: usize = 250_000;
#[cfg(target_os = "linux")]
const MAX_RUN_DEPTH: usize = 128;
#[cfg(target_os = "linux")]
const MAX_SNAPSHOT_BYTES: u64 = 8 * 1024 * 1024 * 1024;
#[cfg(target_os = "linux")]
const COMMAND_TIMEOUT: Duration = Duration::from_secs(15);
#[cfg(target_os = "linux")]
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ResourceLimits {
    memory_bytes: u64,
    process_count: u32,
    timeout: Duration,
}

fn resource_limits(
    capabilities: &ToolExecutionCapabilities,
    request: &ContainerRunRequest,
) -> Result<ResourceLimits, String> {
    if request.network {
        return Err("sandbox network access requires a destination-scoped broker grant".into());
    }
    if request.read_write_workspace {
        return Err("sandbox workspace writes are unavailable until the container route supports write approvals".into());
    }

    let (memory_bytes, process_count) = match &capabilities.task_policy {
        Some(policy) => {
            let grant =
                policy.tools.iter().find(|grant| grant.name == "sandbox").ok_or_else(|| {
                    "scheduled sandbox calls require an explicit tool resource grant".to_owned()
                })?;
            (grant.memory_bytes, grant.process_count)
        }
        None => (INTERACTIVE_MEMORY_BYTES, INTERACTIVE_PROCESS_COUNT),
    };
    if !(MIN_MEMORY_BYTES..=MAX_MEMORY_BYTES).contains(&memory_bytes) {
        return Err("sandbox memory limit is outside 64 MiB to 16 GiB".into());
    }
    if !(1..=MAX_PROCESS_COUNT).contains(&process_count) {
        return Err("sandbox process limit is outside 1 to 256".into());
    }
    let memory_bytes = (memory_bytes / (1024 * 1024)) * (1024 * 1024);
    let timeout_ms = request.timeout_ms.clamp(1_000, 600_000);
    Ok(ResourceLimits { memory_bytes, process_count, timeout: Duration::from_millis(timeout_ms) })
}

fn podman_name(runtime: Option<&str>) -> Result<&'static str, String> {
    match runtime {
        None | Some("podman") => Ok("podman"),
        Some(_) => {
            Err("the verified container route currently supports local rootless Podman only".into())
        }
    }
}

fn valid_image_id(value: &str) -> bool {
    let Some(digest) = value.strip_prefix("sha256:") else { return false };
    digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(target_os = "linux")]
fn container_name() -> String {
    format!("picogent-sandbox-{}", neurust::id::ascending())
}

fn create_args(
    image_id: &str,
    workspace: &Path,
    name: &str,
    limits: ResourceLimits,
    language: &str,
    argv: &[String],
) -> Result<Vec<String>, String> {
    if !valid_image_id(image_id) {
        return Err("container runtime did not return an immutable image ID".into());
    }
    let workspace = workspace
        .to_str()
        .ok_or_else(|| "sandbox workspace snapshot path is not valid UTF-8".to_owned())?;
    if workspace.contains(':') || workspace.contains(',') {
        return Err("sandbox workspace snapshot path contains a container-mount separator".into());
    }
    let expected_interpreter = match language {
        "sh" | "shell" | "bash" => ("/bin/sh", "-c"),
        "python" | "python3" | "py" => ("python3", "-c"),
        "node" | "nodejs" | "js" => ("node", "-e"),
        "ruby" | "rb" => ("ruby", "-e"),
        _ => return Err("sandbox interpreter language is unsupported".into()),
    };
    if argv.len() != 3
        || argv[0] != expected_interpreter.0
        || argv[1] != expected_interpreter.1
        || argv.iter().any(|argument| argument.contains('\0'))
    {
        return Err("sandbox interpreter command is invalid".into());
    }
    let memory_mb = limits.memory_bytes / (1024 * 1024);
    if memory_mb == 0 {
        return Err("sandbox memory ceiling rounds below one MiB".into());
    }

    let mut args = vec![
        "--remote=false".into(),
        "create".into(),
        "--pull=never".into(),
        "--name".into(),
        name.into(),
        "--label".into(),
        "io.picogent.sandbox=true".into(),
        "--network=none".into(),
        "--read-only".into(),
        "--cap-drop=ALL".into(),
        "--security-opt=no-new-privileges".into(),
        "--pids-limit".into(),
        limits.process_count.to_string(),
        "--memory".into(),
        format!("{memory_mb}m"),
        "--cpus=1".into(),
        "--tmpfs".into(),
        "/tmp:rw,noexec,nosuid,size=64m".into(),
        "--user".into(),
        "65534:65534".into(),
        "--volume".into(),
        format!("{workspace}:/workspace:ro"),
        "--workdir".into(),
        "/workspace".into(),
        "--entrypoint".into(),
        argv[0].clone(),
        image_id.into(),
    ];
    args.extend(argv.iter().skip(1).cloned());
    Ok(args)
}

#[cfg(target_os = "linux")]
fn verify_inspect(
    value: &Value,
    name: &str,
    workspace: &Path,
    limits: ResourceLimits,
) -> Result<(), String> {
    let container = value
        .as_array()
        .and_then(|containers| containers.first())
        .or_else(|| value.as_object().map(|_| value))
        .ok_or_else(|| "Podman inspect returned no container object".to_owned())?;
    let host = container
        .get("HostConfig")
        .ok_or_else(|| "Podman inspect omitted HostConfig".to_owned())?;
    let memory = host.get("Memory").and_then(Value::as_u64);
    let pids = host.get("PidsLimit").and_then(Value::as_i64);
    let network = host.get("NetworkMode").and_then(Value::as_str);
    let readonly = host.get("ReadonlyRootfs").and_then(Value::as_bool);
    let cap_drop = host.get("CapDrop").and_then(Value::as_array);
    let security = host.get("SecurityOpt").and_then(Value::as_array);
    if memory != Some((limits.memory_bytes / (1024 * 1024)) * 1024 * 1024)
        || pids != Some(i64::from(limits.process_count))
        || network != Some("none")
        || readonly != Some(true)
        || !cap_drop.is_some_and(|values| values.iter().any(|value| value.as_str() == Some("ALL")))
        || !security.is_some_and(|values| {
            values.iter().any(|value| {
                value.as_str().is_some_and(|value| value.contains("no-new-privileges"))
            })
        })
    {
        return Err(
            "Podman did not apply the required network, filesystem, capability, or resource limits"
                .into(),
        );
    }
    if container.get("Name").and_then(Value::as_str) != Some(name) {
        return Err("Podman inspected a different container than Picogent created".into());
    }
    let expected = workspace
        .canonicalize()
        .map_err(|error| format!("cannot resolve sandbox workspace snapshot: {error}"))?;
    let mounted = container.get("Mounts").and_then(Value::as_array).is_some_and(|mounts| {
        mounts.iter().any(|mount| {
            mount.get("Destination").and_then(Value::as_str) == Some("/workspace")
                && mount.get("RW").and_then(Value::as_bool) == Some(false)
                && mount
                    .get("Source")
                    .and_then(Value::as_str)
                    .is_some_and(|source| Path::new(source) == expected)
        })
    });
    if !mounted {
        return Err("Podman did not mount the private read-only workspace snapshot".into());
    }
    if container.get("Config").and_then(|config| config.get("User")).and_then(Value::as_str)
        != Some("65534:65534")
    {
        return Err("Podman did not configure the unprivileged container user".into());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[derive(Default)]
pub(crate) struct ContainerRegistry {
    active: tokio::sync::Mutex<HashMap<String, ActiveContainer>>,
}

#[cfg(target_os = "linux")]
#[derive(Clone)]
struct ActiveContainer {
    name: String,
    runtime: PathBuf,
    home: PathBuf,
}

#[cfg(target_os = "linux")]
impl ContainerRegistry {
    async fn insert(&self, active: ActiveContainer) {
        self.active.lock().await.insert(active.name.clone(), active);
    }

    async fn remove(&self, name: &str) {
        self.active.lock().await.remove(name);
    }

    pub(crate) async fn shutdown(&self) -> Result<(), String> {
        let active = self.active.lock().await.drain().map(|(_, value)| value).collect::<Vec<_>>();
        let mut failures = Vec::new();
        for container in active {
            if let Err(error) = cleanup_container(&container).await {
                failures.push(error);
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(format!("could not stop every sandbox container: {}", failures.join("; ")))
        }
    }
}

#[cfg(target_os = "linux")]
struct ContainerLease {
    registry: Arc<ContainerRegistry>,
    active: ActiveContainer,
    armed: bool,
}

#[cfg(target_os = "linux")]
impl ContainerLease {
    async fn cleanup(&mut self) -> Result<(), String> {
        let result = cleanup_container(&self.active).await;
        self.registry.remove(&self.active.name).await;
        self.armed = false;
        result
    }
}

#[cfg(target_os = "linux")]
impl Drop for ContainerLease {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let registry = Arc::clone(&self.registry);
        let active = self.active.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = cleanup_container(&active).await;
                registry.remove(&active.name).await;
            });
        }
    }
}

#[cfg(target_os = "linux")]
struct WorkspaceSnapshot {
    _directory: tempfile::TempDir,
    root: PathBuf,
}

#[cfg(target_os = "linux")]
#[derive(Clone)]
enum SnapshotKind {
    Directory,
    File { device: u64, inode: u64, links: u64, size: u64, executable: bool },
    Symlink { target: PathBuf, absolute_target: Option<PathBuf> },
}

#[cfg(target_os = "linux")]
#[derive(Clone)]
struct SnapshotEntry {
    relative: PathBuf,
    source: PathBuf,
    kind: SnapshotKind,
}

#[cfg(target_os = "linux")]
fn workspace_snapshot(workspace: &Path, cache: &Path) -> Result<WorkspaceSnapshot, String> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};

    let root = workspace
        .canonicalize()
        .map_err(|error| format!("cannot resolve sandbox workspace: {error}"))?;
    std::fs::create_dir_all(cache)
        .map_err(|error| format!("cannot prepare private sandbox cache: {error}"))?;
    std::fs::set_permissions(cache, std::fs::Permissions::from_mode(0o700))
        .map_err(|error| format!("cannot protect sandbox cache: {error}"))?;
    let directory = tempfile::Builder::new()
        .prefix("sandbox-view-")
        .tempdir_in(cache)
        .map_err(|error| format!("cannot create private sandbox workspace view: {error}"))?;
    let target_root = directory.path().join("workspace");
    std::fs::create_dir(&target_root)
        .map_err(|error| format!("cannot create sandbox workspace view: {error}"))?;

    let mut entries = Vec::new();
    let mut stack = vec![(root.clone(), PathBuf::new(), 0usize)];
    let mut sensitive_inodes = std::collections::HashSet::new();
    let mut count = 0usize;
    while let Some((source_dir, relative_dir, depth)) = stack.pop() {
        if depth > MAX_RUN_DEPTH {
            return Err(format!("sandbox workspace exceeds {MAX_RUN_DEPTH} directory levels"));
        }
        let actual_dir = source_dir.canonicalize().map_err(|error| {
            format!("cannot resolve workspace directory {}: {error}", source_dir.display())
        })?;
        if !actual_dir.starts_with(&root) {
            return Err(format!(
                "workspace symlink escapes the session folder and needs explicit permission: {}",
                source_dir.display()
            ));
        }
        for entry in std::fs::read_dir(&actual_dir).map_err(|error| {
            format!("cannot inspect workspace directory {}: {error}", actual_dir.display())
        })? {
            let entry =
                entry.map_err(|error| format!("cannot read a sandbox workspace entry: {error}"))?;
            count = count.saturating_add(1);
            if count > MAX_RUN_ENTRIES {
                return Err(format!("sandbox workspace exceeds {MAX_RUN_ENTRIES} entries"));
            }
            let source = entry.path();
            let relative = relative_dir.join(entry.file_name());
            let metadata = std::fs::symlink_metadata(&source).map_err(|error| {
                format!("cannot inspect workspace entry {}: {error}", source.display())
            })?;
            if metadata.is_file() && neurust::tool::worker::sensitive_workspace_path(&relative) {
                let metadata = std::fs::metadata(&source).map_err(|error| {
                    format!("cannot inspect sensitive workspace file {}: {error}", source.display())
                })?;
                if metadata.nlink() > 1 {
                    sensitive_inodes.insert((metadata.dev(), metadata.ino()));
                }
                continue;
            }
            if neurust::tool::worker::sensitive_workspace_path(&relative) {
                continue;
            }
            let kind = if metadata.file_type().is_symlink() {
                let resolved = source.canonicalize().map_err(|_| {
                    format!(
                        "cannot resolve workspace symlink {}; remove it or approve its target",
                        source.display()
                    )
                })?;
                if !resolved.starts_with(&root) {
                    return Err(format!(
                        "workspace symlink escapes the session folder and needs explicit permission: {}",
                        source.display()
                    ));
                }
                if neurust::tool::worker::is_sensitive_workspace_file(&root, &source) {
                    continue;
                }
                let link_target = std::fs::read_link(&source).map_err(|error| {
                    format!("cannot read workspace symlink {}: {error}", source.display())
                })?;
                let absolute_target = if link_target.is_absolute() {
                    Some(
                        resolved
                            .strip_prefix(&root)
                            .map_err(|_| "workspace symlink target escaped".to_owned())?
                            .to_path_buf(),
                    )
                } else {
                    None
                };
                SnapshotKind::Symlink { target: link_target, absolute_target }
            } else if metadata.is_dir() {
                entries.push(SnapshotEntry {
                    relative: relative.clone(),
                    source: source.clone(),
                    kind: SnapshotKind::Directory,
                });
                stack.push((source, relative, depth + 1));
                continue;
            } else if metadata.is_file() {
                let id = (metadata.dev(), metadata.ino());
                let size = metadata.len();
                entries.push(SnapshotEntry {
                    relative,
                    source,
                    kind: SnapshotKind::File {
                        device: id.0,
                        inode: id.1,
                        links: metadata.nlink(),
                        size,
                        executable: metadata.mode() & 0o111 != 0,
                    },
                });
                continue;
            } else {
                // Sockets, FIFOs, and device nodes are not useful source files
                // and must not enter a code execution image.
                continue;
            };
            entries.push(SnapshotEntry { relative, source, kind });
        }
    }

    let mut total_bytes = 0u64;
    for entry in &entries {
        if let SnapshotKind::File { device, inode, links, size, executable } = entry.kind {
            if links > 1 && sensitive_inodes.contains(&(device, inode)) {
                continue;
            }
            total_bytes = total_bytes
                .checked_add(size)
                .ok_or_else(|| "sandbox workspace size overflow".to_owned())?;
            if total_bytes > MAX_SNAPSHOT_BYTES {
                return Err(format!(
                    "sandbox workspace exceeds the {} GiB snapshot limit",
                    MAX_SNAPSHOT_BYTES / (1024 * 1024 * 1024)
                ));
            }
            let target = target_root.join(&entry.relative);
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|error| format!("cannot create workspace view directory: {error}"))?;
            }
            let mut source_file = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&entry.source)
                .map_err(|error| {
                    format!("cannot open workspace file {} safely: {error}", entry.source.display())
                })?;
            let opened = source_file.metadata().map_err(|error| {
                format!("cannot inspect workspace file {}: {error}", entry.source.display())
            })?;
            if (opened.dev(), opened.ino(), opened.nlink()) != (device, inode, links) {
                return Err(format!(
                    "workspace file changed during sandbox snapshot: {}",
                    entry.source.display()
                ));
            }
            let pinned_path = PathBuf::from(format!(
                "/proc/self/fd/{}",
                std::os::fd::AsRawFd::as_raw_fd(&source_file)
            ));
            if !pinned_path
                .canonicalize()
                .map_err(|error| format!("cannot resolve pinned workspace file: {error}"))?
                .starts_with(&root)
            {
                return Err(format!(
                    "workspace file escaped during snapshot: {}",
                    entry.source.display()
                ));
            }
            let mut target_file =
                std::fs::OpenOptions::new().write(true).create_new(true).open(&target).map_err(
                    |error| {
                        format!("cannot create workspace view file {}: {error}", target.display())
                    },
                )?;
            std::io::copy(&mut source_file, &mut target_file).map_err(|error| {
                format!("cannot copy workspace file {}: {error}", entry.source.display())
            })?;
            std::fs::set_permissions(
                &target,
                std::fs::Permissions::from_mode(if executable { 0o555 } else { 0o444 }),
            )
            .map_err(|error| format!("cannot protect workspace view file: {error}"))?;
        }
    }
    for entry in &entries {
        let target = target_root.join(&entry.relative);
        match &entry.kind {
            SnapshotKind::Directory => {
                std::fs::create_dir_all(&target)
                    .map_err(|error| format!("cannot create workspace view directory: {error}"))?;
                std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o555))
                    .map_err(|error| format!("cannot protect workspace view directory: {error}"))?;
            }
            SnapshotKind::Symlink { target: link, absolute_target } => {
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent).map_err(|error| {
                        format!("cannot create workspace view directory: {error}")
                    })?;
                }
                let link = absolute_target
                    .as_ref()
                    .map(|relative| Path::new("/workspace").join(relative))
                    .unwrap_or_else(|| link.clone());
                std::os::unix::fs::symlink(link, &target).map_err(|error| {
                    format!("cannot recreate workspace symlink {}: {error}", target.display())
                })?;
            }
            SnapshotKind::File { device, inode, links, .. }
                if *links > 1 && sensitive_inodes.contains(&(*device, *inode)) => {}
            SnapshotKind::File { .. } => {}
        }
    }
    std::fs::set_permissions(&target_root, std::fs::Permissions::from_mode(0o555))
        .map_err(|error| format!("cannot protect workspace snapshot: {error}"))?;
    Ok(WorkspaceSnapshot { _directory: directory, root: target_root })
}

#[cfg(target_os = "linux")]
fn podman_command(runtime: &Path, home: &Path) -> Command {
    let mut command = Command::new(runtime);
    command
        .env_clear()
        .env("HOME", home)
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("LC_ALL", "C")
        .kill_on_drop(true);
    command
}

#[cfg(target_os = "linux")]
async fn bounded_output(
    runtime: &Path,
    home: &Path,
    args: &[String],
    timeout: Duration,
) -> Result<std::process::Output, String> {
    tokio::time::timeout(timeout, podman_command(runtime, home).args(args).output())
        .await
        .map_err(|_| "Podman command timed out".to_owned())?
        .map_err(|error| format!("cannot run rootless Podman: {error}"))
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
async fn verified_runtime(request: &ContainerRunRequest, home: &Path) -> Result<PathBuf, String> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    if unsafe { libc::geteuid() } == 0 {
        return Err(
            "the Picogent daemon must not run as root for the rootless Podman sandbox".into()
        );
    }
    let runtime_name = podman_name(request.runtime.as_deref())?;
    let runtime = crate::worker_sandbox::find_executable(runtime_name)?
        .canonicalize()
        .map_err(|error| format!("cannot resolve Podman executable: {error}"))?;
    let metadata = std::fs::metadata(&runtime)
        .map_err(|error| format!("cannot inspect Podman executable: {error}"))?;
    if !metadata.is_file()
        || metadata.permissions().mode() & 0o022 != 0
        || !matches!(metadata.uid(), 0) && metadata.uid() != unsafe { libc::geteuid() }
    {
        return Err("Podman executable must be a regular root- or user-owned file not writable by group or other".into());
    }

    let info_args = vec!["--remote=false".into(), "info".into(), "--format".into(), "json".into()];
    let output = bounded_output(&runtime, home, &info_args, COMMAND_TIMEOUT).await?;
    if !output.status.success() {
        return Err(format!(
            "rootless Podman preflight failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let info: Value = serde_json::from_slice(&output.stdout)
        .map_err(|_| "Podman returned invalid preflight information".to_owned())?;
    let host = info
        .get("host")
        .or_else(|| info.get("Host"))
        .ok_or_else(|| "Podman preflight omitted host security information".to_owned())?;
    let rootless = host
        .pointer("/security/rootless")
        .or_else(|| host.pointer("/Security/Rootless"))
        .and_then(Value::as_bool);
    let cgroup_version =
        host.get("cgroupVersion").or_else(|| host.get("CgroupVersion")).and_then(Value::as_str);
    let controllers = host
        .get("cgroupControllers")
        .or_else(|| host.get("CgroupControllers"))
        .and_then(Value::as_array);
    let has_required_controllers = controllers.is_some_and(|controllers| {
        ["memory", "pids"]
            .into_iter()
            .all(|required| controllers.iter().any(|value| value.as_str() == Some(required)))
    });
    if rootless != Some(true) || cgroup_version != Some("v2") || !has_required_controllers {
        return Err(
            "Podman must verify rootless mode with cgroup v2 memory and pids controllers".into()
        );
    }
    Ok(runtime)
}

#[cfg(target_os = "linux")]
async fn local_image_id(runtime: &Path, home: &Path, image: &str) -> Result<String, String> {
    if image.is_empty()
        || image.len() > 512
        || image.starts_with('-')
        || image.chars().any(char::is_whitespace)
    {
        return Err("sandbox image reference is invalid".into());
    }
    let args = vec![
        "--remote=false".into(),
        "image".into(),
        "inspect".into(),
        "--format".into(),
        "{{.Id}}".into(),
        image.into(),
    ];
    let output = bounded_output(runtime, home, &args, COMMAND_TIMEOUT).await?;
    if !output.status.success() {
        return Err(format!(
            "sandbox image `{image}` is not available locally; automatic pulls are disabled"
        ));
    }
    let image_id = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if !valid_image_id(&image_id) {
        return Err("Podman did not resolve the image to an immutable local ID".into());
    }
    Ok(image_id)
}

#[cfg(target_os = "linux")]
async fn read_capped<R>(mut reader: R, limit: usize) -> (String, bool)
where
    R: AsyncRead + Unpin,
{
    let mut retained = Vec::with_capacity(limit);
    let mut buffer = [0_u8; 4096];
    let mut truncated = false;
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(count) => {
                let remaining = limit.saturating_sub(retained.len());
                let keep = count.min(remaining);
                retained.extend_from_slice(&buffer[..keep]);
                truncated |= keep < count;
            }
        }
    }
    (String::from_utf8_lossy(&retained).into_owned(), truncated)
}

#[cfg(target_os = "linux")]
async fn cleanup_container(active: &ActiveContainer) -> Result<(), String> {
    let args = vec!["--remote=false".into(), "rm".into(), "--force".into(), active.name.clone()];
    let output = tokio::time::timeout(
        CLEANUP_TIMEOUT,
        podman_command(&active.runtime, &active.home).args(args).output(),
    )
    .await
    .map_err(|_| format!("container `{}` cleanup timed out", active.name))?
    .map_err(|error| format!("cannot run Podman cleanup for `{}`: {error}", active.name))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).to_ascii_lowercase();
    if stderr.contains("no such container") || stderr.contains("container not found") {
        return Ok(());
    }
    Err(format!(
        "container `{}` may still be running: {}",
        active.name,
        String::from_utf8_lossy(&output.stderr).trim()
    ))
}

#[cfg(target_os = "linux")]
async fn inspect_container(
    active: &ActiveContainer,
    snapshot: &Path,
    limits: ResourceLimits,
) -> Result<(), String> {
    let args = vec![
        "--remote=false".into(),
        "container".into(),
        "inspect".into(),
        "--format".into(),
        "json".into(),
        active.name.clone(),
    ];
    let output = bounded_output(&active.runtime, &active.home, &args, COMMAND_TIMEOUT).await?;
    if !output.status.success() || output.stdout.len() > MAX_INSPECT_BYTES {
        return Err("Podman could not verify the created sandbox container".into());
    }
    let value: Value = serde_json::from_slice(&output.stdout)
        .map_err(|_| "Podman returned invalid container inspection data".to_owned())?;
    verify_inspect(&value, &active.name, snapshot, limits)
}

#[cfg(target_os = "linux")]
async fn wait_for_interrupt(interrupt: Option<&std::sync::atomic::AtomicBool>) {
    use std::sync::atomic::Ordering;
    loop {
        if interrupt.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[cfg(target_os = "linux")]
fn verify_hardlink_approval(
    current: &[neurust::tool::worker::HardlinkWriteApproval],
    approved: &[neurust::tool::worker::HardlinkWriteApproval],
    allow_hardlink_writes: bool,
) -> Result<(), String> {
    if current != approved {
        return Err(
            "workspace hard links changed after permission admission; retry the sandbox call"
                .into(),
        );
    }
    if !current.is_empty() && !allow_hardlink_writes {
        return Err(format!(
            "sandbox workspace writes are blocked by hard-linked files: {}",
            current
                .iter()
                .map(|target| target.path.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub(crate) async fn execute(
    tool: &dyn neurust::tool::Tool,
    context: &ToolContext,
    input: &Value,
    request: ContainerRunRequest,
    capabilities: ToolExecutionCapabilities,
    registry: Arc<ContainerRegistry>,
) -> Result<ToolOutput, String> {
    if request.read_write_workspace {
        let hardlinks =
            neurust::tool::worker::hardlinked_write_approval_snapshot(tool, context, input, &[])?;
        verify_hardlink_approval(
            &hardlinks,
            &capabilities.approved_hardlink_paths,
            capabilities.allow_hardlink_writes,
        )?;
    }
    let limits = resource_limits(&capabilities, &request)?;
    let home = context.identity.paths().home.clone();
    let runtime = verified_runtime(&request, &home).await?;
    let image_id = local_image_id(&runtime, &home, &request.image).await?;
    let snapshot =
        workspace_snapshot(&context.workspace_root, &context.identity.paths().cache_dir)?;
    let name = container_name();
    let active =
        ActiveContainer { name: name.clone(), runtime: runtime.clone(), home: home.clone() };
    registry.insert(active.clone()).await;
    let mut lease = ContainerLease { registry, active, armed: true };

    let create =
        create_args(&image_id, &snapshot.root, &name, limits, &request.language, &request.argv)?;
    let created = bounded_output(&runtime, &home, &create, COMMAND_TIMEOUT).await?;
    if !created.status.success() {
        let detail = String::from_utf8_lossy(&created.stderr).trim().to_owned();
        let cleanup = lease.cleanup().await.err();
        return Err(match cleanup {
            Some(cleanup) => format!(
                "Podman could not create the sandbox container: {detail}; cleanup also failed: {cleanup}"
            ),
            None => format!("Podman could not create the sandbox container: {detail}"),
        });
    }
    if let Err(error) = inspect_container(&lease.active, &snapshot.root, limits).await {
        let cleanup = lease.cleanup().await.err();
        return Err(match cleanup {
            Some(cleanup) => format!("{error}; container cleanup also failed: {cleanup}"),
            None => error,
        });
    }

    let args = vec!["--remote=false".into(), "start".into(), "--attach".into(), name.clone()];
    let mut child = podman_command(&runtime, &home)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|error| format!("cannot start the admitted Podman container: {error}"))?;
    let stdout = child.stdout.take().ok_or("Podman stdout was not piped")?;
    let stderr = child.stderr.take().ok_or("Podman stderr was not piped")?;
    let stdout_task = tokio::spawn(read_capped(stdout, MAX_OUTPUT_BYTES));
    let stderr_task = tokio::spawn(read_capped(stderr, MAX_OUTPUT_BYTES));
    let status = tokio::select! {
        result = child.wait() => result.map_err(|error| format!("cannot wait for Podman: {error}"))?,
        _ = tokio::time::sleep(limits.timeout) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            let cleanup = lease.cleanup().await;
            return Err(match cleanup {
                Ok(()) => "sandbox execution timed out and its container was stopped".into(),
                Err(error) => format!("sandbox execution timed out; {error}"),
            });
        }
        _ = wait_for_interrupt(context.interrupt.as_deref()) => {
            let interrupted = context.interrupt.as_deref().is_some_and(|flag| {
                flag.load(std::sync::atomic::Ordering::Relaxed)
            });
            if interrupted {
                let _ = child.kill().await;
                let _ = child.wait().await;
                let cleanup = lease.cleanup().await;
                return Err(match cleanup {
                    Ok(()) => "sandbox execution was interrupted and its container was stopped".into(),
                    Err(error) => format!("sandbox execution was interrupted; {error}"),
                });
            }
            unreachable!("interrupt future returns only after the flag is set")
        }
    };
    let (stdout, stdout_truncated) = stdout_task.await.map_err(|error| error.to_string())?;
    let (stderr, stderr_truncated) = stderr_task.await.map_err(|error| error.to_string())?;
    let cleanup = lease.cleanup().await;
    let mut text = String::new();
    if !stdout.trim().is_empty() {
        text.push_str(stdout.trim_end());
        text.push('\n');
    }
    if !stderr.trim().is_empty() {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(stderr.trim_end());
        text.push('\n');
    }
    let code = status.code();
    text.push_str(&format!(
        "\n[exit code {}]\n",
        code.map_or_else(|| "unknown".into(), |code| code.to_string())
    ));
    if let Err(error) = cleanup {
        text.push_str(&format!("\n# cleanup failed\n{error}\n"));
        return Err(text);
    }
    let spilled = neurust::spill::bounded(
        &neurust::spill::root(&context.identity),
        &text,
        MAX_OUTPUT_BYTES,
        &context.session_id,
        &context.call_id,
    );
    let mut output = spilled.text.clone();
    if let Some(note) = spilled.note() {
        output.push_str(&note);
    }
    Ok(ToolOutput {
        text: output,
        attachments: Vec::new(),
        metadata: serde_json::json!({
            "language": request.language,
            "exitCode": code,
            "truncated": stdout_truncated || stderr_truncated || spilled.path.is_some(),
            "imageId": image_id,
            "containment": {
                "runtime": "rootless-podman",
                "network": "none",
                "workspace": "private-read-only-snapshot",
                "rootfs": "read-only",
                "memoryBytes": limits.memory_bytes,
                "processCount": limits.process_count,
                "noNewPrivileges": true,
                "capabilities": "all dropped",
                "user": "65534:65534",
            }
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn request() -> ContainerRunRequest {
        ContainerRunRequest {
            runtime: Some("podman".into()),
            image: "registry.example/runner:stable".into(),
            language: "sh".into(),
            argv: vec!["/bin/sh".into(), "-c".into(), "printf ok".into()],
            network: false,
            read_write_workspace: false,
            memory_mb: 4096,
            cpu_cores: 8.0,
            process_count: 256,
            timeout_ms: 600_000,
        }
    }

    #[test]
    fn sandbox_admission_uses_compiled_interactive_ceilings() {
        let capabilities = ToolExecutionCapabilities::default();
        let limits = resource_limits(&capabilities, &request()).expect("interactive policy");
        assert_eq!(limits.memory_bytes, INTERACTIVE_MEMORY_BYTES);
        assert_eq!(limits.process_count, INTERACTIVE_PROCESS_COUNT);
        assert_eq!(limits.timeout, Duration::from_secs(600));
    }

    #[test]
    fn sandbox_admission_uses_explicit_task_resource_ceilings() {
        let capabilities = ToolExecutionCapabilities {
            task_policy: Some(Arc::new(neurust::permission::ToolAccessPolicy {
                tools: vec![neurust::permission::ToolResourceGrant {
                    name: "sandbox".into(),
                    resources: vec!["*".into()],
                    commands: Vec::new(),
                    memory_bytes: 384 * 1024 * 1024,
                    process_count: 6,
                    allow_sensitive_reads: false,
                }],
                ..Default::default()
            })),
            ..Default::default()
        };
        let limits = resource_limits(&capabilities, &request()).expect("scheduled policy");
        assert_eq!(limits.memory_bytes, 384 * 1024 * 1024);
        assert_eq!(limits.process_count, 6);
    }

    #[test]
    fn sandbox_admission_rejects_unbrokered_network_and_workspace_writes() {
        let capabilities = ToolExecutionCapabilities::default();
        let mut network = request();
        network.network = true;
        assert!(
            resource_limits(&capabilities, &network).unwrap_err().contains("destination-scoped")
        );
        let mut writable = request();
        writable.read_write_workspace = true;
        assert!(resource_limits(&capabilities, &writable).unwrap_err().contains("write approvals"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn hardlink_approval_must_match_the_fresh_workspace_scan() {
        use neurust::tool::worker::{HardlinkFileIdentity, HardlinkWriteApproval};

        let approved = vec![HardlinkWriteApproval {
            path: Path::new("/workspace/shared.txt").to_path_buf(),
            identity: HardlinkFileIdentity { device: 1, inode: 2, link_count: 2 },
        }];
        let replaced = vec![HardlinkWriteApproval {
            path: Path::new("/workspace/shared.txt").to_path_buf(),
            identity: HardlinkFileIdentity { device: 1, inode: 3, link_count: 2 },
        }];
        assert!(verify_hardlink_approval(&approved, &approved, true).is_ok());
        assert!(verify_hardlink_approval(&approved, &approved, false).is_err());
        assert!(verify_hardlink_approval(&[], &approved, true).is_err());
        assert!(verify_hardlink_approval(&approved, &[], true).is_err());
        assert!(verify_hardlink_approval(&replaced, &approved, true).is_err());
        assert!(verify_hardlink_approval(&[], &[], false).is_ok());
    }

    #[test]
    fn container_argv_keeps_model_code_as_one_argument_and_fixes_containment() {
        let limits = ResourceLimits {
            memory_bytes: 512 * 1024 * 1024,
            process_count: 16,
            timeout: Duration::from_secs(30),
        };
        let args = create_args(
            &format!("sha256:{}", "a".repeat(64)),
            Path::new("/tmp/private-workspace"),
            "picogent-sandbox-test",
            limits,
            "sh",
            &["/bin/sh".into(), "-c".into(), "echo one; echo two".into()],
        )
        .expect("safe create args");
        assert!(args.contains(&"--network=none".into()));
        assert!(args.contains(&"--read-only".into()));
        assert!(args.contains(&"--pull=never".into()));
        assert!(args.contains(&"--cap-drop=ALL".into()));
        assert!(args.contains(&"--security-opt=no-new-privileges".into()));
        assert!(args.windows(2).any(|pair| pair == ["--entrypoint", "/bin/sh"]));
        assert!(args.windows(2).any(|pair| pair == ["--pids-limit", "16"]));
        assert!(args.iter().any(|argument| argument == "echo one; echo two"));
        assert!(
            create_args(
                &format!("sha256:{}", "a".repeat(64)),
                Path::new("/tmp/private-workspace"),
                "picogent-sandbox-test",
                limits,
                "sh",
                &["/bin/bash".into(), "-c".into(), "echo unsafe".into()],
            )
            .is_err()
        );
    }

    #[test]
    fn rootless_route_rejects_docker_and_mutable_image_ids() {
        assert!(podman_name(Some("docker")).is_err());
        assert!(!valid_image_id("alpine:latest"));
        assert!(!valid_image_id(&format!("sha256:{}", "g".repeat(64))));
        assert!(valid_image_id(&format!("sha256:{}", "a".repeat(64))));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn private_snapshot_masks_secret_files_and_their_hardlink_aliases() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let workspace = tempfile::tempdir().expect("workspace");
        let cache = tempfile::tempdir().expect("cache");
        let source = workspace.path().join(".env");
        std::fs::write(&source, "API_KEY=secret").expect("secret file");
        let alias = workspace.path().join("notes.txt");
        std::fs::hard_link(&source, &alias).expect("hard-link secret alias");
        let ordinary = workspace.path().join("README.md");
        std::fs::write(&ordinary, "visible").expect("ordinary file");

        let snapshot = workspace_snapshot(workspace.path(), cache.path()).expect("snapshot");

        assert!(!snapshot.root.join(".env").exists());
        assert!(!snapshot.root.join("notes.txt").exists());
        assert_eq!(
            std::fs::read_to_string(snapshot.root.join("README.md")).expect("visible copy"),
            "visible"
        );
        assert_eq!(
            std::fs::metadata(&snapshot.root).expect("snapshot metadata").permissions().mode()
                & 0o777,
            0o555
        );
        assert_eq!(
            std::fs::metadata(snapshot.root.join("README.md"))
                .expect("file metadata")
                .permissions()
                .mode()
                & 0o777,
            0o444
        );
        assert!(std::fs::metadata(source).expect("source metadata").nlink() > 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn private_snapshot_rejects_symlinks_that_escape_the_workspace() {
        use std::os::unix::fs::symlink;

        let workspace = tempfile::tempdir().expect("workspace");
        let outside = tempfile::tempdir().expect("outside directory");
        let cache = tempfile::tempdir().expect("cache");
        std::fs::write(outside.path().join("outside.txt"), "outside").expect("outside file");
        symlink(outside.path(), workspace.path().join("external"))
            .expect("external directory symlink");

        let error = workspace_snapshot(workspace.path(), cache.path())
            .err()
            .expect("external symlink must be rejected");

        assert!(error.contains("symlink escapes the session folder"));
    }
}
