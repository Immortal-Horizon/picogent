//! Rootless Podman route for the Neurust container sandbox tool.
//!
//! Runtime calls stay in the daemon. The model supplies code and a language,
//! never container flags, mounts, images to pull, or runtime arguments.

use crate::worker_sandbox::ContainerWorkspacePlan;
#[cfg(target_os = "linux")]
use crate::worker_sandbox::WorkspaceGrant;
#[cfg(target_os = "linux")]
use crate::worker_sandbox::validate_workspace_origin_mount;
#[cfg(target_os = "linux")]
use neurust::tool::ApprovedExternalPath;
#[cfg(target_os = "linux")]
use neurust::tool::worker::WorkspaceAccess;
use neurust::tool::{ContainerRunRequest, ToolExecutionCapabilities};
#[cfg(target_os = "linux")]
use neurust::tool::{ToolContext, ToolOutput};
use serde_json::Value;
#[cfg(target_os = "linux")]
use std::collections::HashMap;
use std::path::Path;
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
const CONTAINER_PROXY_PATH: &str = "/run/picogent/sandbox-proxy";
const CONTAINER_BROKER_PATH: &str = "/run/picogent/egress.sock";
#[cfg(target_os = "linux")]
const MAX_OUTPUT_BYTES: usize = 64 * 1024;
#[cfg(target_os = "linux")]
const MAX_INSPECT_BYTES: usize = 1024 * 1024;
#[cfg(target_os = "linux")]
const MAX_ORPHAN_IDS_BYTES: usize = 256 * 1024;
#[cfg(target_os = "linux")]
const MAX_ORPHAN_CONTAINERS: usize = 4096;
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
    let (mut memory_bytes, mut process_count) = match &capabilities.task_policy {
        Some(policy) => {
            let grant =
                policy.tools.iter().find(|grant| grant.name == "sandbox").ok_or_else(|| {
                    "scheduled sandbox calls require an explicit tool resource grant".to_owned()
                })?;
            (grant.memory_bytes, grant.process_count)
        }
        None => (INTERACTIVE_MEMORY_BYTES, INTERACTIVE_PROCESS_COUNT),
    };
    if let Some(maximum) = capabilities.system_tool_ceiling.max_memory_bytes {
        memory_bytes = memory_bytes.min(maximum);
    }
    if let Some(maximum) = capabilities.system_tool_ceiling.max_process_count {
        process_count = process_count.min(maximum);
    }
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

#[cfg(target_os = "linux")]
fn append_cleanup_error(primary: String, operation: &str, cleanup: Result<(), String>) -> String {
    match cleanup {
        Ok(()) => primary,
        Err(error) => format!("{primary}; {operation}: {error}"),
    }
}

