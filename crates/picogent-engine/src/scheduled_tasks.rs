//! Strict parsing for the per-user scheduled task configuration.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};

const MAX_CONFIG_BYTES: u64 = 1024 * 1024;
const MIN_SANDBOX_MEMORY_BYTES: u64 = 64 * 1024 * 1024;
const VERIFIED_SCHEDULED_TOOLS: &[&str] = &[
    "read",
    "glob",
    "grep",
    "write",
    "edit",
    "patch",
    "shell",
    "webfetch",
    "websearch",
    "sandbox",
];
#[cfg(any(target_os = "linux", windows))]
const VERIFIED_BROWSER_SCHEDULED_TOOLS: &[&str] = &["browser"];
#[cfg(any(target_os = "linux", windows))]
const VERIFIED_LSP_SCHEDULED_TOOLS: &[&str] =
    &["lsp_rust_analyzer", "lsp_clangd", "lsp_gopls", "lsp_pyright", "lsp_typescript"];
#[cfg(not(any(target_os = "freebsd", target_os = "openbsd")))]
const FREEBSD_CAPSICUM_SCHEDULED_TOOLS: &[&str] =
    &["read", "glob", "grep", "write", "edit", "patch"];

/// Whether a task grant names a tool with a verified isolated execution route.
#[must_use]
pub fn has_verified_scheduled_backend(name: &str) -> bool {
    VERIFIED_SCHEDULED_TOOLS.contains(&name)
        || verified_browser_scheduled_tool(name)
        || verified_lsp_scheduled_tool(name)
        || is_mcp_tool_name(name)
}

#[cfg(any(target_os = "linux", windows))]
fn verified_browser_scheduled_tool(name: &str) -> bool {
    VERIFIED_BROWSER_SCHEDULED_TOOLS.contains(&name)
}

#[cfg(not(any(target_os = "linux", windows)))]
fn verified_browser_scheduled_tool(_name: &str) -> bool {
    false
}

#[cfg(any(target_os = "linux", windows))]
fn verified_lsp_scheduled_tool(name: &str) -> bool {
    VERIFIED_LSP_SCHEDULED_TOOLS.contains(&name)
}

#[cfg(not(any(target_os = "linux", windows)))]
fn verified_lsp_scheduled_tool(_name: &str) -> bool {
    false
}

/// Whether a task can run with FreeBSD's weaker, filesystem-only Capsicum
/// profile. Network and process-count controls are unavailable there.
#[must_use]
pub fn supports_freebsd_capsicum_task(task: &TaskDefinition) -> bool {
    !task.policy.tools.is_empty()
        && task
            .policy
            .tools
            .iter()
            .all(|grant| is_bsd_filesystem_tool(&grant.name) && grant.egress.is_empty())
}

/// Whether a single tool grant is within the FreeBSD filesystem-only profile.
#[must_use]
pub fn is_bsd_filesystem_tool(name: &str) -> bool {
    #[cfg(any(target_os = "freebsd", target_os = "openbsd"))]
    {
        picogent_sandbox_bsd::is_bsd_filesystem_tool(name)
    }
    #[cfg(not(any(target_os = "freebsd", target_os = "openbsd")))]
    {
        FREEBSD_CAPSICUM_SCHEDULED_TOOLS.contains(&name)
    }
}

/// Whether a task fits OpenBSD's workspace-only pledge/unveil profile.
#[must_use]
pub fn supports_openbsd_pledge_task(task: &TaskDefinition) -> bool {
    !task.policy.tools.is_empty()
        && task.policy.tools.iter().all(|grant| {
            is_bsd_filesystem_tool(&grant.name)
                && grant.egress.is_empty()
                && grant.process_count == 1
        })
}

fn is_mcp_tool_name(name: &str) -> bool {
    let Some(namespaced) = name.strip_prefix("mcp__") else { return false };
    let Some((server, tool)) = namespaced.split_once("__") else { return false };
    !server.is_empty() && !tool.is_empty() && !name.chars().any(char::is_control)
}

#[derive(Clone, Debug)]
pub struct Candidate {
    pub path: PathBuf,
    pub config: TaskFile,
}

/// Read and validate one complete user-owned configuration candidate.
pub fn load(path: PathBuf) -> Result<Candidate, String> {
    let source = read_source(&path)?;
    from_source(path, &source)
}

pub(crate) fn read_source(path: &Path) -> Result<String, String> {
    let entry = match std::fs::symlink_metadata(path) {
        Ok(entry) => entry,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(String::new()),
        Err(error) => return Err(format!("cannot inspect {}: {error}", path.display())),
    };
    let target = if entry.is_symlink() {
        std::fs::metadata(path)
            .map_err(|error| format!("cannot resolve {}: {error}", path.display()))?
    } else {
        entry
    };
    if !target.is_file() {
        return Err(format!("{} must be a regular file", path.display()));
    }
    let file = std::fs::File::open(path)
        .map_err(|error| format!("cannot open {}: {error}", path.display()))?;
    let mut source = String::new();
    file.take(MAX_CONFIG_BYTES + 1)
        .read_to_string(&mut source)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    if source.len() as u64 > MAX_CONFIG_BYTES {
        return Err(format!("{} exceeds the 1 MiB limit", path.display()));
    }
    Ok(source)
}

/// Parse and validate a bounded task configuration received over authenticated
/// IPC. The client owns the file read; the daemon still treats the snapshot as
/// untrusted input and applies the same schema and policy validation.
pub fn from_source(path: PathBuf, source: &str) -> Result<Candidate, String> {
    if source.len() as u64 > MAX_CONFIG_BYTES {
        return Err(format!("{} exceeds the 1 MiB limit", path.display()));
    }
    let config = parse(source).map_err(|error| format!("invalid {}: {error}", path.display()))?;
    validate(&config)?;
    Ok(Candidate { path, config })
}

/// A complete candidate configuration loaded from `tasks.toml`.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TaskFile {
    #[serde(default)]
    pub tasks: Vec<TaskDefinition>,
}

/// A task definition and the policy it will use when run unattended.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TaskDefinition {
    pub id: String,
    pub enabled: bool,
    pub workspace: String,
    pub prompt: String,
    pub agent: Option<String>,
    pub model: Option<String>,
    pub session: SessionMode,
    pub overlap: OverlapPolicy,
    pub timeout_seconds: u64,
    pub sandbox: SandboxProfile,
    pub schedule: Schedule,
    pub policy: TaskPolicy,
    pub misfire: MisfirePolicy,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Schedule {
    pub cron: String,
    pub timezone: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TaskPolicy {
    pub default: DefaultPolicy,
    pub network_default: DefaultPolicy,
    /// Allow this unattended task to write through workspace hard links.
    /// This weakens the workspace-only damage boundary and is off by default.
    #[serde(default)]
    pub allow_hardlink_writes: bool,
    /// Exact canonical absolute Markdown files the daemon may read live for
    /// this task. The daemon account must have OS-level read access.
    #[serde(default)]
    pub instruction_files: Vec<String>,
    /// Per-capability isolation selections. Weaker modes require explicit
    /// acknowledgement and are checked against administrator ceilings on reload.
    #[serde(default)]
    pub sandbox_modes: BTreeMap<
        picogent_config::security_policy::SandboxCapability,
        picogent_config::security_policy::SandboxSelection,
    >,
    #[serde(default)]
    pub tools: Vec<ToolGrant>,
}

/// Legacy task-generation input retained so older database rows still decode.
/// New generations store no instruction contents; runs read granted paths live.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct InstructionFileSnapshot {
    pub task_id: String,
    pub path: String,
    pub contents: String,
}

/// Durable task generation entry. The wrapper preserves decoding of older rows.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct StoredTask {
    pub task: TaskDefinition,
    #[serde(default)]
    pub instruction_files: Vec<InstructionFileSnapshot>,
}