fn validate_egress_process_limit(process_count: u32, egress_enabled: bool) -> Result<(), String> {
    if egress_enabled && process_count < 2 {
        return Err(
            "network-enabled sandbox calls require process_count of at least 2 for the proxy and command"
                .into(),
        );
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn container_egress_policy(
    capabilities: &ToolExecutionCapabilities,
    requested: bool,
) -> Result<Option<neurust::permission::ToolAccessPolicy>, String> {
    if !requested {
        return Ok(None);
    }
    let mut policy = capabilities.egress_policy("sandbox");
    policy.egress.retain(|grant| grant.tool == "sandbox" && !grant.ports.is_empty());
    if policy.egress.is_empty() {
        return Err(
            "sandbox network access requires an admitted session or task host/port grant".into()
        );
    }
    Ok(Some(policy))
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

struct ContainerEgress {
    helper_path: PathBuf,
    broker_socket: PathBuf,
    execution_id: String,
    fence_generation: u64,
}

#[cfg(target_os = "linux")]
fn verified_proxy_helper() -> Result<PathBuf, String> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let executable = std::env::current_exe()
        .map_err(|error| format!("cannot locate Picogent executable: {error}"))?;
    let parent = executable
        .parent()
        .ok_or_else(|| "Picogent executable has no parent directory".to_owned())?;
    let helper_name = "picogent-sandbox-proxy";
    let mut candidates = vec![parent.join(helper_name)];
    // Cargo places unit-test executables in `target/<profile>/deps` while
    // sibling binaries, including the proxy helper, live one directory up.
    if parent.file_name() == Some(std::ffi::OsStr::new("deps")) {
        if let Some(profile_directory) = parent.parent() {
            candidates.push(profile_directory.join(helper_name));
        }
    }
    let path = candidates
        .into_iter()
        .find(|candidate| candidate.is_file())
        .ok_or_else(|| "cannot locate sandbox proxy helper beside Picogent".to_owned())?
        .canonicalize()
        .map_err(|error| format!("cannot resolve sandbox proxy helper: {error}"))?;
    let metadata = std::fs::metadata(&path)
        .map_err(|error| format!("cannot inspect sandbox proxy helper: {error}"))?;
    let mode = metadata.permissions().mode();
    if !metadata.is_file()
        || (metadata.uid() != 0 && metadata.uid() != current_effective_uid())
        || mode & 0o111 == 0
        || mode & 0o022 != 0
    {
        return Err("sandbox proxy helper is not a trusted executable".into());
    }
    Ok(path)
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
fn current_effective_uid() -> u32 {
    // SAFETY: geteuid has no preconditions and returns the caller's effective UID.
    unsafe { libc::geteuid() }
}

fn create_args(
    image_id: &str,
    workspace: &ContainerWorkspacePlan,
    name: &str,
    limits: ResourceLimits,
    language: &str,
    argv: &[String],
    egress: Option<&ContainerEgress>,
) -> Result<Vec<String>, String> {
    if !valid_image_id(image_id) {
        return Err("container runtime did not return an immutable image ID".into());
    }
    let root_mount = mount_source(&workspace.root, "/workspace", workspace.writable)?;
    #[cfg(target_os = "linux")]
    validate_workspace_origin_mount(&workspace.root)?;
    #[cfg(target_os = "linux")]
    let workspace_origin = workspace
        .root
        .to_str()
        .ok_or_else(|| "canonical workspace path is not valid UTF-8".to_owned())?;
    #[cfg(target_os = "linux")]
    let origin_mount = mount_source(&workspace.root, workspace_origin, workspace.writable)?;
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
    let memory_swap_bytes = limits
        .memory_bytes
        .checked_mul(2)
        .ok_or_else(|| "sandbox memory-plus-swap ceiling overflows".to_owned())?;

    let entrypoint = egress.map_or(argv[0].as_str(), |_| CONTAINER_PROXY_PATH);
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
        "--memory-swap".into(),
        format!("{memory_swap_bytes}b"),
        "--cpus=1".into(),
        "--tmpfs".into(),
        "/tmp:rw,noexec,nosuid,nodev,size=64m".into(),
        "--shm-size=64m".into(),
        "--userns=keep-id:uid=65534,gid=65534".into(),
        "--user".into(),
        "65534:65534".into(),
        "--volume".into(),
        root_mount,
        "--workdir".into(),
        "/workspace".into(),
        "--entrypoint".into(),
        entrypoint.into(),
    ];
    #[cfg(target_os = "linux")]
    args.extend(["--volume".into(), origin_mount]);
    for (source, destination) in &workspace.external_mounts {
        let destination = destination
            .to_str()
            .ok_or_else(|| "approved external mount path is not valid UTF-8".to_owned())?;
        args.push("--volume".into());
        args.push(mount_source(source, destination, workspace.writable)?);
        if source.to_str() != Some(destination) {
            args.push("--volume".into());
            args.push(mount_source(
                source,
                source
                    .to_str()
                    .ok_or_else(|| "approved external source path is not valid UTF-8".to_owned())?,
                workspace.writable,
            )?);
        }
        #[cfg(target_os = "linux")]
        {
            let origin_destination =
                workspace_origin_destination(&workspace.root, Path::new(destination))?;
            args.push("--volume".into());
            args.push(mount_source(source, &origin_destination, workspace.writable)?);
        }
    }
    for secret in &workspace.secret_masks {
        let destination =
            secret.to_str().ok_or_else(|| "secret mask path is not valid UTF-8".to_owned())?;
        let workspace_alias = destination.starts_with("/workspace/");
        let external_alias = workspace.external_mounts.iter().any(|(source, _)| {
            if source.is_file() { secret == source } else { secret.starts_with(source) }
        });
        if !workspace_alias && !external_alias {
            return Err("secret mask is outside admitted workspace and external roots".into());
        }
        args.push("--volume".into());
        args.push(mount_source(Path::new("/dev/null"), destination, false)?);
        #[cfg(target_os = "linux")]
        if workspace_alias {
            let origin_destination = workspace_origin_destination(&workspace.root, secret)?;
            args.push("--volume".into());
            args.push(mount_source(Path::new("/dev/null"), &origin_destination, false)?);
        }
    }
    if let Some(egress) = egress {
        args.push("--volume".into());
        args.push(mount_source(&egress.helper_path, CONTAINER_PROXY_PATH, false)?);
        args.push("--volume".into());
        args.push(mount_source(&egress.broker_socket, CONTAINER_BROKER_PATH, false)?);
    }
    args.push(image_id.into());
    if let Some(egress) = egress {
        args.extend([
            "--broker".into(),
            CONTAINER_BROKER_PATH.into(),
            "--execution-id".into(),
            egress.execution_id.clone(),
            "--fence-generation".into(),
            egress.fence_generation.to_string(),
            "--".into(),
        ]);
        args.extend(argv.iter().cloned());
    } else {
        args.extend(argv.iter().skip(1).cloned());
    }
    Ok(args)
}

#[cfg(target_os = "linux")]
fn workspace_origin_destination(
    origin: &Path,
    workspace_destination: &Path,
) -> Result<String, String> {
    let relative = workspace_destination
        .strip_prefix("/workspace")
        .map_err(|_| "workspace alias mount is outside /workspace".to_owned())?;
    if relative.as_os_str().is_empty()
        || relative
            .components()
            .any(|component| !matches!(component, std::path::Component::Normal(_)))
    {
        return Err("workspace alias mount path is not normalized".into());
    }
    origin
        .join(relative)
        .to_str()
        .map(str::to_owned)
        .ok_or_else(|| "canonical workspace alias path is not valid UTF-8".to_owned())
}

fn mount_source(source: &Path, destination: &str, writable: bool) -> Result<String, String> {
    let source =
        source.to_str().ok_or_else(|| "sandbox mount source path is not valid UTF-8".to_owned())?;
    if source.contains(':')
        || source.contains(',')
        || !destination.starts_with('/')
        || destination.contains(':')
        || destination.contains(',')
        || destination.split('/').any(|component| matches!(component, "." | ".."))
    {
        return Err("sandbox mount path contains an invalid container-mount component".into());
    }
    Ok(format!("{source}:{destination}:{}", if writable { "rw" } else { "ro" }))
}

fn verify_inspect(
    value: &Value,
    name: &str,
    workspace: &ContainerWorkspacePlan,
    egress: Option<&ContainerEgress>,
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
    // Rootless Podman does not report keep-id in UsernsMode; create_args pins
    // that option and this inspection verifies the effective container user.
    let empty_or_null_array = |field: &str| match host.get(field) {
        None | Some(Value::Null) => true,
        Some(Value::Array(values)) => values.is_empty(),
        Some(_) => false,
    };
    let namespace_is_private = |field: &str| match host.get(field) {
        None | Some(Value::Null) => true,
        Some(Value::String(mode)) => mode.is_empty() || mode == "private",
        Some(_) => false,
    };
    let memory = host.get("Memory").and_then(Value::as_u64);
    let memory_swap = host.get("MemorySwap").and_then(Value::as_i64);
    let expected_memory_swap =
        limits.memory_bytes.checked_mul(2).and_then(|bytes| i64::try_from(bytes).ok());
    let nano_cpus = host.get("NanoCpus").and_then(Value::as_i64);
    let pids = host.get("PidsLimit").and_then(Value::as_i64);
    let cgroups = host.get("Cgroups").and_then(Value::as_str);
    let network = host.get("NetworkMode").and_then(Value::as_str);
    let readonly = host.get("ReadonlyRootfs").and_then(Value::as_bool);
    let cap_drop = host.get("CapDrop").and_then(Value::as_array);
    let security = host.get("SecurityOpt").and_then(Value::as_array);
    let shm_size = host.get("ShmSize").and_then(Value::as_u64);
    let tmpfs_policy =
        host.get("Tmpfs").and_then(|value| value.get("/tmp")).and_then(Value::as_str).is_some_and(
            |value| {
                let options = value.split(',').collect::<Vec<_>>();
                let unique = options.iter().copied().collect::<std::collections::HashSet<_>>();
                ["rw", "noexec", "nosuid", "nodev", "size=64m"]
                    .into_iter()
                    .all(|required| unique.contains(required))
                    && !["ro", "exec", "suid", "dev"]
                        .into_iter()
                        .any(|forbidden| unique.contains(forbidden))
                    && options.iter().filter(|option| option.starts_with("size=")).count() == 1
            },
        );
    if memory != Some((limits.memory_bytes / (1024 * 1024)) * 1024 * 1024)
        || memory_swap != expected_memory_swap
        || nano_cpus != Some(1_000_000_000)
        || pids != Some(i64::from(limits.process_count))
        || cgroups != Some("default")
        || network != Some("none")
        || readonly != Some(true)
        || host.get("Privileged").and_then(Value::as_bool) != Some(false)
        || !empty_or_null_array("CapAdd")
        || !empty_or_null_array("Devices")
        || !empty_or_null_array("DeviceRequests")
        || !empty_or_null_array("DeviceCgroupRules")
        || !namespace_is_private("PidMode")
        || !namespace_is_private("IpcMode")
        || !namespace_is_private("UTSMode")
        || !namespace_is_private("CgroupMode")
        || shm_size != Some(64 * 1024 * 1024)
        || !tmpfs_policy
        || !cap_drop.is_some_and(|values| values.iter().any(|value| value.as_str() == Some("ALL")))
        || !security.is_some_and(|values| {
            values.len() == 1 && values[0].as_str() == Some("no-new-privileges")
        })
    {
        return Err(
                "Podman did not apply the required network, filesystem, identity, capability, or resource limits"
                .into(),
        );
    }
    if container.get("Name").and_then(Value::as_str) != Some(name) {
        return Err("Podman inspected a different container than Picogent created".into());
    }
    let mounts = container
        .get("Mounts")
        .and_then(Value::as_array)
        .ok_or_else(|| "Podman inspect omitted container mounts".to_owned())?;
    #[cfg(target_os = "linux")]
    validate_workspace_origin_mount(&workspace.root)?;
    #[cfg(target_os = "linux")]
    let workspace_origin = workspace
        .root
        .to_str()
        .ok_or_else(|| "canonical workspace path is not valid UTF-8".to_owned())?;
    let mut expected_mounts: Vec<(PathBuf, PathBuf, bool)> =
        Vec::with_capacity(1 + workspace.external_mounts.len() + workspace.secret_masks.len());
    expected_mounts.push((workspace.root.clone(), PathBuf::from("/workspace"), workspace.writable));
    #[cfg(target_os = "linux")]
    expected_mounts.push((
        workspace.root.clone(),
        PathBuf::from(workspace_origin),
        workspace.writable,
    ));
    expected_mounts.extend(
        workspace
            .external_mounts
            .iter()
            .map(|(source, destination)| (source.clone(), destination.clone(), workspace.writable)),
    );
    expected_mounts.extend(workspace.external_mounts.iter().filter_map(|(source, destination)| {
        (source != destination).then_some((source.clone(), source.clone(), workspace.writable))
    }));
    #[cfg(target_os = "linux")]
    for (source, destination) in &workspace.external_mounts {
        let alias = workspace_origin_destination(&workspace.root, destination)?;
        expected_mounts.push((source.clone(), PathBuf::from(alias), workspace.writable));
    }
    expected_mounts.extend(
        workspace
            .secret_masks
            .iter()
            .map(|destination| (PathBuf::from("/dev/null"), destination.clone(), false)),
    );
    #[cfg(target_os = "linux")]
    for destination in workspace.secret_masks.iter().filter(|path| path.starts_with("/workspace/"))
    {
        let alias = workspace_origin_destination(&workspace.root, destination)?;
        expected_mounts.push((PathBuf::from("/dev/null"), PathBuf::from(alias), false));
    }
    if let Some(egress) = egress {
        expected_mounts.push((
            egress.helper_path.clone(),
            PathBuf::from(CONTAINER_PROXY_PATH),
            false,
        ));
        expected_mounts.push((
            egress.broker_socket.clone(),
            PathBuf::from(CONTAINER_BROKER_PATH),
            false,
        ));
    }

    let mut seen_mounts = std::collections::HashSet::new();
    for mount in mounts {
        let destination = mount
            .get("Destination")
            .and_then(Value::as_str)
            .ok_or_else(|| "Podman returned a mount without a destination".to_owned())?;
        if !expected_mounts.iter().any(|(_, expected, _)| expected.to_str() == Some(destination)) {
            let host_configured_tmpfs = destination == "/tmp"
                && mount.get("Type").and_then(Value::as_str) == Some("tmpfs")
                && host
                    .get("Tmpfs")
                    .and_then(|value| value.get("/tmp"))
                    .and_then(Value::as_str)
                    .is_some_and(|value| {
                        value.contains("rw")
                            && value.contains("noexec")
                            && value.contains("nosuid")
                            && value.contains("size=64m")
                    });
            let default_shm = destination == "/dev/shm"
                && mount.get("Type").and_then(Value::as_str) == Some("tmpfs");
            if (host_configured_tmpfs || default_shm)
                && mount.get("RW").and_then(Value::as_bool) == Some(true)
            {
                continue;
            }
            return Err(format!("Podman added an unapproved container mount at {destination}"));
        }
        if !seen_mounts.insert(destination.to_owned()) {
            return Err(format!("Podman mounted {destination} more than once"));
        }
        if mount.get("Type").and_then(Value::as_str) != Some("bind") {
            return Err(format!("Podman used an unexpected mount type at {destination}"));
        }
    }
    for (source, destination, writable) in &expected_mounts {
        let destination = destination
            .to_str()
            .ok_or_else(|| "sandbox mount destination is not valid UTF-8".to_owned())?;
        if !seen_mounts.contains(destination) {
            return Err(format!("Podman omitted the admitted mount at {destination}"));
        }
        let source = source
            .canonicalize()
            .map_err(|error| format!("cannot recheck sandbox mount source: {error}"))?;
        if !mounts.iter().any(|mount| {
            mount.get("Destination").and_then(Value::as_str) == Some(destination)
                && mount.get("RW").and_then(Value::as_bool) == Some(*writable)
                && mount.get("Type").and_then(Value::as_str) == Some("bind")
                && mount
                    .get("Source")
                    .and_then(Value::as_str)
                    .is_some_and(|value| Path::new(value) == source)
        }) {
            return Err(format!(
                "Podman did not verify the admitted workspace mount at {destination}"
            ));
        }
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
        let mut retained = Vec::new();
        for container in active {
            if let Err(error) = cleanup_container(&container).await {
                failures.push(error);
                retained.push(container);
            }
        }
        if !retained.is_empty() {
            let mut active = self.active.lock().await;
            for container in retained {
                active.insert(container.name.clone(), container);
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
        if result.is_ok() {
            self.registry.remove(&self.active.name).await;
            self.armed = false;
        }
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
                match cleanup_container(&active).await {
                    Ok(()) => registry.remove(&active.name).await,
                    Err(error) => tracing::error!(
                        target: "picogent::sandbox",
                        container = %active.name,
                        %error,
                        "container cleanup failed; retained for daemon shutdown recovery"
                    ),
                }
            });
        }
    }
}

#[cfg(target_os = "linux")]
struct ContainerBrokerLease {
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<Result<(), String>>>,
}

#[cfg(target_os = "linux")]
impl ContainerBrokerLease {
    fn start(
        endpoint: &mut crate::worker_executor::BrokerEndpoint,
        policy: neurust::permission::ToolAccessPolicy,
        execution_id: String,
        fence_generation: u64,
    ) -> Result<Self, String> {
        let listener = endpoint
            .listener
            .take()
            .ok_or_else(|| "container egress broker was already started".to_owned())?;
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(crate::worker_executor::serve_broker(
            listener,
            policy,
            "sandbox".to_owned(),
            execution_id,
            fence_generation,
            stopped,
        ));
        Ok(Self { stop: Some(stop), task: Some(task) })
    }

    async fn stop(&mut self) -> Result<(), String> {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(task) = self.task.take() {
            task.await.map_err(|error| {
                format!("container egress broker stopped unexpectedly: {error}")
            })??;
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
async fn cleanup_active_container(
    lease: &mut ContainerLease,
    broker: Option<&mut ContainerBrokerLease>,
) -> Result<(), String> {
    let mut failures = Vec::new();
    if let Some(broker) = broker
        && let Err(error) = broker.stop().await
    {
        failures.push(format!("container egress broker cleanup failed: {error}"));
    }
    if let Err(error) = lease.cleanup().await {
        failures.push(format!("container cleanup failed: {error}"));
    }
    if failures.is_empty() { Ok(()) } else { Err(failures.join("; ")) }
}

#[cfg(target_os = "linux")]
impl Drop for ContainerBrokerLease {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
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
async fn terminate_podman_child(child: &mut tokio::process::Child) -> Result<(), String> {
    let kill_error = child.start_kill().err();
    match tokio::time::timeout(Duration::from_secs(2), child.wait()).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(wait_error)) => Err(match kill_error {
            Some(kill_error) => format!(
                "cannot reap rootless Podman after termination request ({kill_error}): {wait_error}"
            ),
            None => format!("cannot reap rootless Podman: {wait_error}"),
        }),
        Err(_) => Err("rootless Podman did not exit after termination request".to_owned()),
    }
}

#[cfg(target_os = "linux")]
async fn bounded_output(
    runtime: &Path,
    home: &Path,
    args: &[String],
    timeout: Duration,
) -> Result<std::process::Output, String> {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut child = podman_command(runtime, home)
        .args(args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|error| format!("cannot run rootless Podman: {error}"))?;
    let Some(stdout) = child.stdout.take() else {
        let cleanup = terminate_podman_child(&mut child).await;
        return Err(append_cleanup_error(
            "Podman stdout was not piped".to_owned(),
            "Podman command cleanup failed",
            cleanup,
        ));
    };
    let Some(stderr) = child.stderr.take() else {
        let cleanup = terminate_podman_child(&mut child).await;
        return Err(append_cleanup_error(
            "Podman stderr was not piped".to_owned(),
            "Podman command cleanup failed",
            cleanup,
        ));
    };
    let mut stdout_task = tokio::spawn(read_capped(stdout, MAX_INSPECT_BYTES));
    let mut stderr_task = tokio::spawn(read_capped(stderr, MAX_INSPECT_BYTES));
    let status = match tokio::time::timeout_at(deadline, child.wait()).await {
        Ok(Ok(status)) => status,
        Ok(Err(error)) => {
            stdout_task.abort();
            stderr_task.abort();
            let cleanup = terminate_podman_child(&mut child).await;
            return Err(append_cleanup_error(
                format!("cannot wait for rootless Podman: {error}"),
                "Podman command cleanup failed",
                cleanup,
            ));
        }
        Err(_) => {
            stdout_task.abort();
            stderr_task.abort();
            let cleanup = terminate_podman_child(&mut child).await;
            return Err(append_cleanup_error(
                "Podman command timed out".to_owned(),
                "Podman command cleanup failed",
                cleanup,
            ));
        }
    };
    let drained = tokio::time::timeout_at(deadline, async {
        let stdout = (&mut stdout_task)
            .await
            .map_err(|error| format!("cannot read Podman stdout: {error}"))?;
        let stderr = (&mut stderr_task)
            .await
            .map_err(|error| format!("cannot read Podman stderr: {error}"))?;
        Ok::<_, String>((stdout, stderr))
    })
    .await;
    let ((stdout, stdout_truncated), (stderr, stderr_truncated)) = match drained {
        Ok(Ok(output)) => output,
        Ok(Err(error)) => {
            stdout_task.abort();
            stderr_task.abort();
            return Err(error);
        }
        Err(_) => {
            stdout_task.abort();
            stderr_task.abort();
            return Err("Podman output streams did not close before the command timeout".to_owned());
        }
    };
    if stdout_truncated || stderr_truncated {
        return Err("Podman output exceeded the 1 MiB command limit".to_owned());
    }
    Ok(std::process::Output { status, stdout: stdout.into_bytes(), stderr: stderr.into_bytes() })
}

#[cfg(target_os = "linux")]
async fn verified_runtime(request: &ContainerRunRequest, home: &Path) -> Result<PathBuf, String> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    if current_effective_uid() == 0 {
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
        || metadata.uid() != 0 && metadata.uid() != current_effective_uid()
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
        ["cpu", "memory", "pids"]
            .into_iter()
            .all(|required| controllers.iter().any(|value| value.as_str() == Some(required)))
    });
    if rootless != Some(true) || cgroup_version != Some("v2") || !has_required_controllers {
        return Err(
            "Podman must verify rootless mode with cgroup v2 cpu, memory, and pids controllers"
                .into(),
        );
    }
    Ok(runtime)
}

/// Stop containers left behind by a daemon crash before accepting new work.
/// The daemon lock ensures there is no other Picogent coordinator for this
/// identity while the label query and cleanup run.
#[cfg(target_os = "linux")]
pub(crate) async fn recover_orphaned_containers(home: &Path) -> Result<usize, String> {
    let runtime = match crate::worker_sandbox::find_executable("podman") {
        Ok(runtime) => runtime.canonicalize().map_err(|error| {
            format!("cannot resolve Podman executable for container recovery: {error}")
        })?,
        Err(error) if error.starts_with("executable `podman` was not found") => return Ok(0),
        Err(error) => return Err(error),
    };
    // Picogent never creates rootful containers. Do not inspect or remove
    // containers from a root-owned Podman store when the daemon runs as root.
    if current_effective_uid() == 0 {
        return Ok(0);
    }
    recover_orphaned_containers_with_runtime(&runtime, home).await
}

#[cfg(target_os = "linux")]
async fn recover_orphaned_containers_with_runtime(
    runtime: &Path,
    home: &Path,
) -> Result<usize, String> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let metadata = std::fs::metadata(runtime)
        .map_err(|error| format!("cannot inspect Podman executable for recovery: {error}"))?;
    if !metadata.is_file()
        || metadata.permissions().mode() & 0o022 != 0
        || metadata.uid() != 0 && metadata.uid() != current_effective_uid()
    {
        return Err("Podman executable for container recovery is not trusted".to_owned());
    }

    let list_args = vec![
        "--remote=false".into(),
        "ps".into(),
        "--all".into(),
        "--filter".into(),
        "label=io.picogent.sandbox=true".into(),
        "--quiet".into(),
    ];
    let listed = bounded_output(runtime, home, &list_args, COMMAND_TIMEOUT).await?;
    if !listed.status.success() {
        return Err(format!(
            "cannot list orphaned Picogent containers: {}",
            String::from_utf8_lossy(&listed.stderr).trim()
        ));
    }
    if listed.stdout.len() > MAX_ORPHAN_IDS_BYTES {
        return Err("orphaned container list exceeds the recovery limit".to_owned());
    }
    let ids = parse_orphan_container_ids(&listed.stdout)?;
    if ids.is_empty() {
        return Ok(0);
    }
    if ids.len() > MAX_ORPHAN_CONTAINERS {
        return Err(format!(
            "found more than {MAX_ORPHAN_CONTAINERS} orphaned Picogent containers; refusing bulk cleanup"
        ));
    }

    let info_args = vec!["--remote=false".into(), "info".into(), "--format".into(), "json".into()];
    let output = bounded_output(runtime, home, &info_args, COMMAND_TIMEOUT).await?;
    if !output.status.success() {
        return Err(format!(
            "cannot verify rootless Podman before container recovery: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let info: Value = serde_json::from_slice(&output.stdout)
        .map_err(|_| "Podman returned invalid recovery information".to_owned())?;
    let rootless = info
        .get("host")
        .or_else(|| info.get("Host"))
        .and_then(|host| {
            host.pointer("/security/rootless").or_else(|| host.pointer("/Security/Rootless"))
        })
        .and_then(Value::as_bool);
    if rootless != Some(true) {
        return Err("refusing to recover containers outside rootless Podman".to_owned());
    }

    for chunk in ids.chunks(64) {
        let mut args = vec!["--remote=false".into(), "rm".into(), "--force".into()];
        args.extend(chunk.iter().cloned());
        let removed = bounded_output(runtime, home, &args, CLEANUP_TIMEOUT).await?;
        if !removed.status.success() {
            return Err(format!(
                "cannot stop orphaned Picogent containers: {}",
                String::from_utf8_lossy(&removed.stderr).trim()
            ));
        }
    }
    Ok(ids.len())
}

#[cfg(target_os = "linux")]
fn parse_orphan_container_ids(output: &[u8]) -> Result<Vec<String>, String> {
    use std::collections::HashSet;

    let text = std::str::from_utf8(output)
        .map_err(|_| "Podman returned non-UTF-8 orphan container IDs".to_owned())?;
    let mut ids = Vec::new();
    let mut seen = HashSet::new();
    for id in text.lines().map(str::trim).filter(|id| !id.is_empty()) {
        if !(12..=64).contains(&id.len()) || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err("Podman returned an invalid orphan container ID".to_owned());
        }
        if !seen.insert(id.to_owned()) {
            return Err("Podman returned a duplicate orphan container ID".to_owned());
        }
        ids.push(id.to_owned());
    }
    Ok(ids)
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
    workspace: &ContainerWorkspacePlan,
    egress: Option<&ContainerEgress>,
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
    verify_inspect(&value, &active.name, workspace, egress, limits)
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
fn validate_external_symlink_grants(
    workspace: &Path,
    approved: &[ApprovedExternalPath],
) -> Result<(), String> {
    const MAX_ENTRIES: usize = 250_000;
    const MAX_DEPTH: usize = 128;

    let root = workspace
        .canonicalize()
        .map_err(|error| format!("cannot resolve sandbox workspace: {error}"))?;
    let mut pending = vec![(root.clone(), PathBuf::new(), 0usize)];
    let mut expected = Vec::new();
    let mut visited = 0usize;
    while let Some((directory, relative, depth)) = pending.pop() {
        if depth > MAX_DEPTH {
            return Err(format!("sandbox workspace exceeds {MAX_DEPTH} directory levels"));
        }
        for entry in std::fs::read_dir(&directory)
            .map_err(|error| format!("cannot inspect workspace directory: {error}"))?
        {
            let entry = entry.map_err(|error| format!("cannot read workspace entry: {error}"))?;
            visited = visited.saturating_add(1);
            if visited > MAX_ENTRIES {
                return Err(format!("sandbox workspace exceeds {MAX_ENTRIES} entries"));
            }
            let path = entry.path();
            let child_relative = relative.join(entry.file_name());
            let metadata = std::fs::symlink_metadata(&path)
                .map_err(|error| format!("cannot inspect workspace entry: {error}"))?;
            if metadata.is_dir() {
                pending.push((path, child_relative, depth + 1));
            } else if metadata.file_type().is_symlink() {
                let target = path.canonicalize().map_err(|error| {
                    format!("cannot resolve workspace symlink {}; remove it or approve its target: {error}", path.display())
                })?;
                let target_metadata = std::fs::metadata(&target).map_err(|error| {
                    format!("cannot inspect workspace symlink target {}: {error}", path.display())
                })?;
                if !target_metadata.is_dir() && !target_metadata.is_file() {
                    return Err(format!(
                        "workspace symlink {} targets a special file that the container cannot mount",
                        path.display()
                    ));
                }
                if !target.starts_with(&root) {
                    let tool_path = Path::new("/workspace").join(&child_relative);
                    expected.push((target, tool_path));
                }
            } else if !metadata.is_file() {
                return Err(format!(
                    "workspace entry {} is a special file that the container cannot mount",
                    path.display()
                ));
            }
        }
    }
    expected.sort();
    let mut granted = Vec::with_capacity(approved.len());
    for grant in approved {
        let host_path = grant.host_path.canonicalize().map_err(|error| {
            format!(
                "cannot resolve approved external target {}: {error}",
                grant.host_path.display()
            )
        })?;
        granted.push((host_path, grant.tool_path.clone()));
    }
    granted.sort();
    if expected == granted {
        Ok(())
    } else {
        Err("workspace symlink targets changed or lack exact session approval".into())
    }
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
    let limits = resource_limits(&capabilities, &request)?;
    let broker_policy = container_egress_policy(&capabilities, request.network)?;
    validate_egress_process_limit(limits.process_count, broker_policy.is_some())?;
    let execution_id = format!("exec_{}", neurust::id::ascending());
    let mut broker_endpoint = if broker_policy.is_some() {
        Some(crate::worker_executor::create_broker_listener(&execution_id)?)
    } else {
        None
    };
    let egress = if let Some(endpoint) = broker_endpoint.as_ref() {
        Some(ContainerEgress {
            helper_path: verified_proxy_helper()?,
            broker_socket: endpoint.socket_path.clone(),
            execution_id: execution_id.clone(),
            fence_generation: capabilities.policy_generation.max(1),
        })
    } else {
        None
    };
    let home = context.identity.paths().home.clone();
    let runtime = verified_runtime(&request, &home).await?;
    let image_id = local_image_id(&runtime, &home, &request.image).await?;
    let workspace_access = if request.read_write_workspace {
        WorkspaceAccess::ReadWrite
    } else {
        WorkspaceAccess::ReadOnly
    };
    let workspace_grant = WorkspaceGrant::from_admitted_path(
        &context.workspace_root,
        workspace_access,
        &capabilities.approved_external_paths,
        &capabilities.sensitive_read_paths,
    )?;
    let workspace = workspace_grant.container_plan()?;
    validate_external_symlink_grants(&workspace.root, &capabilities.approved_external_paths)?;
    let name = container_name();
    let create = create_args(
        &image_id,
        &workspace,
        &name,
        limits,
        &request.language,
        &request.argv,
        egress.as_ref(),
    )?;
    if request.read_write_workspace {
        let external_paths = capabilities
            .approved_external_paths
            .iter()
            .map(|grant| grant.host_path.clone())
            .collect::<Vec<_>>();
        let hardlinks = neurust::tool::worker::hardlinked_write_approval_snapshot(
            tool,
            context,
            input,
            &external_paths,
        )?;
        verify_hardlink_approval(
            &hardlinks,
            &capabilities.approved_hardlink_paths,
            capabilities.allow_hardlink_writes,
        )?;
    }
    let active =
        ActiveContainer { name: name.clone(), runtime: runtime.clone(), home: home.clone() };
    registry.insert(active.clone()).await;
    let mut lease = ContainerLease { registry, active, armed: true };

    let created = match bounded_output(&runtime, &home, &create, COMMAND_TIMEOUT).await {
        Ok(created) => created,
        Err(error) => {
            let cleanup = lease.cleanup().await;
            return Err(append_cleanup_error(error, "container cleanup failed", cleanup));
        }
    };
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
    if let Err(error) = inspect_container(&lease.active, &workspace, egress.as_ref(), limits).await
    {
        let cleanup = lease.cleanup().await.err();
        return Err(match cleanup {
            Some(cleanup) => format!("{error}; container cleanup also failed: {cleanup}"),
            None => error,
        });
    }

    let mut broker = match (broker_endpoint.as_mut(), broker_policy) {
        (Some(endpoint), Some(policy)) => match ContainerBrokerLease::start(
            endpoint,
            policy,
            execution_id,
            capabilities.policy_generation.max(1),
        ) {
            Ok(broker) => Some(broker),
            Err(error) => {
                let cleanup = lease.cleanup().await;
                return Err(append_cleanup_error(error, "container cleanup failed", cleanup));
            }
        },
        (None, None) => None,
        _ => {
            let cleanup = lease.cleanup().await;
            return Err(append_cleanup_error(
                "container egress broker state is inconsistent".into(),
                "container cleanup failed",
                cleanup,
            ));
        }
    };

    let args = vec!["--remote=false".into(), "start".into(), "--attach".into(), name.clone()];
    let mut child = match podman_command(&runtime, &home)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            let cleanup = cleanup_active_container(&mut lease, broker.as_mut()).await;
            return Err(append_cleanup_error(
                format!("cannot start the admitted Podman container: {error}"),
                "cleanup failed",
                cleanup,
            ));
        }
    };
    let Some(stdout) = child.stdout.take() else {
        let child_cleanup = terminate_podman_child(&mut child).await;
        let container_cleanup = cleanup_active_container(&mut lease, broker.as_mut()).await;
        let error = append_cleanup_error(
            "Podman stdout was not piped".into(),
            "Podman process cleanup failed",
            child_cleanup,
        );
        return Err(append_cleanup_error(error, "container cleanup failed", container_cleanup));
    };
    let Some(stderr) = child.stderr.take() else {
        let child_cleanup = terminate_podman_child(&mut child).await;
        let container_cleanup = cleanup_active_container(&mut lease, broker.as_mut()).await;
        let error = append_cleanup_error(
            "Podman stderr was not piped".into(),
            "Podman process cleanup failed",
            child_cleanup,
        );
        return Err(append_cleanup_error(error, "container cleanup failed", container_cleanup));
    };
    let stdout_task = tokio::spawn(read_capped(stdout, MAX_OUTPUT_BYTES));
    let stderr_task = tokio::spawn(read_capped(stderr, MAX_OUTPUT_BYTES));
    let status = tokio::select! {
        result = child.wait() => match result {
            Ok(status) => status,
            Err(error) => {
                stdout_task.abort();
                stderr_task.abort();
                let child_cleanup = terminate_podman_child(&mut child).await;
                let container_cleanup = cleanup_active_container(&mut lease, broker.as_mut()).await;
                let error = append_cleanup_error(
                    format!("cannot wait for Podman: {error}"),
                    "Podman process cleanup failed",
                    child_cleanup,
                );
                return Err(append_cleanup_error(error, "container cleanup failed", container_cleanup));
            }
        },
        _ = tokio::time::sleep(limits.timeout) => {
            stdout_task.abort();
            stderr_task.abort();
            let child_cleanup = terminate_podman_child(&mut child).await;
            let container_cleanup = cleanup_active_container(&mut lease, broker.as_mut()).await;
            let error = append_cleanup_error(
                "sandbox execution timed out".into(),
                "Podman process cleanup failed",
                child_cleanup,
            );
            return Err(append_cleanup_error(error, "container cleanup failed", container_cleanup));
        }
        _ = wait_for_interrupt(context.interrupt.as_deref()) => {
            let interrupted = context.interrupt.as_deref().is_some_and(|flag| {
                flag.load(std::sync::atomic::Ordering::Relaxed)
            });
            if interrupted {
                stdout_task.abort();
                stderr_task.abort();
                let child_cleanup = terminate_podman_child(&mut child).await;
                let container_cleanup = cleanup_active_container(&mut lease, broker.as_mut()).await;
                let error = append_cleanup_error(
                    "sandbox execution was interrupted".into(),
                    "Podman process cleanup failed",
                    child_cleanup,
                );
                return Err(append_cleanup_error(error, "container cleanup failed", container_cleanup));
            }
            unreachable!("interrupt future returns only after the flag is set")
        }
    };
    let stdout = match stdout_task.await {
        Ok(output) => output,
        Err(error) => {
            stderr_task.abort();
            let cleanup = cleanup_active_container(&mut lease, broker.as_mut()).await;
            return Err(append_cleanup_error(
                error.to_string(),
                "container cleanup failed",
                cleanup,
            ));
        }
    };
    let stderr = match stderr_task.await {
        Ok(output) => output,
        Err(error) => {
            let cleanup = cleanup_active_container(&mut lease, broker.as_mut()).await;
            return Err(append_cleanup_error(
                error.to_string(),
                "container cleanup failed",
                cleanup,
            ));
        }
    };
    let (stdout, stdout_truncated) = stdout;
    let (stderr, stderr_truncated) = stderr;
    let broker_cleanup =
        if let Some(broker) = broker.as_mut() { broker.stop().await } else { Ok(()) };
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
    if let Err(error) = broker_cleanup {
        text.push_str(&format!("\n# egress broker cleanup failed\n{error}\n"));
        return Err(text);
    }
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
                "workspace": if workspace.writable { "admitted-live-read-write-mount" } else { "admitted-read-only-mount" },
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
    fn egress_proxy_and_command_must_fit_the_process_ceiling() {
        assert!(validate_egress_process_limit(1, true).is_err());
        assert!(validate_egress_process_limit(2, true).is_ok());
        assert!(validate_egress_process_limit(1, false).is_ok());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn sandbox_network_requires_destination_grants_and_workspace_writes_remain_admitted() {
        let capabilities = ToolExecutionCapabilities::default();
        let mut network = request();
        network.network = true;
        assert!(container_egress_policy(&capabilities, network.network).is_err());
        network.network = false;
        assert!(container_egress_policy(&capabilities, network.network).unwrap().is_none());
        let mut writable = request();
        writable.read_write_workspace = true;
        assert!(resource_limits(&capabilities, &writable).is_ok());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn bounded_output_reaps_the_podman_process_after_timeout() {
        let temporary = tempfile::tempdir().expect("temporary home");
        let error = bounded_output(
            Path::new("/bin/sleep"),
            temporary.path(),
            &["30".into()],
            Duration::from_millis(50),
        )
        .await
        .expect_err("sleep must exceed the command timeout");

        assert_eq!(error, "Podman command timed out");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn sandbox_egress_is_limited_to_its_admitted_destinations() {
        use neurust::permission::{EgressGrant, ToolAccessPolicy};

        let mut capabilities = ToolExecutionCapabilities {
            session_egress_allowlist: Some(vec![neurust::tool::NetworkDestination {
                host: "example.test".into(),
                port: 443,
            }]),
            ..Default::default()
        };
        let policy = container_egress_policy(&capabilities, true)
            .expect("session destination is admitted")
            .expect("network request has a policy");
        assert_eq!(policy.egress.len(), 1);
        assert_eq!(policy.egress[0].tool, "sandbox");
        assert_eq!(policy.egress[0].host, "example.test");
        assert_eq!(policy.egress[0].ports, [443]);

        capabilities.task_policy = Some(Arc::new(ToolAccessPolicy {
            egress: vec![
                EgressGrant {
                    tool: "sandbox".into(),
                    host: "task.example".into(),
                    ports: vec![8443],
                },
                EgressGrant {
                    tool: "browser".into(),
                    host: "browser.example".into(),
                    ports: vec![443],
                },
            ],
            ..Default::default()
        }));
        let policy = container_egress_policy(&capabilities, true)
            .expect("task destination is admitted")
            .expect("network request has a policy");
        assert_eq!(policy.egress.len(), 1);
        assert_eq!(policy.egress[0].host, "task.example");
        assert_eq!(policy.egress[0].ports, [8443]);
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
        let plan = ContainerWorkspacePlan {
            root: PathBuf::from("/tmp/private-workspace"),
            writable: false,
            external_mounts: Vec::new(),
            secret_masks: Vec::new(),
        };
        let args = create_args(
            &format!("sha256:{}", "a".repeat(64)),
            &plan,
            "picogent-sandbox-test",
            limits,
            "sh",
            &["/bin/sh".into(), "-c".into(), "echo one; echo two".into()],
            None,
        )
        .expect("safe create args");
        assert!(args.contains(&"--network=none".into()));
        assert!(args.contains(&"--read-only".into()));
        assert!(args.contains(&"--userns=keep-id:uid=65534,gid=65534".into()));
        assert!(args.contains(&"/tmp:rw,noexec,nosuid,nodev,size=64m".into()));
        assert!(args.contains(&"--shm-size=64m".into()));
        assert!(args.contains(&"--pull=never".into()));
        assert!(args.contains(&"--cap-drop=ALL".into()));
        assert!(args.contains(&"--security-opt=no-new-privileges".into()));
        assert!(args.contains(&"/tmp/private-workspace:/workspace:ro".into()));
        #[cfg(target_os = "linux")]
        assert!(args.contains(&"/tmp/private-workspace:/tmp/private-workspace:ro".into()));
        assert!(args.windows(2).any(|pair| pair == ["--entrypoint", "/bin/sh"]));
        assert!(args.windows(2).any(|pair| pair == ["--pids-limit", "16"]));
        assert!(args.windows(2).any(|pair| pair == ["--memory-swap", "1073741824b"]));
        assert!(args.iter().any(|argument| argument == "echo one; echo two"));
        assert!(
            create_args(
                &format!("sha256:{}", "a".repeat(64)),
                &plan,
                "picogent-sandbox-test",
                limits,
                "sh",
                &["/bin/bash".into(), "-c".into(), "echo unsafe".into()],
                None,
            )
            .is_err()
        );

        let writable_plan = ContainerWorkspacePlan { writable: true, ..plan };
        let writable_args = create_args(
            &format!("sha256:{}", "a".repeat(64)),
            &writable_plan,
            "picogent-sandbox-test",
            limits,
            "sh",
            &["/bin/sh".into(), "-c".into(), "printf ok".into()],
            None,
        )
        .expect("admitted writable mount");
        assert!(writable_args.contains(&"/tmp/private-workspace:/workspace:rw".into()));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn container_argv_mirrors_external_mounts_and_secret_masks_at_workspace_origin() {
        let external = tempfile::tempdir().expect("external mount source");
        let secret = external.path().join(".env");
        std::fs::write(&secret, b"secret").expect("external secret");
        let plan = ContainerWorkspacePlan {
            root: PathBuf::from("/tmp/private-workspace"),
            writable: true,
            external_mounts: vec![(
                external.path().to_path_buf(),
                PathBuf::from("/workspace/external"),
            )],
            secret_masks: vec![PathBuf::from("/workspace/.env"), secret.clone()],
        };
        let args = create_args(
            &format!("sha256:{}", "a".repeat(64)),
            &plan,
            "picogent-sandbox-test",
            ResourceLimits {
                memory_bytes: 512 * 1024 * 1024,
                process_count: 16,
                timeout: Duration::from_secs(30),
            },
            "sh",
            &["/bin/sh".into(), "-c".into(), "true".into()],
            None,
        )
        .expect("safe alias mounts");

        assert!(args.contains(&format!("{}:/workspace/external:rw", external.path().display())));
        assert!(args.contains(&format!(
            "{}:/tmp/private-workspace/external:rw",
            external.path().display()
        )));
        assert!(args.contains(&format!(
            "{}:{}:rw",
            external.path().display(),
            external.path().display()
        )));
        assert!(args.contains(&"/dev/null:/workspace/.env:ro".into()));
        assert!(args.contains(&"/dev/null:/tmp/private-workspace/.env:ro".into()));
        assert!(args.contains(&format!("/dev/null:{}:ro", secret.display())));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn networked_container_uses_only_the_fixed_proxy_and_broker_mounts() {
        let runtime = tempfile::tempdir().expect("runtime directory");
        let helper = runtime.path().join("picogent-sandbox-proxy");
        let socket = runtime.path().join("broker.sock");
        std::fs::write(&helper, b"helper").expect("helper placeholder");
        std::fs::write(&socket, b"socket placeholder").expect("socket placeholder");
        let egress = ContainerEgress {
            helper_path: helper,
            broker_socket: socket,
            execution_id: "exec_123".into(),
            fence_generation: 4,
        };
        let plan = ContainerWorkspacePlan {
            root: PathBuf::from("/tmp/private-workspace"),
            writable: false,
            external_mounts: Vec::new(),
            secret_masks: Vec::new(),
        };
        let args = create_args(
            &format!("sha256:{}", "a".repeat(64)),
            &plan,
            "picogent-sandbox-test",
            ResourceLimits {
                memory_bytes: 512 * 1024 * 1024,
                process_count: 16,
                timeout: Duration::from_secs(30),
            },
            "sh",
            &["/bin/sh".into(), "-c".into(), "echo one; echo two".into()],
            Some(&egress),
        )
        .expect("brokered create args");
        assert!(args.contains(&"--network=none".into()));
        assert!(args.contains(&format!(
            "{}:{}:ro",
            egress.helper_path.display(),
            CONTAINER_PROXY_PATH
        )));
        assert!(args.contains(&format!(
            "{}:{}:ro",
            egress.broker_socket.display(),
            CONTAINER_BROKER_PATH
        )));
        assert!(args.windows(2).any(|pair| pair == ["--entrypoint", CONTAINER_PROXY_PATH]));
        assert!(args.windows(2).any(|pair| pair == ["--execution-id", "exec_123"]));
        assert!(args.windows(2).any(|pair| pair == ["--fence-generation", "4"]));
        let image_position =
            args.iter().position(|argument| argument.starts_with("sha256:")).unwrap();
        assert!(args[..image_position].iter().any(|argument| argument == "--volume"));
        let command_tail = [
            "--broker",
            CONTAINER_BROKER_PATH,
            "--execution-id",
            "exec_123",
            "--fence-generation",
            "4",
            "--",
            "/bin/sh",
            "-c",
            "echo one; echo two",
        ]
        .map(str::to_owned);
        assert_eq!(&args[image_position + 1..], command_tail);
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
    fn orphan_container_ids_are_bounded_and_validated_before_cleanup() {
        assert_eq!(
            parse_orphan_container_ids(b"0123456789ab\nabcdef0123456789\n").expect("Podman IDs"),
            vec!["0123456789ab", "abcdef0123456789"]
        );
        assert!(parse_orphan_container_ids(b"--all\n").is_err());
        assert!(parse_orphan_container_ids(b"0123456789ab\n0123456789ab\n").is_err());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn failed_container_cleanup_remains_registered_for_shutdown_retry() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().expect("temporary directory");
        let runtime = directory.path().join("podman-failure");
        std::fs::write(&runtime, b"#!/bin/sh\nprintf 'runtime unavailable\\n' >&2\nexit 1\n")
            .expect("fake runtime");
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700))
            .expect("executable fake runtime");
        let active = ActiveContainer {
            name: "picogent-sandbox-test".into(),
            runtime,
            home: directory.path().to_path_buf(),
        };
        let registry = ContainerRegistry::default();
        registry.insert(active.clone()).await;

        let error = registry.shutdown().await.expect_err("cleanup failure");

        assert!(error.contains("runtime unavailable"));
        assert!(registry.active.lock().await.contains_key(&active.name));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn startup_recovery_removes_only_validated_rootless_container_ids() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().expect("temporary directory");
        let runtime = directory.path().join("mock-podman");
        let calls = directory.path().join("calls.log");
        let script = format!(
            "#!/bin/sh\ncase \"$*\" in\n  *\" ps --all \"*) printf '0123456789ab\\nabcdef0123456789\\n' ;;\n  *\" info \"*) printf '{{\"host\":{{\"security\":{{\"rootless\":true}}}}}}\\n' ;;\n  *\" rm --force \"*) for arg do printf '<%s>' \"$arg\"; done; printf '\\n' >> '{}' ;;\n  *) exit 20 ;;\nesac\n",
            calls.display()
        );
        std::fs::write(&runtime, script).expect("fake runtime");
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700))
            .expect("executable fake runtime");

        let removed = recover_orphaned_containers_with_runtime(&runtime, directory.path())
            .await
            .expect("recover stale containers");

        assert_eq!(removed, 2);
        let calls = std::fs::read_to_string(calls).expect("remove invocation");
        assert!(calls.contains("<0123456789ab>"));
        assert!(calls.contains("<abcdef0123456789>"));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires rootless Podman with delegated cpu/memory/pids cgroups and a local test image"]
    async fn rootless_podman_enforces_workspace_policy_and_brokered_http_egress() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let image = std::env::var("PICOGENT_PODMAN_TEST_IMAGE")
            .expect("set PICOGENT_PODMAN_TEST_IMAGE to a local image reference");
        let temporary = tempfile::tempdir().expect("temporary directory");
        let workspace = temporary.path().join("workspace");
        std::fs::create_dir(&workspace).expect("workspace");
        std::fs::write(workspace.join(".env"), "API_KEY=must-not-be-visible").expect("secret file");
        std::fs::write(workspace.join("visible.txt"), "visible").expect("visible file");

        let identity = Arc::new(neurust::identity::Identity::under(
            "picogent",
            env!("CARGO_PKG_VERSION"),
            temporary.path().join("state"),
            crate::paths::home(),
        ));
        let tool = neurust_tools::tool::sandbox::SandboxTool::new(neurust::config::SandboxConfig {
            runtime: Some("podman".into()),
            image,
            language: "sh".into(),
            timeout_ms: 30_000,
            ..Default::default()
        });
        let input = serde_json::json!({
            "code": "test \"$(/bin/busybox cat /workspace/visible.txt)\" = visible || exit 31; if printf x > /workspace/escape 2>/dev/null; then exit 32; fi; test ! -s /workspace/.env || exit 33; printf isolated",
            "network": false,
            "readWriteWorkspace": false,
            "timeout": 30_000
        });
        let request = tool.run_request(&input).expect("sandbox request");
        let context = ToolContext {
            workspace_fs: None,
            session_id: "ses_podman_integration".into(),
            message_id: "msg_podman_integration".into(),
            call_id: "call_podman_integration".into(),
            agent: neurust::agent::Agent::fallback(),
            cwd: workspace.clone(),
            workspace_root: workspace.clone(),
            bus: neurust::bus::Bus::new(16),
            permissions: None,
            subagent: None,
            interaction: None,
            interrupt: None,
            shell: None,
            identity,
        };

        let output = execute(
            &tool,
            &context,
            &input,
            request,
            ToolExecutionCapabilities::default(),
            Arc::new(ContainerRegistry::default()),
        )
        .await
        .expect("verified rootless Podman execution");

        assert_eq!(output.metadata["exitCode"], 0);
        assert_eq!(output.metadata["containment"]["network"], "none");
        assert_eq!(output.metadata["containment"]["rootfs"], "read-only");
        assert!(output.text.contains("isolated"));
        assert!(!workspace.join("escape").exists());

        let egress_listener = TcpListener::bind(("127.0.0.2", 0))
            .await
            .expect("local test endpoint binds on a distinct loopback address");
        let egress_address = egress_listener.local_addr().expect("test endpoint address");
        let endpoint = tokio::spawn(async move {
            let (mut stream, _) = egress_listener.accept().await.expect("proxy connects");
            let mut request = Vec::new();
            let mut byte = [0_u8; 1];
            while !request.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).await.expect("HTTP request header");
                request.push(byte[0]);
                assert!(request.len() < 16 * 1024, "request headers stay bounded");
            }
            assert!(request.starts_with(b"GET /broker-check HTTP/1."));
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\nbrokered-ok",
                )
                .await
                .expect("test response writes");
        });

        let network_input = serde_json::json!({
            "code": format!(
                "/bin/busybox wget -Y on -qO- http://{}:{}/broker-check",
                egress_address.ip(),
                egress_address.port(),
            ),
            "network": true,
            "readWriteWorkspace": false,
            "timeout": 30_000
        });
        let network_request = tool.run_request(&network_input).expect("network sandbox request");
        let capabilities = ToolExecutionCapabilities {
            session_egress_allowlist: Some(vec![neurust::tool::NetworkDestination {
                host: egress_address.ip().to_string(),
                port: egress_address.port(),
            }]),
            ..Default::default()
        };
        let network_output = execute(
            &tool,
            &context,
            &network_input,
            network_request,
            capabilities,
            Arc::new(ContainerRegistry::default()),
        )
        .await
        .expect("verified brokered HTTP execution");
        endpoint.await.expect("test endpoint completes");
        assert_eq!(network_output.metadata["exitCode"], 0);
        assert!(network_output.text.contains("brokered-ok"));
        assert_eq!(network_output.metadata["containment"]["network"], "none");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn container_workspace_plan_masks_secret_files_and_their_hardlink_aliases() {
        let workspace = tempfile::tempdir().expect("workspace");
        let source = workspace.path().join(".env");
        std::fs::write(&source, "API_KEY=secret").expect("secret file");
        let alias = workspace.path().join("notes.txt");
        std::fs::hard_link(&source, &alias).expect("hard-link secret alias");
        let ordinary = workspace.path().join("README.md");
        std::fs::write(&ordinary, "visible").expect("ordinary file");

        let plan = WorkspaceGrant::from_admitted_path(
            workspace.path(),
            WorkspaceAccess::ReadOnly,
            &[],
            &[],
        )
        .expect("workspace grant")
        .container_plan()
        .expect("container plan");

        assert!(plan.secret_masks.contains(&PathBuf::from("/workspace/.env")));
        assert!(plan.secret_masks.contains(&PathBuf::from("/workspace/notes.txt")));
        assert!(!plan.secret_masks.contains(&PathBuf::from("/workspace/README.md")));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn container_mounts_require_an_exact_grant_for_every_external_symlink() {
        use std::os::unix::fs::symlink;

        let workspace = tempfile::tempdir().expect("workspace");
        let outside = tempfile::tempdir().expect("outside directory");
        std::fs::write(outside.path().join("outside.txt"), "outside").expect("outside file");
        symlink(outside.path(), workspace.path().join("external"))
            .expect("external directory symlink");

        assert!(validate_external_symlink_grants(workspace.path(), &[]).is_err());
        let approved = vec![ApprovedExternalPath {
            host_path: outside.path().to_path_buf(),
            tool_path: PathBuf::from("/workspace/external"),
        }];
        validate_external_symlink_grants(workspace.path(), &approved)
            .expect("exact symlink approval");

        let plan = WorkspaceGrant::from_admitted_path(
            workspace.path(),
            WorkspaceAccess::ReadOnly,
            &approved,
            &[],
        )
        .expect("approved workspace grant")
        .container_plan()
        .expect("container plan");
        assert!(plan.external_mounts.iter().any(|(source, destination)| {
            source == &outside.path().canonicalize().expect("outside canonical path")
                && destination == Path::new("/workspace/external")
        }));
    }

    #[test]
    fn podman_inspection_must_match_the_admitted_workspace_access() {
        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::write(workspace.path().join(".env"), "secret").expect("secret file");
        let root = workspace.path().canonicalize().expect("canonical workspace");
        #[cfg(target_os = "linux")]
        let secret_masks = vec![PathBuf::from("/workspace/.env")];
        #[cfg(not(target_os = "linux"))]
        let secret_masks = Vec::new();
        let limits = ResourceLimits {
            memory_bytes: 512 * 1024 * 1024,
            process_count: 16,
            timeout: Duration::from_secs(30),
        };
        let container = |writable| {
            let mut mounts = vec![serde_json::json!({
                "Type": "bind",
                "Destination": "/workspace",
                "RW": writable,
                "Source": root.to_string_lossy()
            })];
            #[cfg(target_os = "linux")]
            mounts.push(serde_json::json!({
                "Type": "bind",
                "Destination": root.to_string_lossy(),
                "RW": writable,
                "Source": root.to_string_lossy()
            }));
            if !secret_masks.is_empty() {
                mounts.push(serde_json::json!({
                    "Type": "bind",
                    "Destination": "/workspace/.env",
                    "RW": false,
                    "Source": "/dev/null"
                }));
                #[cfg(target_os = "linux")]
                mounts.push(serde_json::json!({
                    "Type": "bind",
                    "Destination": root.join(".env").to_string_lossy(),
                    "RW": false,
                    "Source": "/dev/null"
                }));
            }
            serde_json::json!({
                "Name": "picogent-sandbox-test",
                "HostConfig": {
                    "Memory": limits.memory_bytes,
                    "MemorySwap": limits.memory_bytes * 2,
                    "NanoCpus": 1_000_000_000,
                    "PidsLimit": limits.process_count,
                    "Cgroups": "default",
                    "NetworkMode": "none",
                    "ReadonlyRootfs": true,
                    "UsernsMode": "",
                    "Privileged": false,
                    "ShmSize": 64 * 1024 * 1024,
                    "Tmpfs": {"/tmp": "rw,noexec,nosuid,nodev,size=64m"},
                    "CapDrop": ["ALL"],
                    "SecurityOpt": ["no-new-privileges"]
                },
                "Mounts": mounts,
                "Config": {"User": "65534:65534"}
            })
        };
        let readonly = ContainerWorkspacePlan {
            root: root.clone(),
            writable: false,
            external_mounts: Vec::new(),
            secret_masks: secret_masks.clone(),
        };
        let writable = ContainerWorkspacePlan { writable: true, ..readonly };

        verify_inspect(&container(false), "picogent-sandbox-test", &writable, None, limits)
            .expect_err("a read-only mount cannot satisfy an admitted write grant");
        verify_inspect(&container(true), "picogent-sandbox-test", &writable, None, limits)
            .expect("an admitted writable mount is accepted");

        #[cfg(target_os = "linux")]
        {
            let external = tempfile::tempdir().expect("external root");
            let external_secret = external.path().join(".env");
            std::fs::write(&external_secret, "external secret").expect("external secret file");
            let external_alias = PathBuf::from("/workspace/external");
            let external_origin_alias = root.join("external");
            let external_plan = ContainerWorkspacePlan {
                external_mounts: vec![(external.path().to_path_buf(), external_alias.clone())],
                secret_masks: vec![
                    PathBuf::from("/workspace/.env"),
                    external_alias.join(".env"),
                    external_secret.clone(),
                ],
                ..writable.clone()
            };
            let mut admitted_external = container(true);
            let mounts = admitted_external["Mounts"].as_array_mut().expect("mount list");
            for destination in
                [external_alias.as_path(), external_origin_alias.as_path(), external.path()]
            {
                mounts.push(serde_json::json!({
                    "Type": "bind",
                    "Destination": destination.to_string_lossy(),
                    "RW": true,
                    "Source": external.path().to_string_lossy()
                }));
            }
            for destination in [
                external_alias.join(".env"),
                external_origin_alias.join(".env"),
                external_secret.clone(),
            ] {
                mounts.push(serde_json::json!({
                    "Type": "bind",
                    "Destination": destination.to_string_lossy(),
                    "RW": false,
                    "Source": "/dev/null"
                }));
            }
            verify_inspect(
                &admitted_external,
                "picogent-sandbox-test",
                &external_plan,
                None,
                limits,
            )
            .expect("exact external root mounts and masks are accepted");

            let mut missing_canonical_source = admitted_external.clone();
            missing_canonical_source["Mounts"]
                .as_array_mut()
                .unwrap()
                .retain(|mount| mount["Destination"] != external.path().to_string_lossy().as_ref());
            verify_inspect(
                &missing_canonical_source,
                "picogent-sandbox-test",
                &external_plan,
                None,
                limits,
            )
            .expect_err("the canonical external source mount is required");

            let mut broader_parent = admitted_external;
            broader_parent["Mounts"].as_array_mut().unwrap().push(serde_json::json!({
                "Type": "bind",
                "Destination": external.path().parent().unwrap().join("unreviewed-parent").to_string_lossy(),
                "RW": true,
                "Source": external.path().parent().unwrap().to_string_lossy()
            }));
            verify_inspect(&broader_parent, "picogent-sandbox-test", &external_plan, None, limits)
                .expect_err("a parent mount exceeds the approved external root");

            let mut missing_origin = container(true);
            missing_origin["Mounts"]
                .as_array_mut()
                .expect("mount list")
                .retain(|mount| mount["Destination"] != root.to_string_lossy().as_ref());
            verify_inspect(&missing_origin, "picogent-sandbox-test", &writable, None, limits)
                .expect_err("the canonical workspace path must remain mounted");
        }

        let mut extra_mount = container(true);
        extra_mount["Mounts"].as_array_mut().expect("mount list").push(serde_json::json!({
            "Type": "bind",
            "Destination": "/host-data",
            "RW": false,
            "Source": "/home/user/private"
        }));
        verify_inspect(&extra_mount, "picogent-sandbox-test", &writable, None, limits)
            .expect_err("unexpected mounts are denied");

        let mut executable_tmpfs = container(true);
        executable_tmpfs["HostConfig"]["Tmpfs"]["/tmp"] =
            serde_json::Value::String("rw,exec,nosuid,nodev,size=64m".into());
        verify_inspect(&executable_tmpfs, "picogent-sandbox-test", &writable, None, limits)
            .expect_err("an executable temporary filesystem is denied");

        for (field, unsafe_value) in [
            ("Privileged", serde_json::json!(true)),
            ("NanoCpus", serde_json::json!(0)),
            ("MemorySwap", serde_json::json!(-1)),
            ("Cgroups", serde_json::json!("disabled")),
            ("CapAdd", serde_json::json!(["SYS_ADMIN"])),
            ("Devices", serde_json::json!([{"PathOnHost": "/dev/kvm"}])),
            ("DeviceRequests", serde_json::json!([{"Count": -1}])),
            ("DeviceCgroupRules", serde_json::json!(["c 10:200 rwm"])),
            ("PidMode", serde_json::json!("host")),
            ("PidMode", serde_json::json!("container:untrusted")),
            ("IpcMode", serde_json::json!("host")),
            ("UTSMode", serde_json::json!("host")),
            ("CgroupMode", serde_json::json!("host")),
            ("SecurityOpt", serde_json::json!(["no-new-privileges", "seccomp=unconfined"])),
        ] {
            let mut weakened = container(true);
            weakened["HostConfig"][field] = unsafe_value;
            verify_inspect(&weakened, "picogent-sandbox-test", &writable, None, limits)
                .unwrap_err();
        }
    }
}