pub const MAX_TASK_INSTRUCTION_FILES: usize = 16;
pub const MAX_TASK_INSTRUCTION_BYTES: usize = 256 * 1024;
pub const MAX_TASK_INSTRUCTION_FILE_BYTES: usize = 64 * 1024;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ToolGrant {
    pub name: String,
    pub resources: Vec<String>,
    /// Executable and exact-length argv patterns for structured command tools.
    #[serde(default)]
    pub commands: Vec<CommandGrant>,
    pub memory_bytes: u64,
    pub process_count: u32,
    /// Explicitly permit this tool to read common secret files in the workspace.
    #[serde(default)]
    pub allow_sensitive_reads: bool,
    #[serde(default)]
    pub egress: Vec<EgressGrant>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CommandGrant {
    /// Canonical absolute host path; the sandbox launcher must pin this file.
    pub executable: String,
    /// Each pattern matches exactly one argv element.
    pub args: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct EgressGrant {
    pub host: String,
    pub ports: Vec<u16>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SessionMode {
    NewPerRun,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OverlapPolicy {
    Skip,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SandboxProfile {
    Strong,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DefaultPolicy {
    Deny,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct MisfirePolicy {
    pub policy: MisfireMode,
    pub grace_seconds: u64,
    /// Which due times `skip` may run after the scheduler wakes late.
    #[serde(default)]
    pub overdue: SkipOverduePolicy,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MisfireMode {
    Skip,
    RunOnce,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SkipOverduePolicy {
    /// Drop every due occurrence after a delayed wake and resume at the next
    /// future fire time.
    All,
    /// Run each due occurrence that remains inside `grace_seconds`.
    #[default]
    WithinGrace,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DueAction {
    Run,
    Skip,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DueOccurrencePlan {
    pub occurrence_utc: i64,
    pub next_fire_utc: Option<i64>,
    pub action: DueAction,
}

const MAX_RUN_ONCE_WINDOW_OCCURRENCES: usize = 10_081;

/// Parse an entire TOML candidate. Struct-level unknown-key rejection prevents
/// misspelled policy fields from silently taking effect with weaker defaults.
/// Semantic validation (cron, timezone, paths, grants) follows separately.
fn parse(source: &str) -> Result<TaskFile, toml::de::Error> {
    toml::from_str(source)
}

/// Validate the complete candidate before the daemon activates any of it.
pub fn validate(file: &TaskFile) -> Result<(), String> {
    let mut ids = HashSet::with_capacity(file.tasks.len());
    for task in &file.tasks {
        if task.id.is_empty()
            || task.id.len() > 64
            || !task
                .id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Err(format!(
                "task id {:?} must contain 1 to 64 ASCII letters, digits, hyphens, or underscores",
                task.id
            ));
        }
        if !ids.insert(task.id.as_str()) {
            return Err(format!("duplicate task id {:?}", task.id));
        }
        validate_instruction_file_grants(task)?;
        for (capability, selection) in &task.policy.sandbox_modes {
            if selection.mode != picogent_config::security_policy::SandboxMode::Secure
                && !selection.acknowledged
            {
                return Err(format!(
                    "task {:?} selects {:?} sandbox mode for {:?} without explicit acknowledgement",
                    task.id, selection.mode, capability
                ));
            }
        }
        if task.prompt.trim().is_empty() {
            return Err(format!("task {:?} has an empty prompt", task.id));
        }
        if !(1..=86_400).contains(&task.timeout_seconds) {
            return Err(format!("task {:?} timeout_seconds must be between 1 and 86400", task.id));
        }
        if task.misfire.grace_seconds > 604_800 {
            return Err(format!(
                "task {:?} misfire grace_seconds cannot exceed seven days",
                task.id
            ));
        }
        let mut tool_names = HashSet::with_capacity(task.policy.tools.len());
        for grant in &task.policy.tools {
            if grant.name == "shell" && grant.commands.is_empty() {
                return Err(format!(
                    "task {:?} shell tool grant must name command patterns",
                    task.id
                ));
            }
            if !grant.commands.is_empty() && grant.name != "shell" {
                return Err(format!(
                    "task {:?} can set commands only on the shell tool grant",
                    task.id
                ));
            }
            if grant.commands.len() > 128 {
                return Err(format!(
                    "task {:?} tool {:?} cannot have more than 128 command grants",
                    task.id, grant.name
                ));
            }
            for command in &grant.commands {
                validate_command_grant(&task.id, &grant.name, command)?;
            }
            if grant.allow_sensitive_reads && grant.name != "read" {
                return Err(format!(
                    "task {:?} can set allow_sensitive_reads only on the read tool grant",
                    task.id
                ));
            }
            if grant.name.trim().is_empty() {
                return Err(format!("task {:?} has an empty tool grant name", task.id));
            }
            if !has_verified_scheduled_backend(&grant.name) {
                return Err(format!(
                    "task {:?} tool {:?} has no verified scheduled isolated backend",
                    task.id, grant.name
                ));
            }
            if !tool_names.insert(grant.name.as_str()) {
                return Err(format!(
                    "task {:?} has duplicate tool grant {:?}",
                    task.id, grant.name
                ));
            }
            if grant.resources.is_empty()
                || grant.resources.iter().any(|resource| resource.trim().is_empty())
            {
                return Err(format!(
                    "task {:?} tool grant {:?} must name resource patterns",
                    task.id, grant.name
                ));
            }
            if !(16 * 1024 * 1024..=16 * 1024 * 1024 * 1024).contains(&grant.memory_bytes) {
                return Err(format!(
                    "task {:?} tool {:?} memory_bytes must be between 16 MiB and 16 GiB",
                    task.id, grant.name
                ));
            }
            if grant.name == "sandbox" && grant.memory_bytes < MIN_SANDBOX_MEMORY_BYTES {
                return Err(format!(
                    "task {:?} sandbox memory_bytes must be at least 64 MiB",
                    task.id
                ));
            }
            if !(1..=256).contains(&grant.process_count) {
                return Err(format!(
                    "task {:?} tool {:?} process_count must be between 1 and 256",
                    task.id, grant.name
                ));
            }
            if grant.name == "sandbox" && !grant.egress.is_empty() && grant.process_count < 2 {
                return Err(format!(
                    "task {:?} sandbox network access requires process_count of at least 2 for the proxy and command",
                    task.id
                ));
            }
            for egress in &grant.egress {
                if egress.host.trim().is_empty()
                    || egress.ports.is_empty()
                    || egress.ports.contains(&0)
                {
                    return Err(format!(
                        "task {:?} tool {:?} has an incomplete egress grant",
                        task.id, grant.name
                    ));
                }
                if !valid_egress_host(&egress.host) {
                    return Err(format!(
                        "task {:?} tool {:?} has an invalid egress host {:?}",
                        task.id, grant.name, egress.host
                    ));
                }
            }
        }
        let fields = task.schedule.cron.split_whitespace().count();
        if fields != 5 {
            return Err(format!(
                "task {:?} cron must have five fields (minute hour day-of-month month day-of-week)",
                task.id
            ));
        }
        tpt_cron_parse::CronExpr::parse(&task.schedule.cron)
            .map_err(|error| format!("task {:?} has invalid cron: {error}", task.id))?;
        task.schedule
            .timezone
            .parse::<chrono_tz::Tz>()
            .map_err(|_| format!("task {:?} has invalid IANA timezone", task.id))?;

        let workspace = Path::new(&task.workspace);
        if !workspace.is_absolute() {
            return Err(format!("task {:?} workspace must be an absolute path", task.id));
        }
        let canonical = workspace
            .canonicalize()
            .map_err(|error| format!("task {:?} workspace is inaccessible: {error}", task.id))?;
        if !canonical.is_dir() {
            return Err(format!("task {:?} workspace is not a directory", task.id));
        }
    }
    Ok(())
}

fn validate_instruction_file_grants(task: &TaskDefinition) -> Result<(), String> {
    if task.policy.instruction_files.len() > MAX_TASK_INSTRUCTION_FILES {
        return Err(format!(
            "task {:?} cannot grant more than {MAX_TASK_INSTRUCTION_FILES} instruction files",
            task.id
        ));
    }
    let mut paths = HashSet::with_capacity(task.policy.instruction_files.len());
    for path in &task.policy.instruction_files {
        let parsed = Path::new(path);
        if path.len() > 4096
            || !parsed.is_absolute()
            || parsed.extension().is_none_or(|extension| extension != "md")
            || path.chars().any(char::is_control)
            || path.contains(['*', '?', '[', ']'])
        {
            return Err(format!(
                "task {:?} instruction file {:?} must be a canonical absolute Markdown file path without patterns",
                task.id, path
            ));
        }
        if !paths.insert(path) {
            return Err(format!("task {:?} repeats instruction file {:?}", task.id, path));
        }
    }
    Ok(())
}

fn valid_egress_host(host: &str) -> bool {
    if host.parse::<std::net::IpAddr>().is_ok() {
        return true;
    }
    host.len() <= 253
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label.as_bytes()[0].is_ascii_alphanumeric()
                && label.as_bytes()[label.len() - 1].is_ascii_alphanumeric()
                && label.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
}

fn validate_command_grant(task_id: &str, tool: &str, command: &CommandGrant) -> Result<(), String> {
    let executable = Path::new(&command.executable);
    if command.executable.len() > 4096
        || !executable.is_absolute()
        || command.executable.chars().any(char::is_control)
    {
        return Err(format!(
            "task {task_id:?} tool {tool:?} command executable must be a canonical absolute file path"
        ));
    }
    let canonical = executable.canonicalize().map_err(|error| {
        format!(
            "task {task_id:?} tool {tool:?} command executable {:?} cannot be resolved: {error}",
            command.executable
        )
    })?;
    if !canonical.is_file() || canonical.to_string_lossy() != command.executable {
        return Err(format!(
            "task {task_id:?} tool {tool:?} command executable {:?} must be a canonical absolute file path",
            command.executable
        ));
    }
    if command.args.len() > 128 {
        return Err(format!(
            "task {task_id:?} tool {tool:?} command cannot have more than 128 argument patterns"
        ));
    }
    if command.args.iter().any(|arg| arg.len() > 4096 || arg.chars().any(char::is_control)) {
        return Err(format!(
            "task {task_id:?} tool {tool:?} command argument patterns must be at most 4096 bytes and contain no control characters"
        ));
    }
    Ok(())
}

/// Converts a validated task's exact tool/resource grants to Neurust policy.
#[must_use]
pub fn tool_access_policy(task: &TaskDefinition) -> neurust::permission::ToolAccessPolicy {
    neurust::permission::ToolAccessPolicy {
        tools: task
            .policy
            .tools
            .iter()
            .map(|grant| neurust::permission::ToolResourceGrant {
                name: grant.name.clone(),
                resources: grant.resources.clone(),
                commands: grant
                    .commands
                    .iter()
                    .map(|command| neurust::permission::CommandGrant {
                        executable: command.executable.clone(),
                        args: command.args.clone(),
                    })
                    .collect(),
                memory_bytes: grant.memory_bytes,
                process_count: grant.process_count,
                allow_sensitive_reads: grant.allow_sensitive_reads,
            })
            .collect(),
        egress: task
            .policy
            .tools
            .iter()
            .flat_map(|grant| {
                grant.egress.iter().map(|egress| neurust::permission::EgressGrant {
                    tool: grant.name.clone(),
                    host: egress.host.clone(),
                    ports: egress.ports.clone(),
                })
            })
            .collect(),
        sandbox_modes: task
            .policy
            .sandbox_modes
            .iter()
            .map(|(capability, selection)| {
                (
                    capability.as_key().to_owned(),
                    neurust::permission::SandboxSelection {
                        mode: selection.mode.to_neurust(),
                        acknowledged: selection.acknowledged,
                        network_scope: selection
                            .network_scope
                            .map(picogent_config::security_policy::NetworkScope::to_neurust),
                        network_scope_acknowledged: selection.network_scope_acknowledged,
                    },
                )
            })
            .collect(),
        allow_hardlink_writes: task.policy.allow_hardlink_writes,
    }
}

/// Returns the next UTC minute for an enabled task after `after_utc_ms`.
///
/// Cron fields are interpreted in the task timezone. Repeated wall times resolve
/// to the earlier instant; a nonexistent wall time is skipped by advancing the
/// UTC cursor until the timezone has crossed the gap.
pub fn next_fire_utc(task: &TaskDefinition, after_utc_ms: i64) -> Result<Option<i64>, String> {
    if !task.enabled {
        return Ok(None);
    }
    let expression = tpt_cron_parse::CronExpr::parse(&task.schedule.cron)
        .map_err(|error| format!("task {:?} has invalid cron: {error}", task.id))?;
    let timezone = task
        .schedule
        .timezone
        .parse::<chrono_tz::Tz>()
        .map_err(|_| format!("task {:?} has invalid IANA timezone", task.id))?;
    let mut cursor = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(after_utc_ms)
        .ok_or_else(|| "scheduler timestamp is outside the supported range".to_string())?
        .with_timezone(&timezone);

    // A DST jump can make the next matching local time nonexistent. Moving the
    // absolute cursor forward crosses that gap; repeated local times are
    // resolved to their earlier instant by CronExpr::next_after_tz.
    for _ in 0..(48 * 60) {
        if let Some(next) = expression.next_after_tz(cursor) {
            return Ok(Some(next.timestamp_millis()));
        }
        cursor += chrono::Duration::minutes(1);
    }
    Ok(None)
}

/// Plans one durable occurrence from a due schedule cursor.
///
/// `skip` follows its configured overdue policy: it either drops all due fires
/// after a delayed wake, or runs each one that remains within grace. Stale
/// backlog is coalesced into one skipped record. `run_once` chooses the latest
/// occurrence within the configured grace window and advances directly to the
/// next future fire.
pub fn plan_due_occurrence(
    task: &TaskDefinition,
    scheduled_utc_ms: i64,
    now_utc_ms: i64,
) -> Result<Option<DueOccurrencePlan>, String> {
    if !task.enabled || scheduled_utc_ms > now_utc_ms {
        return Ok(None);
    }
    let grace_ms =
        i64::try_from(task.misfire.grace_seconds).unwrap_or(i64::MAX).saturating_mul(1000);
    let overdue_ms = now_utc_ms.saturating_sub(scheduled_utc_ms);

    if task.misfire.policy == MisfireMode::Skip {
        let discard_all = task.misfire.overdue == SkipOverduePolicy::All;
        let stale = overdue_ms > grace_ms;
        let drop_due = discard_all || stale;
        let next_fire_utc =
            next_fire_utc(task, if drop_due { now_utc_ms } else { scheduled_utc_ms })?;
        return Ok(Some(DueOccurrencePlan {
            occurrence_utc: scheduled_utc_ms,
            next_fire_utc,
            action: if drop_due { DueAction::Skip } else { DueAction::Run },
        }));
    }

    let window_start = now_utc_ms.saturating_sub(grace_ms).max(scheduled_utc_ms);
    let search_after = window_start.saturating_sub(1);
    let mut candidate = match next_fire_utc(task, search_after)? {
        Some(candidate) if candidate <= now_utc_ms => candidate,
        _ => {
            return Ok(Some(DueOccurrencePlan {
                occurrence_utc: scheduled_utc_ms,
                next_fire_utc: next_fire_utc(task, now_utc_ms)?,
                action: DueAction::Skip,
            }));
        }
    };
    let mut latest = candidate;
    for _ in 0..MAX_RUN_ONCE_WINDOW_OCCURRENCES {
        let Some(next) = next_fire_utc(task, candidate)? else { break };
        if next > now_utc_ms {
            break;
        }
        latest = next;
        candidate = next;
    }
    Ok(Some(DueOccurrencePlan {
        occurrence_utc: latest,
        next_fire_utc: next_fire_utc(task, now_utc_ms)?,
        action: DueAction::Run,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_scheduled_route_availability_matches_platform() {
        assert_eq!(
            has_verified_scheduled_backend("browser"),
            cfg!(any(target_os = "linux", windows))
        );
    }

    const VALID: &str = r#"
[[tasks]]
id = "review-project"
enabled = true
workspace = "/home/alex/project"
prompt = "Review recent changes and summarize findings."
session = "new_per_run"
overlap = "skip"
timeout_seconds = 1800
sandbox = "strong"

[tasks.schedule]
cron = "0 9 * * 1-5"
timezone = "Europe/Berlin"

[tasks.policy]
default = "deny"
network_default = "deny"

[[tasks.policy.tools]]
name = "read"
resources = ["src/**"]
memory_bytes = 16777216
process_count = 1

[[tasks.policy.tools]]
name = "webfetch"
resources = ["https://docs.example.com/**"]
memory_bytes = 268435456
process_count = 1

[[tasks.policy.tools.egress]]
host = "docs.example.com"
ports = [443]

[tasks.misfire]
policy = "run_once"
grace_seconds = 3600
overdue = "within_grace"
"#;

    fn valid_in_workspace(path: &Path) -> String {
        VALID.replace("/home/alex/project", &path.to_string_lossy().replace('\\', "/"))
    }

    fn every_minute_task(policy: MisfireMode, grace_seconds: u64) -> TaskDefinition {
        let mut task = parse(VALID).expect("task parses").tasks.remove(0);
        task.schedule.cron = "* * * * *".to_owned();
        task.schedule.timezone = "UTC".to_owned();
        task.misfire.policy = policy;
        task.misfire.grace_seconds = grace_seconds;
        task.misfire.overdue = SkipOverduePolicy::WithinGrace;
        task
    }

    fn utc_ms(minute: u32) -> i64 {
        use chrono::TimeZone;

        chrono::Utc.with_ymd_and_hms(2024, 1, 1, 0, minute, 0).unwrap().timestamp_millis()
    }

    #[test]
    fn parses_design_example() {
        let parsed = parse(VALID).expect("design example parses");
        assert_eq!(parsed.tasks.len(), 1);
        assert_eq!(parsed.tasks[0].id, "review-project");
        assert_eq!(parsed.tasks[0].policy.tools[0].resources, ["src/**"]);
        assert!(!parsed.tasks[0].policy.allow_hardlink_writes);
    }

    #[test]
    fn readme_scheduled_task_example_matches_the_toml_parser() {
        let section = include_str!("../../../README.md")
            .split("## Scheduled tasks\n")
            .nth(1)
            .expect("README has a scheduled tasks section");
        let example = section
            .split("```toml\n")
            .nth(1)
            .and_then(|tail| tail.split("\n```").next())
            .expect("README has a TOML scheduled task example");

        let parsed = parse(example).expect("README task example parses");
        assert_eq!(parsed.tasks.len(), 1);
        assert_eq!(parsed.tasks[0].misfire.policy, MisfireMode::Skip);
        assert_eq!(parsed.tasks[0].misfire.overdue, SkipOverduePolicy::WithinGrace);
        assert_eq!(parsed.tasks[0].policy.tools[1].egress[0].host, "docs.example.com");
    }

    #[test]
    fn scheduled_mcp_grants_require_a_namespaced_server_and_tool() {
        assert!(has_verified_scheduled_backend("sandbox"));
        assert!(has_verified_scheduled_backend("websearch"));
        #[cfg(any(target_os = "linux", windows))]
        assert!(has_verified_scheduled_backend("lsp_rust_analyzer"));
        #[cfg(not(any(target_os = "linux", windows)))]
        assert!(!has_verified_scheduled_backend("lsp_rust_analyzer"));
        assert!(has_verified_scheduled_backend("mcp__docs__search"));
        assert!(!has_verified_scheduled_backend("mcp__"));
        assert!(!has_verified_scheduled_backend("mcp__docs"));
        assert!(!has_verified_scheduled_backend("mcp__docs__"));
    }

    #[test]
    fn capsicum_scheduled_profile_accepts_only_offline_filesystem_tools() {
        let mut task = parse(VALID).expect("task parses").tasks.remove(0);
        task.policy.tools.retain(|grant| grant.name == "read");
        assert!(supports_freebsd_capsicum_task(&task));

        task.policy.tools[0].name = "shell".to_owned();
        assert!(!supports_freebsd_capsicum_task(&task));

        task.policy.tools[0].name = "read".to_owned();
        task.policy.tools[0]
            .egress
            .push(EgressGrant { host: "example.com".to_owned(), ports: vec![443] });
        assert!(!supports_freebsd_capsicum_task(&task));

        task.policy.tools.clear();
        assert!(!supports_freebsd_capsicum_task(&task));
    }

    #[test]
    fn openbsd_scheduled_profile_requires_single_process_offline_filesystem_tools() {
        let mut task = parse(VALID).expect("task parses").tasks.remove(0);
        task.policy.tools.retain(|grant| grant.name == "read");
        task.policy.tools[0].process_count = 1;
        assert!(supports_openbsd_pledge_task(&task));

        task.policy.tools[0].process_count = 2;
        assert!(!supports_openbsd_pledge_task(&task));

        task.policy.tools[0].process_count = 1;
        task.policy.tools[0]
            .egress
            .push(EgressGrant { host: "example.com".to_owned(), ports: vec![443] });
        assert!(!supports_openbsd_pledge_task(&task));
    }

    #[test]
    fn parses_explicit_hardlink_write_override() {
        let source = VALID.replace(
            "network_default = \"deny\"",
            "network_default = \"deny\"\nallow_hardlink_writes = true",
        );
        let parsed = parse(&source).expect("explicit hard-link opt-in parses");
        assert!(parsed.tasks[0].policy.allow_hardlink_writes);
    }

    #[test]
    fn converts_task_policy_including_egress_to_neurust() {
        let parsed = parse(VALID).expect("design example parses");
        let policy = tool_access_policy(&parsed.tasks[0]);

        assert_eq!(policy.tools.len(), 2);
        assert_eq!(policy.tools[1].name, "webfetch");
        assert_eq!(policy.tools[1].resources, ["https://docs.example.com/**"]);
        assert_eq!(policy.tools[1].memory_bytes, 256 * 1024 * 1024);
        assert_eq!(policy.tools[1].process_count, 1);
        assert!(!policy.tools[0].allow_sensitive_reads);
        assert_eq!(policy.egress.len(), 1);
        assert_eq!(policy.egress[0].tool, "webfetch");
        assert_eq!(policy.egress[0].host, "docs.example.com");
        assert_eq!(policy.egress[0].ports, [443]);
    }

    #[test]
    fn task_sandbox_mode_is_acknowledged_and_converted_for_the_worker_policy() {
        let mut task = parse(VALID).expect("task parses").tasks.remove(0);
        task.policy.sandbox_modes.insert(
            picogent_config::security_policy::SandboxCapability::Webfetch,
            picogent_config::security_policy::SandboxSelection {
                mode: picogent_config::security_policy::SandboxMode::Minimal,
                acknowledged: true,
                ..Default::default()
            },
        );
        let policy = tool_access_policy(&task);
        let selected = policy.sandbox_modes.get("webfetch").expect("webfetch mode propagated");
        assert_eq!(selected.mode, neurust::permission::SandboxMode::Minimal);
        assert!(selected.acknowledged);
    }

    #[test]
    fn task_reload_rejects_unacknowledged_weaker_sandbox_mode() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        let source = valid_in_workspace(directory.path()).replace(
            "network_default = \"deny\"",
            "network_default = \"deny\"\n\n[tasks.policy.sandbox_modes.shell]\nmode = \"minimal\"\nacknowledged = false",
        );
        let error = from_source("tasks.toml".into(), &source)
            .expect_err("unacknowledged weaker mode is rejected");
        assert!(error.contains("without explicit acknowledgement"));
    }

    #[test]
    fn validates_canonical_structured_command_grants() {
        let executable = std::env::current_exe()
            .expect("test executable exists")
            .canonicalize()
            .expect("test executable is canonical")
            .to_string_lossy()
            .into_owned();
        let grant = CommandGrant { executable: executable.clone(), args: vec!["--version".into()] };
        validate_command_grant("task", "shell", &grant).expect("canonical argv grant is valid");

        let error = validate_command_grant(
            "task",
            "shell",
            &CommandGrant { executable: "git".into(), args: Vec::new() },
        )
        .expect_err("PATH lookup is not a pinned executable");
        assert!(error.contains("canonical absolute file path"));

        let error = validate_command_grant(
            "task",
            "shell",
            &CommandGrant { executable, args: vec!["--version\n; rm -rf *".into()] },
        )
        .expect_err("control characters cannot be granted in argv patterns");
        assert!(error.contains("control characters"));
    }

    #[test]
    fn validates_structured_shell_command_grants() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        let executable = std::env::current_exe()
            .expect("test executable exists")
            .canonicalize()
            .expect("test executable is canonical")
            .to_string_lossy()
            .replace('\\', "\\\\");
        let shell_grant = format!(
            "[[tasks.policy.tools]]\nname = \"shell\"\nresources = [\"src/**\"]\nmemory_bytes = 268435456\nprocess_count = 8\n\n[[tasks.policy.tools.commands]]\nexecutable = \"{executable}\"\nargs = [\"status\", \"--short\"]\n\n"
        );
        let source = valid_in_workspace(directory.path())
            .replace("[tasks.misfire]", &format!("{shell_grant}[tasks.misfire]"));
        let file = parse(&source).expect("structured shell policy parses");
        let shell = file.tasks[0]
            .policy
            .tools
            .iter()
            .find(|grant| grant.name == "shell")
            .expect("shell grant parses");

        assert_eq!(shell.commands.len(), 1);
        assert_eq!(shell.commands[0].args, ["status", "--short"]);
        validate(&file).expect("structured shell grant uses the supervised worker backend");
    }

    #[test]
    fn converts_structured_command_grants_to_neurust() {
        let mut task = parse(VALID).expect("task parses").tasks.remove(0);
        task.policy.tools.push(ToolGrant {
            name: "shell".into(),
            resources: vec!["workspace/**".into()],
            commands: vec![CommandGrant {
                executable: "/usr/bin/git".into(),
                args: vec!["status".into(), "--short".into()],
            }],
            memory_bytes: 256 * 1024 * 1024,
            process_count: 8,
            allow_sensitive_reads: false,
            egress: Vec::new(),
        });

        let policy = tool_access_policy(&task);
        let shell = policy.tools.last().expect("shell grant was converted");

        assert_eq!(shell.name, "shell");
        assert_eq!(shell.commands.len(), 1);
        assert_eq!(shell.commands[0].executable, "/usr/bin/git");
        assert_eq!(shell.commands[0].args, ["status", "--short"]);
    }

    #[test]
    fn rejects_unknown_top_level_fields() {
        let error = parse("unexpected = true\n").expect_err("unknown key rejected");
        assert!(error.to_string().contains("unknown field"));
    }

    #[test]
    fn rejects_unknown_policy_fields() {
        let source = VALID.replace(
            "network_default = \"deny\"",
            "network_default = \"deny\"\nnetwrok = \"allow\"",
        );
        let error = parse(&source).expect_err("misspelled policy rejected");
        assert!(error.to_string().contains("unknown field"));
    }

    #[test]
    fn rejects_camel_case_task_config_keys() {
        for (source, old_key) in [
            (VALID.replace("timeout_seconds", "timeoutSeconds"), "timeoutSeconds"),
            (VALID.replace("memory_bytes", "memoryBytes"), "memoryBytes"),
            (
                VALID.replace(
                    "network_default = \"deny\"",
                    "network_default = \"deny\"\nallowHardlinkWrites = true",
                ),
                "allowHardlinkWrites",
            ),
        ] {
            assert!(parse(&source).is_err(), "tasks.toml must reject camelCase key {old_key}");
        }
    }

    #[test]
    fn rejects_missing_or_out_of_range_worker_limits() {
        let missing = VALID.replace("memory_bytes = 268435456\n", "");
        assert!(parse(&missing).is_err(), "worker limits must be explicit");

        let directory = tempfile::tempdir().expect("temporary workspace");
        let mut task = parse(&valid_in_workspace(directory.path()))
            .expect("valid config parses")
            .tasks
            .remove(0);
        task.policy.tools[1].memory_bytes = 1;
        let error = validate(&TaskFile { tasks: vec![task.clone()] }).unwrap_err();
        assert!(error.contains("memory_bytes"));

        task.policy.tools[1].memory_bytes = 256 * 1024 * 1024;
        task.policy.tools[1].process_count = 0;
        let error = validate(&TaskFile { tasks: vec![task] }).unwrap_err();
        assert!(error.contains("process_count"));
    }

    #[test]
    fn validates_cron_timezone_and_workspace() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        let source = valid_in_workspace(directory.path());
        let file = parse(&source).expect("design example parses");
        validate(&file).expect("candidate is valid");
    }

    #[test]
    fn rejects_six_field_cron() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        let source = valid_in_workspace(directory.path()).replace("0 9 * * 1-5", "0 0 9 * * 1-5");
        let file = parse(&source).expect("design example parses");
        let error = validate(&file).expect_err("six-field cron rejected");
        assert!(error.contains("five fields"));
    }

    #[test]
    fn rejects_duplicate_ids_in_the_candidate() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        let source = valid_in_workspace(directory.path()) + &valid_in_workspace(directory.path());
        let file = parse(&source).expect("two task definitions parse");
        let error = validate(&file).expect_err("duplicate IDs rejected");
        assert!(error.contains("duplicate task id"));
    }

    #[test]
    fn rejects_ambiguous_or_empty_task_policy_grants() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        let source = valid_in_workspace(directory.path())
            .replace("name = \"webfetch\"", "name = \"unknown\"");
        let file = parse(&source).expect("unknown grant parses");
        let error = validate(&file).expect_err("unknown tools have no scheduled backend");
        assert!(error.contains("no verified scheduled isolated backend"));

        let source =
            valid_in_workspace(directory.path()).replace("name = \"webfetch\"", "name = \"mcp\"");
        let file = parse(&source).expect("unsupported worker grant parses");
        let error = validate(&file).expect_err("unverified tools cannot run unattended");
        assert!(error.contains("no verified scheduled isolated backend"));

        let source = valid_in_workspace(directory.path())
            + "\n[[tasks.policy.tools]]\nname = \"read\"\nresources = [\"**\"]\nmemory_bytes = 16777216\nprocess_count = 1\n";
        let file = parse(&source).expect("duplicate grants parse");
        let error = validate(&file).expect_err("duplicate tool grants are ambiguous");
        assert!(error.contains("duplicate tool grant"));

        let source = valid_in_workspace(directory.path())
            .replace("resources = [\"src/**\"]", "resources = []");
        let file = parse(&source).expect("empty grant parses");
        let error = validate(&file).expect_err("a grant needs a resource scope");
        assert!(error.contains("must name resource patterns"));

        let source = valid_in_workspace(directory.path())
            .replace("host = \"docs.example.com\"", "host = \"https://docs.example.com\"");
        let file = parse(&source).expect("invalid host parses");
        let error = validate(&file).expect_err("egress host is not a URL");
        assert!(error.contains("invalid egress host"));
    }

    #[test]
    fn scheduled_sandbox_egress_requires_proxy_process_headroom() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        let source = valid_in_workspace(directory.path())
            .replace("name = \"webfetch\"", "name = \"sandbox\"");
        let mut task_file = parse(&source).expect("sandbox grant parses");
        let error =
            validate(&task_file).expect_err("one process cannot host both proxy and command");
        assert!(error.contains("process_count of at least 2"));

        task_file.tasks[0].policy.tools[1].process_count = 2;
        validate(&task_file).expect("two processes cover proxy and command");
    }

    #[test]
    fn scheduled_sandbox_memory_floor_is_validated_on_reload() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        let source = valid_in_workspace(directory.path())
            .replace("name = \"webfetch\"", "name = \"sandbox\"");
        let mut task_file = parse(&source).expect("sandbox grant parses");
        task_file.tasks[0].policy.tools[1].process_count = 2;
        task_file.tasks[0].policy.tools[1].memory_bytes = MIN_SANDBOX_MEMORY_BYTES - 1;
        let error = validate(&task_file).expect_err("sandbox rejects less than 64 MiB");
        assert!(error.contains("sandbox memory_bytes must be at least 64 MiB"));

        task_file.tasks[0].policy.tools[1].memory_bytes = MIN_SANDBOX_MEMORY_BYTES;
        validate(&task_file).expect("64 MiB sandbox grant is accepted");
    }

    #[test]
    fn sensitive_read_opt_in_is_limited_to_read_grants() {
        let mut task = parse(VALID).unwrap().tasks.remove(0);
        task.policy.tools[1].allow_sensitive_reads = true;
        let error = validate(&TaskFile { tasks: vec![task] }).unwrap_err();
        assert!(error.contains("only on the read tool grant"));
    }

    #[test]
    fn task_tool_grants_convert_to_exact_neurust_policy() {
        let task = parse(VALID).expect("task parses").tasks.remove(0);

        let access = tool_access_policy(&task);

        assert_eq!(access.tools.len(), 2);
        assert_eq!(access.tools[0].name, "read");
        assert_eq!(access.tools[0].resources, ["src/**"]);
        assert_eq!(access.tools[1].name, "webfetch");
        assert_eq!(access.tools[1].resources, ["https://docs.example.com/**"]);
    }

    #[test]
    fn a_directory_is_not_an_empty_schedule() {
        let directory = tempfile::tempdir().unwrap();
        assert!(read_source(directory.path()).unwrap_err().contains("regular file"));
    }

    #[cfg(unix)]
    #[test]
    fn dangling_config_link_does_not_deactivate_tasks() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("tasks.toml");
        std::os::unix::fs::symlink(directory.path().join("removed.toml"), &path).unwrap();
        assert!(read_source(&path).unwrap_err().contains("cannot resolve"));
    }

    #[test]
    fn missing_config_is_an_empty_candidate() {
        let directory = tempfile::tempdir().expect("temporary config root");
        let candidate = load(directory.path().join("tasks.toml")).expect("missing file is empty");
        assert!(candidate.config.tasks.is_empty());
    }

    #[test]
    fn client_snapshot_uses_the_same_strict_validation_as_file_load() {
        let directory = tempfile::tempdir().expect("temporary config root");
        let path = directory.path().join("tasks.toml");
        let source = valid_in_workspace(directory.path());

        let candidate = from_source(path.clone(), &source).expect("valid client snapshot");
        assert_eq!(candidate.config, parse(&source).expect("same source parses"));

        let error = from_source(path, "unknown = true").expect_err("unknown fields are rejected");
        assert!(error.contains("unknown field"));
    }

    #[test]
    fn rejects_oversized_config_before_parsing() {
        let directory = tempfile::tempdir().expect("temporary config root");
        let path = directory.path().join("tasks.toml");
        std::fs::write(&path, vec![b' '; MAX_CONFIG_BYTES as usize + 1])
            .expect("write oversized config");
        let error = load(path).expect_err("oversized config rejected");
        assert!(error.contains("1 MiB limit"));
    }

    #[test]
    fn skips_a_nonexistent_wall_time_during_spring_forward() {
        use chrono::TimeZone;

        let mut task = parse(VALID).expect("task parses").tasks.remove(0);
        task.schedule.cron = "30 2 * * *".to_string();
        task.schedule.timezone = "Europe/Berlin".to_string();
        let after = chrono::Utc.with_ymd_and_hms(2024, 3, 31, 0, 0, 0).unwrap().timestamp_millis();

        let next = next_fire_utc(&task, after).expect("cron and timezone are valid").unwrap();

        assert_eq!(
            next,
            chrono::Utc.with_ymd_and_hms(2024, 4, 1, 0, 30, 0).unwrap().timestamp_millis()
        );
    }

    #[test]
    fn chooses_the_earlier_instant_for_a_repeated_wall_time() {
        use chrono::TimeZone;

        let mut task = parse(VALID).expect("task parses").tasks.remove(0);
        task.schedule.cron = "30 2 * * *".to_string();
        task.schedule.timezone = "Europe/Berlin".to_string();
        let after =
            chrono::Utc.with_ymd_and_hms(2024, 10, 26, 23, 0, 0).unwrap().timestamp_millis();

        let next = next_fire_utc(&task, after).expect("cron and timezone are valid").unwrap();

        assert_eq!(
            next,
            chrono::Utc.with_ymd_and_hms(2024, 10, 27, 0, 30, 0).unwrap().timestamp_millis()
        );
    }

    #[test]
    fn skip_misfire_runs_a_due_occurrence_within_grace() {
        let task = every_minute_task(MisfireMode::Skip, 60);

        let plan = plan_due_occurrence(&task, utc_ms(1), utc_ms(2))
            .expect("schedule is valid")
            .expect("cursor is due");

        assert_eq!(plan.action, DueAction::Run);
        assert_eq!(plan.occurrence_utc, utc_ms(1));
        assert_eq!(plan.next_fire_utc, Some(utc_ms(2)));
    }

    #[test]
    fn skip_misfire_can_drop_all_due_times_after_a_late_wake() {
        let mut task = every_minute_task(MisfireMode::Skip, 300);
        task.misfire.overdue = SkipOverduePolicy::All;
        let plan = plan_due_occurrence(&task, utc_ms(1), utc_ms(2))
            .expect("schedule is valid")
            .expect("cursor is due");
        assert_eq!(plan.action, DueAction::Skip);
        assert_eq!(plan.occurrence_utc, utc_ms(1));
        assert_eq!(plan.next_fire_utc, Some(utc_ms(3)));
    }

    #[test]
    fn skip_misfire_within_grace_runs_each_cursor() {
        let mut task = every_minute_task(MisfireMode::Skip, 300);
        task.misfire.overdue = SkipOverduePolicy::WithinGrace;
        let plan = plan_due_occurrence(&task, utc_ms(1), utc_ms(2))
            .expect("schedule is valid")
            .expect("cursor is due");
        assert_eq!(plan.action, DueAction::Run);
        assert_eq!(plan.occurrence_utc, utc_ms(1));
        assert_eq!(plan.next_fire_utc, Some(utc_ms(2)));
    }

    #[test]
    fn skip_misfire_coalesces_stale_backlog_and_advances_cursor() {
        let task = every_minute_task(MisfireMode::Skip, 60);

        let plan = plan_due_occurrence(&task, utc_ms(1), utc_ms(4))
            .expect("schedule is valid")
            .expect("cursor is due");

        assert_eq!(plan.action, DueAction::Skip);
        assert_eq!(plan.occurrence_utc, utc_ms(1));
        assert_eq!(plan.next_fire_utc, Some(utc_ms(5)));
    }

    #[test]
    fn run_once_uses_latest_occurrence_inside_grace() {
        let task = every_minute_task(MisfireMode::RunOnce, 180);

        let plan = plan_due_occurrence(&task, utc_ms(1), utc_ms(4))
            .expect("schedule is valid")
            .expect("cursor is due");

        assert_eq!(plan.action, DueAction::Run);
        assert_eq!(plan.occurrence_utc, utc_ms(4));
        assert_eq!(plan.next_fire_utc, Some(utc_ms(5)));
    }

    #[test]
    fn run_once_skips_when_no_occurrence_is_inside_grace() {
        let task = every_minute_task(MisfireMode::RunOnce, 0);
        let now = utc_ms(4) + 30_000;

        let plan = plan_due_occurrence(&task, utc_ms(1), now)
            .expect("schedule is valid")
            .expect("cursor is due");

        assert_eq!(plan.action, DueAction::Skip);
        assert_eq!(plan.occurrence_utc, utc_ms(1));
        assert_eq!(plan.next_fire_utc, Some(utc_ms(5)));
    }

    #[test]
    fn rejects_invalid_id_timeout_and_misfire_bounds() {
        for (needle, replacement, expected) in [
            ("id = \"review-project\"", "id = \"bad/id\"", "task id"),
            ("timeout_seconds = 1800", "timeout_seconds = 0", "timeout_seconds"),
            ("grace_seconds = 3600", "grace_seconds = 604801", "grace_seconds"),
        ] {
            let directory = tempfile::tempdir().expect("temporary workspace");
            let source = valid_in_workspace(directory.path()).replace(needle, replacement);
            let parsed = parse(&source).expect("candidate parses");
            let error = validate(&parsed).expect_err("invalid bound rejected");
            assert!(error.contains(expected), "{error}");
        }
    }
}
