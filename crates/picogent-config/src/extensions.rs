//! Local bundle manifest validation.
//!
//! Bundles are data files consumed by Picogent's existing agent, skill, command,
//! and tool loaders. This module validates the filesystem boundary before an
//! installer or runtime is allowed to read bundle members.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as FmtWrite;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

use base64::Engine;
use sha2::Digest;

pub const MANIFEST_FILE: &str = "picogent-extension.toml";
pub const CURRENT_MANIFEST_SCHEMA_VERSION: u32 = 1;
const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
const MAX_MEMBERS: usize = 256;
const MAX_HOOKS: usize = 32;
const MAX_HOOK_BINDING_BYTES: usize = 4096;
const MAX_MEMBER_BYTES: u64 = 512 * 1024;
const MAX_TOTAL_BYTES: u64 = 8 * 1024 * 1024;
const MAX_ARCHIVE_ENTRIES: usize = 1024;
const MAX_ARCHIVE_PATH_BYTES: usize = 1024;
const MAX_RESOURCE_SELECTION_BYTES: usize = 4096;
const MAX_SOURCE_RECORD_BYTES: usize = 4096;
const MAX_TRUST_FILE_BYTES: u64 = 64 * 1024;
const TRUST_FILE: &str = ".trusted-keys.toml";
const RESOURCE_KINDS: [&str; 4] = ["agents", "skills", "commands", "command_tools"];

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtensionResourceKind {
    Agents,
    Skills,
    Commands,
    CommandTools,
    Hooks,
}

impl ExtensionResourceKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Agents => "agents",
            Self::Skills => "skills",
            Self::Commands => "commands",
            Self::CommandTools => "command_tools",
            Self::Hooks => "hooks",
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ResourceSelection {
    version: u8,
    resources: Vec<ExtensionResourceKind>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ExtensionSource {
    pub url: String,
    pub commit: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct StoredExtensionSource {
    version: u8,
    source: ExtensionSource,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ExtensionManifest {
    /// Version of the extension manifest format, independent of bundle version.
    /// Omitted by legacy bundles and interpreted as schema version 1.
    #[serde(default = "default_manifest_schema_version")]
    pub schema_version: u32,
    pub id: String,
    pub version: String,
    pub description: String,
    /// Optional publisher identity. Its presence does not imply signature
    /// verification; trust is established only by a verified trusted key.
    #[serde(default)]
    pub publisher: Option<ExtensionPublisher>,
    /// Optional detached signature metadata. Unsigned bundles remain valid.
    #[serde(default)]
    pub signature: Option<ExtensionSignature>,
    #[serde(default)]
    pub agents: Vec<PathBuf>,
    #[serde(default)]
    pub skills: Vec<PathBuf>,
    #[serde(default)]
    pub commands: Vec<PathBuf>,
    #[serde(default)]
    pub command_tools: Vec<PathBuf>,
    /// Event bindings that invoke one of this bundle's command tools.
    #[serde(default)]
    pub hooks: Vec<ExtensionHook>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ExtensionPublisher {
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub key_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ExtensionSignature {
    pub algorithm: String,
    pub key_id: String,
    /// Base64-encoded detached Ed25519 signature bytes over the bundle digest.
    pub value: String,
}

fn default_manifest_schema_version() -> u32 {
    CURRENT_MANIFEST_SCHEMA_VERSION
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HookEvent {
    SessionStarted,
    PromptSubmitted,
    ToolCompleted,
    TurnCompleted,
}

impl HookEvent {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SessionStarted => "session_started",
            Self::PromptSubmitted => "prompt_submitted",
            Self::ToolCompleted => "tool_completed",
            Self::TurnCompleted => "turn_completed",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ExtensionHook {
    pub event: HookEvent,
    /// Unnamespaced command-tool ID from this bundle's `command_tools` files.
    pub tool: String,
}

/// Validated, runtime-ready binding stored in a materialized config asset.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HookBinding {
    pub event: HookEvent,
    /// Fully qualified Neurust tool name, including `command_`.
    pub tool: String,
}

/// Loads lifecycle bindings from Picogent's private, materialized config asset
/// roots. Project config directories are deliberately not treated as hook
/// sources; a bundle must first be installed and enabled by the user.
pub fn load_hook_bindings(
    config_dirs: &[PathBuf],
    data_dir: &Path,
) -> Result<Vec<HookBinding>, String> {
    let asset_root = data_dir
        .join("workspace-config-assets")
        .canonicalize()
        .unwrap_or_else(|_| data_dir.join("workspace-config-assets"));
    let mut bindings = Vec::new();
    for config_dir in config_dirs {
        let config_dir = config_dir.canonicalize().unwrap_or_else(|_| config_dir.clone());
        if !config_dir.starts_with(&asset_root) {
            continue;
        }
        let hooks_dir = config_dir.join("hooks");
        match fs::symlink_metadata(&hooks_dir) {
            Ok(metadata) if metadata.file_type().is_dir() => {}
            Ok(_) => {
                return Err(format!("invalid extension hook directory: {}", hooks_dir.display()));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(format!(
                    "cannot inspect extension hook directory {}: {error}",
                    hooks_dir.display()
                ));
            }
        }
        let entries = match fs::read_dir(&hooks_dir) {
            Ok(entries) => entries,
            Err(error) => {
                return Err(format!(
                    "cannot list extension hooks {}: {error}",
                    hooks_dir.display()
                ));
            }
        };
        for entry in entries {
            let entry = entry.map_err(|error| {
                format!("cannot read extension hook entry in {}: {error}", hooks_dir.display())
            })?;
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path).map_err(|error| {
                format!("cannot inspect extension hook {}: {error}", path.display())
            })?;
            if !metadata.file_type().is_file()
                || path.extension().is_none_or(|extension| extension != "toml")
            {
                return Err(format!("invalid extension hook file: {}", path.display()));
            }
            let contents = read_bounded_text(&path, MAX_HOOK_BINDING_BYTES)?;
            let binding: HookBinding = toml::from_str(&contents)
                .map_err(|error| format!("invalid extension hook {}: {error}", path.display()))?;
            validate_id(&binding.tool)?;
            if bindings.len() == MAX_HOOKS {
                return Err(format!("enabled extensions contain more than {MAX_HOOKS} hooks"));
            }
            bindings.push(binding);
        }
    }
    Ok(bindings)
}

#[derive(Debug)]
pub struct ValidatedBundle {
    pub root: PathBuf,
    pub manifest: ExtensionManifest,
    pub member_count: usize,
    pub total_bytes: u64,
    _staging: Option<tempfile::TempDir>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstalledExtension {
    pub id: String,
    pub version: String,
    pub path: PathBuf,
    pub enabled: bool,
    pub enabled_resources: Vec<ExtensionResourceKind>,
    pub source: Option<ExtensionSource>,
}

/// Result of validating a candidate commit against an installed Git bundle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtensionUpdateCheck {
    pub id: String,
    pub source: String,
    pub current_commit: String,
    pub candidate_commit: String,
    pub current_version: String,
    pub candidate_version: String,
    pub changed: bool,
}

/// Install a validated local bundle into Picogent's per-user extension store.
/// Existing IDs are left untouched; upgrades must be an explicit future action.
pub fn install_local(source: &Path, store: &Path) -> Result<InstalledExtension, String> {
    let bundle = validate_local_source(source)?;
    fs::create_dir_all(store)
        .map_err(|error| format!("cannot create extension store {}: {error}", store.display()))?;
    let destination = store.join(&bundle.manifest.id);
    if fs::symlink_metadata(&destination).is_ok() {
        return Err(format!(
            "extension `{}` is already installed; remove it before installing another version",
            bundle.manifest.id
        ));
    }

    let staging = stage_bundle(&bundle, store)?;
    let version = bundle.manifest.version;
    clear_source_record(store, &bundle.manifest.id)?;
    fs::rename(staging.path(), &destination).map_err(|error| {
        format!("cannot publish extension install {}: {error}", destination.display())
    })?;
    Ok(InstalledExtension {
        id: bundle.manifest.id,
        version,
        path: destination,
        enabled: false,
        enabled_resources: Vec::new(),
        source: None,
    })
}

/// Install a bundle from an exact Git commit. The repository is fetched without
/// checking out files, then its tracked tree is exported through `git archive`
/// and validated with the same manifest and member rules as local bundles.
pub fn install_git(source: &str, commit: &str, store: &Path) -> Result<InstalledExtension, String> {
    validate_git_commit(commit)?;
    validate_git_source(source)?;
    let staging = tempfile::Builder::new()
        .prefix("picogent-extension-git-")
        .tempdir()
        .map_err(|error| format!("cannot create Git extension staging directory: {error}"))?;
    let bundle = fetch_git_bundle(source, commit, staging.path())?;
    let mut installed = install_local(&bundle.root, store)?;
    let source_record =
        ExtensionSource { url: source.to_owned(), commit: commit.to_ascii_lowercase() };
    if let Err(error) = write_source_record(store, &installed.id, &source_record) {
        let cleanup = remove_installed(store, &installed.id);
        return match cleanup {
            Ok(()) => Err(error),
            Err(cleanup_error) => {
                Err(format!("{error}; additionally, could not roll back install: {cleanup_error}"))
            }
        };
    }
    installed.source = Some(source_record);
    Ok(installed)
}

/// Validate a new pinned commit without changing the installed bundle.
pub fn check_git_update(
    store: &Path,
    id: &str,
    candidate_commit: &str,
) -> Result<ExtensionUpdateCheck, String> {
    validate_id(id)?;
    validate_git_commit(candidate_commit)?;
    let installed = list_installed(store)?
        .into_iter()
        .find(|extension| extension.id == id)
        .ok_or_else(|| format!("extension `{id}` is not installed in this store"))?;
    let source = installed
        .source
        .clone()
        .ok_or_else(|| format!("extension `{id}` is not installed from a pinned Git source"))?;
    let staging = tempfile::Builder::new()
        .prefix("picogent-extension-check-")
        .tempdir()
        .map_err(|error| format!("cannot create Git extension check staging directory: {error}"))?;
    let bundle = fetch_git_bundle(&source.url, candidate_commit, staging.path())?;
    if bundle.manifest.id != id {
        return Err(format!(
            "candidate commit declares extension `{}`, expected `{id}`",
            bundle.manifest.id
        ));
    }
    Ok(ExtensionUpdateCheck {
        id: id.to_owned(),
        source: source.url,
        current_commit: source.commit.clone(),
        candidate_commit: candidate_commit.to_ascii_lowercase(),
        current_version: installed.version,
        candidate_version: bundle.manifest.version,
        changed: !source.commit.eq_ignore_ascii_case(candidate_commit),
    })
}

/// Replace an installed Git bundle with an explicitly pinned, validated commit.
/// Existing resource activation and command grants remain in place. Any failure
/// after the old directory is moved is rolled back before the error is returned.
pub fn update_git(
    store: &Path,
    id: &str,
    candidate_commit: &str,
) -> Result<InstalledExtension, String> {
    let check = check_git_update(store, id, candidate_commit)?;
    if !check.changed {
        return Err(format!("extension `{id}` is already pinned to {candidate_commit}"));
    }
    let installed = list_installed(store)?
        .into_iter()
        .find(|extension| extension.id == id)
        .ok_or_else(|| format!("extension `{id}` is not installed in this store"))?;
    let source = installed
        .source
        .clone()
        .ok_or_else(|| format!("extension `{id}` is not installed from a pinned Git source"))?;
    let staging = tempfile::Builder::new().prefix("picogent-extension-update-").tempdir().map_err(
        |error| format!("cannot create Git extension update staging directory: {error}"),
    )?;
    let bundle = fetch_git_bundle(&source.url, candidate_commit, staging.path())?;
    if bundle.manifest.id != id {
        return Err(format!(
            "candidate commit declares extension `{}`, expected `{id}`",
            bundle.manifest.id
        ));
    }
    let published = stage_bundle(&bundle, store)?;
    let target = store.join(id);
    let backup = tempfile::Builder::new()
        .prefix(".picogent-extension-backup-")
        .tempdir_in(store)
        .map_err(|error| format!("cannot create extension rollback directory: {error}"))?
        .keep();
    fs::rename(&target, &backup)
        .map_err(|error| format!("cannot stage installed extension `{id}` for update: {error}"))?;
    let publish_result = fs::rename(published.path(), &target);
    if let Err(error) = publish_result {
        let _ = fs::rename(&backup, &target);
        return Err(format!("cannot publish extension update `{id}`: {error}"));
    }

    let new_source =
        ExtensionSource { url: source.url.clone(), commit: candidate_commit.to_ascii_lowercase() };
    let provenance_result =
        clear_source_record(store, id).and_then(|()| write_source_record(store, id, &new_source));
    if let Err(error) = provenance_result {
        let _ = fs::remove_dir_all(&target);
        let _ = fs::rename(&backup, &target);
        let _ = clear_source_record(store, id);
        let _ = write_source_record(store, id, &source);
        return Err(format!("cannot activate extension update `{id}` provenance: {error}"));
    }
    fs::remove_dir_all(&backup).map_err(|error| {
        format!("extension `{id}` updated, but rollback cleanup failed: {error}")
    })?;
    list_installed(store)?
        .into_iter()
        .find(|extension| extension.id == id)
        .ok_or_else(|| format!("updated extension `{id}` disappeared from the store"))
}

fn fetch_git_bundle(
    source: &str,
    commit: &str,
    staging_root: &Path,
) -> Result<ValidatedBundle, String> {
    validate_git_commit(commit)?;
    validate_git_source(source)?;
    let repository = staging_root.join("repository");
    run_git(None, &["init", "--quiet"], Some(&repository), "initialize repository")?;
    run_git(Some(&repository), &["remote", "add", "origin", source], None, "add remote")?;
    run_git(
        Some(&repository),
        &["fetch", "--depth=1", "--no-tags", "origin", commit],
        None,
        "fetch pinned commit",
    )?;
    run_git(
        Some(&repository),
        &["update-ref", "refs/picogent/pinned", "FETCH_HEAD"],
        None,
        "record fetched commit",
    )?;
    let actual = git_output(&repository, &["rev-parse", "refs/picogent/pinned"])?;
    if !actual.eq_ignore_ascii_case(commit) {
        return Err("Git server returned a different commit than the requested pin".to_owned());
    }
    let tar = git_archive(&repository, commit)?;
    let bundle_root = staging_root.join("bundle");
    fs::create_dir(&bundle_root)
        .map_err(|error| format!("cannot create Git bundle staging directory: {error}"))?;
    extract_git_archive(&tar, &bundle_root)?;
    validate_directory(&bundle_root)
}

fn stage_bundle(bundle: &ValidatedBundle, store: &Path) -> Result<tempfile::TempDir, String> {
    let staging = tempfile::Builder::new()
        .prefix(".picogent-extension-install-")
        .tempdir_in(store)
        .map_err(|error| format!("cannot create extension install staging directory: {error}"))?;
    let mut members = vec![PathBuf::from(MANIFEST_FILE)];
    members.extend(bundle.manifest.agents.iter().cloned());
    members.extend(bundle.manifest.skills.iter().cloned());
    members.extend(bundle.manifest.commands.iter().cloned());
    members.extend(bundle.manifest.command_tools.iter().cloned());
    for member in members {
        let source_path = bundle.root.join(&member);
        let target_path = staging.path().join(&member);
        let parent = target_path.parent().expect("validated bundle member has parent");
        fs::create_dir_all(parent).map_err(|error| {
            format!("cannot create extension install directory {}: {error}", parent.display())
        })?;
        fs::copy(&source_path, &target_path).map_err(|error| {
            format!("cannot copy extension member {}: {error}", member.display())
        })?;
    }
    validate_directory(staging.path())?;
    Ok(staging)
}

fn validate_git_commit(commit: &str) -> Result<(), String> {
    if !matches!(commit.len(), 40 | 64) || !commit.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(
            "Git extension installs require a full 40- or 64-character commit ID".to_owned()
        );
    }
    Ok(())
}

fn validate_git_source(source: &str) -> Result<(), String> {
    if source.bytes().any(|byte| byte.is_ascii_control()) {
        return Err("Git source must not contain control characters".to_owned());
    }
    if let Some(scp_source) = source.strip_prefix("git@") {
        let Some((host, path)) = scp_source.split_once(':') else {
            return Err("Git source must be an HTTPS, SSH, or Git remote URL".to_owned());
        };
        if host.is_empty()
            || path.is_empty()
            || source.bytes().any(|byte| byte.is_ascii_whitespace())
        {
            return Err("Git source must be an HTTPS, SSH, or Git remote URL".to_owned());
        }
        return Ok(());
    }
    let url = url::Url::parse(source)
        .map_err(|_| "Git source must be an HTTPS, SSH, or Git remote URL".to_owned())?;
    if !matches!(url.scheme(), "https" | "ssh" | "git") && url.scheme() != "file" {
        return Err("Git source must be an HTTPS, SSH, Git, or file URL".to_owned());
    }
    if (url.scheme() != "file" && url.host_str().is_none())
        || (url.scheme() == "file" && !url.path().starts_with('/'))
        || (url.scheme() != "ssh" && !url.username().is_empty())
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(
            "Git source must be an HTTPS, SSH, Git, or file URL without embedded credentials"
                .to_owned(),
        );
    }
    Ok(())
}

fn git_command(repository: Option<&Path>, args: &[&str]) -> std::process::Command {
    let mut command = std::process::Command::new("git");
    command.args([
        "-c",
        "protocol.allow=never",
        "-c",
        "protocol.https.allow=always",
        "-c",
        "protocol.ssh.allow=always",
        "-c",
        "protocol.git.allow=always",
        "-c",
        "protocol.file.allow=always",
    ]);
    if let Some(repository) = repository {
        command.arg("-C").arg(repository);
    }
    command.args(args).env("GIT_TERMINAL_PROMPT", "0").env("GCM_INTERACTIVE", "Never");
    command
}

fn run_git(
    repository: Option<&Path>,
    args: &[&str],
    init_path: Option<&Path>,
    operation: &str,
) -> Result<(), String> {
    let mut command = git_command(repository, args);
    if let Some(path) = init_path {
        command.arg(path);
    }
    let status = command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map_err(|error| format!("cannot {operation} for Git extension: {error}"))?;
    if !status.success() {
        return Err(format!("could not {operation} for Git extension (git exited with {status})"));
    }
    Ok(())
}

fn git_output(repository: &Path, args: &[&str]) -> Result<String, String> {
    let output = git_command(Some(repository), args)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .map_err(|error| format!("cannot verify fetched Git commit: {error}"))?;
    if !output.status.success() {
        return Err("could not verify fetched Git commit".to_owned());
    }
    String::from_utf8(output.stdout)
        .map(|value| value.trim().to_owned())
        .map_err(|_| "Git returned an invalid commit ID".to_owned())
}

fn git_archive(repository: &Path, commit: &str) -> Result<Vec<u8>, String> {
    let max_bytes = MAX_TOTAL_BYTES.saturating_add((MAX_ARCHIVE_ENTRIES as u64) * 1024);
    let mut child = git_command(Some(repository), &["archive", "--format=tar", commit])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|error| format!("cannot export pinned Git bundle: {error}"))?;
    let mut archive = Vec::new();
    let stdout = child.stdout.take().ok_or_else(|| "Git archive has no output pipe".to_owned())?;
    stdout
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut archive)
        .map_err(|error| format!("cannot read pinned Git bundle: {error}"))?;
    if archive.len() as u64 > max_bytes {
        let _ = child.kill();
        let _ = child.wait();
        return Err("Git extension archive exceeds the 9 MiB input limit".to_owned());
    }
    let status = child.wait().map_err(|error| format!("cannot finish Git archive: {error}"))?;
    if !status.success() {
        return Err("Git could not export the pinned commit".to_owned());
    }
    Ok(archive)
}

fn extract_git_archive(archive: &[u8], root: &Path) -> Result<(), String> {
    let mut tar = tar::Archive::new(std::io::Cursor::new(archive));
    let entries = tar.entries().map_err(|error| format!("invalid Git archive: {error}"))?;
    let mut files = HashSet::new();
    let mut directories = HashSet::new();
    let mut total = 0_u64;
    let mut count = 0_usize;
    for entry in entries {
        let mut entry = entry.map_err(|error| format!("invalid Git archive entry: {error}"))?;
        count += 1;
        if count > MAX_ARCHIVE_ENTRIES {
            return Err(format!("Git archive contains more than {MAX_ARCHIVE_ENTRIES} entries"));
        }
        let archive_path = entry
            .path()
            .map_err(|error| format!("invalid Git archive path: {error}"))?
            .into_owned();
        let entry_type = entry.header().entry_type();
        if entry_type.is_pax_global_extensions() {
            if entry.size() > 16 * 1024 {
                return Err("Git archive metadata exceeds the 16 KiB limit".to_owned());
            }
            let mut metadata = Vec::with_capacity(entry.size() as usize);
            entry
                .by_ref()
                .take(16 * 1024 + 1)
                .read_to_end(&mut metadata)
                .map_err(|error| format!("cannot read Git archive metadata: {error}"))?;
            if metadata.len() as u64 != entry.size() {
                return Err("Git archive metadata has an invalid size".to_owned());
            }
            continue;
        }
        if entry_type.is_pax_local_extensions() {
            return Err("Git archive contains unsupported per-file metadata".to_owned());
        }
        if archive_path.as_os_str().len() > MAX_ARCHIVE_PATH_BYTES {
            return Err("Git archive path exceeds the 1024 byte limit".to_owned());
        }
        let path = normalize_archive_path(&archive_path)?;
        if entry_type.is_dir() {
            if !path.as_os_str().is_empty() {
                directories.insert(path.clone());
                fs::create_dir_all(root.join(path))
                    .map_err(|error| format!("cannot stage Git bundle directory: {error}"))?;
            }
            continue;
        }
        if !entry_type.is_file() || path.as_os_str().is_empty() {
            return Err(format!(
                "Git archive contains an unsupported entry: {}",
                archive_path.display()
            ));
        }
        if !files.insert(path.clone()) {
            return Err(format!("Git archive repeats a file: {}", path.display()));
        }
        if files.len() > MAX_MEMBERS + 1 {
            return Err(format!("Git archive contains more than {} files", MAX_MEMBERS + 1));
        }
        let size = entry.size();
        if size > MAX_MEMBER_BYTES.max(MAX_MANIFEST_BYTES) {
            return Err(format!("Git archive member is too large: {}", path.display()));
        }
        total = total.saturating_add(size);
        if total > MAX_TOTAL_BYTES {
            return Err(format!("Git archive contents exceed the {MAX_TOTAL_BYTES} byte limit"));
        }
        let destination = root.join(&path);
        let parent = destination.parent().expect("validated archive member has a parent");
        fs::create_dir_all(parent)
            .map_err(|error| format!("cannot stage Git bundle directory: {error}"))?;
        let mut output =
            OpenOptions::new().write(true).create_new(true).open(&destination).map_err(
                |error| format!("cannot stage Git archive member {}: {error}", path.display()),
            )?;
        let mut contents = Vec::with_capacity(size.min(MAX_MEMBER_BYTES) as usize);
        entry.by_ref().take(size.saturating_add(1)).read_to_end(&mut contents).map_err(
            |error| format!("cannot read Git archive member {}: {error}", path.display()),
        )?;
        if contents.len() as u64 != size {
            return Err(format!("Git archive member has an invalid size: {}", path.display()));
        }
        output.write_all(&contents).map_err(|error| {
            format!("cannot stage Git archive member {}: {error}", path.display())
        })?;
    }
    let bundle = validate_directory(root)?;
    let expected = std::iter::once(PathBuf::from(MANIFEST_FILE))
        .chain(bundle.manifest.agents.iter().cloned())
        .chain(bundle.manifest.skills.iter().cloned())
        .chain(bundle.manifest.commands.iter().cloned())
        .chain(bundle.manifest.command_tools.iter().cloned())
        .collect::<HashSet<_>>();
    if files != expected {
        return Err("Git archive files do not exactly match the extension manifest".to_owned());
    }
    if let Some(directory) = directories
        .iter()
        .find(|directory| !expected.iter().any(|member| member.starts_with(directory)))
    {
        return Err(format!("Git archive contains undeclared directory: {}", directory.display()));
    }
    Ok(())
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct TrustedKeysFile {
    version: u8,
    #[serde(default)]
    keys: BTreeMap<String, String>,
}

/// Adds or replaces one trusted Ed25519 publisher key for an extension store.
pub fn trust_key(store: &Path, key_id: &str, public_key: &str) -> Result<(), String> {
    validate_publisher_field("trusted key_id", key_id, 256, |byte| {
        byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b':' | b'_' | b'-' | b'/')
    })?;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(public_key)
        .map_err(|_| "trusted publisher key must be standard base64".to_owned())?;
    if decoded.len() != 32 {
        return Err("trusted Ed25519 publisher keys must decode to 32 bytes".to_owned());
    }
    fs::create_dir_all(store)
        .map_err(|error| format!("cannot create extension store {}: {error}", store.display()))?;
    let path = store.join(TRUST_FILE);
    let mut keys = load_trusted_keys(store)?;
    keys.insert(key_id.to_owned(), public_key.to_owned());
    let contents = toml::to_string_pretty(&TrustedKeysFile { version: 1, keys })
        .map_err(|error| format!("cannot encode trusted extension keys: {error}"))?;
    let mut temporary = tempfile::NamedTempFile::new_in(store)
        .map_err(|error| format!("cannot stage trusted extension keys: {error}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temporary
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|error| format!("cannot restrict trusted extension keys: {error}"))?;
    }
    temporary
        .write_all(contents.as_bytes())
        .and_then(|()| temporary.as_file().sync_all())
        .map_err(|error| format!("cannot write trusted extension keys: {error}"))?;
    temporary
        .persist(path)
        .map_err(|error| format!("cannot activate trusted extension keys: {error}"))?;
    Ok(())
}

fn load_trusted_keys(store: &Path) -> Result<BTreeMap<String, String>, String> {
    let path = store.join(TRUST_FILE);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(format!("cannot inspect trusted extension keys: {error}")),
    };
    if !metadata.file_type().is_file() {
        return Err("trusted extension keys must be a regular file".to_owned());
    }
    let file = fs::File::open(&path)
        .map_err(|error| format!("cannot read trusted extension keys: {error}"))?;
    let mut contents = String::new();
    file.take(MAX_TRUST_FILE_BYTES + 1)
        .read_to_string(&mut contents)
        .map_err(|error| format!("cannot read trusted extension keys: {error}"))?;
    if contents.len() as u64 > MAX_TRUST_FILE_BYTES {
        return Err("trusted extension keys exceed the 64 KiB limit".to_owned());
    }
    let file: TrustedKeysFile = toml::from_str(&contents)
        .map_err(|error| format!("trusted extension keys are invalid: {error}"))?;
    if file.version != 1 {
        return Err(format!("unsupported trusted extension keys version {}", file.version));
    }
    for (key_id, value) in &file.keys {
        validate_publisher_field("trusted key_id", key_id, 256, |byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b':' | b'_' | b'-' | b'/')
        })?;
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(value)
            .map_err(|_| format!("trusted publisher key `{key_id}` is not standard base64"))?;
        if decoded.len() != 32 {
            return Err(format!("trusted publisher key `{key_id}` must decode to 32 bytes"));
        }
    }
    Ok(file.keys)
}

fn signature_message(bundle: &ValidatedBundle) -> Result<[u8; 32], String> {
    let mut manifest = bundle.manifest.clone();
    manifest.signature = None;
    let manifest = toml::to_string(&manifest)
        .map_err(|error| format!("cannot encode extension signature manifest: {error}"))?;
    let mut members = manifest_members(&bundle.manifest);
    members.sort();
    let mut digest = sha2::Sha256::new();
    digest.update(b"picogent-extension-signature-v1\0");
    digest.update(manifest.as_bytes());
    for member in members {
        digest.update(member.as_os_str().as_encoded_bytes());
        digest.update([0]);
        let path = bundle.root.join(&member);
        let contents = fs::read(&path).map_err(|error| {
            format!("cannot read extension member {}: {error}", member.display())
        })?;
        if contents.len() as u64 > MAX_MEMBER_BYTES {
            return Err(format!("extension member {} exceeds the size limit", member.display()));
        }
        digest.update(&contents);
        digest.update([0]);
    }
    Ok(digest.finalize().into())
}

fn manifest_members(manifest: &ExtensionManifest) -> Vec<PathBuf> {
    manifest
        .agents
        .iter()
        .chain(&manifest.skills)
        .chain(&manifest.commands)
        .chain(&manifest.command_tools)
        .cloned()
        .collect()
}

fn signature_status(store: &Path, bundle: &ValidatedBundle) -> Result<&'static str, String> {
    let Some(signature) = &bundle.manifest.signature else { return Ok("unsigned") };
    let keys = load_trusted_keys(store)?;
    let Some(public_key) = keys.get(&signature.key_id) else { return Ok("untrusted") };
    let public_key = base64::engine::general_purpose::STANDARD
        .decode(public_key)
        .map_err(|_| "trusted publisher key is invalid base64".to_owned())?;
    let signature_bytes = base64::engine::general_purpose::STANDARD
        .decode(&signature.value)
        .map_err(|_| "extension signature is invalid base64".to_owned())?;
    let message = signature_message(bundle)?;
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, public_key)
        .verify(&message, &signature_bytes)
        .map_err(|_| {
            format!("extension signature failed for trusted key `{}`", signature.key_id)
        })?;
    Ok("verified")
}

/// List valid bundles from the per-user extension store.
pub fn list_installed(store: &Path) -> Result<Vec<InstalledExtension>, String> {
    let entries = match fs::read_dir(store) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(format!("cannot read extension store {}: {error}", store.display()));
        }
    };
    let mut installed = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| format!("cannot read extension store entry: {error}"))?;
        let file_type = entry
            .file_type()
            .map_err(|error| format!("cannot inspect extension store entry: {error}"))?;
        if !file_type.is_dir() || entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        let bundle = validate_directory(&entry.path()).map_err(|error| {
            format!("installed extension at {} is invalid: {error}", entry.path().display())
        })?;
        signature_status(store, &bundle).map_err(|error| {
            format!(
                "installed extension at {} failed signature verification: {error}",
                entry.path().display()
            )
        })?;
        if entry.file_name().to_string_lossy() != bundle.manifest.id {
            return Err(format!(
                "installed extension directory {} does not match manifest ID `{}`",
                entry.path().display(),
                bundle.manifest.id
            ));
        }
        let id = bundle.manifest.id.clone();
        let enabled_resources = enabled_resources(store, &id, &bundle.manifest)?;
        installed.push(InstalledExtension {
            id,
            version: bundle.manifest.version,
            path: entry.path(),
            enabled: !enabled_resources.is_empty(),
            enabled_resources,
            source: read_source_record(store, &bundle.manifest.id)?,
        });
    }
    installed.sort_by(|left, right| left.id.cmp(&right.id));
    Ok(installed)
}

/// Format an installed bundle's declared resources and command-tool authority.
///
/// Fixed command arguments are deliberately summarized by count because bundle
/// authors may place credentials in them. Tool calls still need the active
/// session or task's normal permission grant.
pub fn inspect_installed(store: &Path, id: &str) -> Result<String, String> {
    validate_id(id)?;
    let installed = list_installed(store)?
        .into_iter()
        .find(|extension| extension.id == id)
        .ok_or_else(|| format!("extension `{id}` is not installed in this store"))?;
    let bundle = validate_directory(&installed.path)?;
    if bundle.manifest.id != id {
        return Err(format!("extension directory does not match manifest ID `{id}`"));
    }
    let canonical_store = store
        .canonicalize()
        .map_err(|error| format!("cannot resolve extension store {}: {error}", store.display()))?;
    if !bundle.root.starts_with(&canonical_store) {
        return Err(format!("extension `{id}` resolves outside its store"));
    }
    let signature_state = signature_status(store, &bundle)?;

    let mut output = String::new();
    let manifest = &bundle.manifest;
    let state = if installed.enabled { "enabled" } else { "disabled" };
    let resources = if installed.enabled_resources.is_empty() {
        "none".to_owned()
    } else {
        installed.enabled_resources.iter().map(|kind| kind.as_str()).collect::<Vec<_>>().join(", ")
    };
    let _ = writeln!(
        output,
        "{} v{} — {state}",
        safe_extension_text(&manifest.id),
        safe_extension_text(&manifest.version)
    );
    if let Some(source) = &installed.source {
        let _ = writeln!(
            output,
            "source: {}\ncommit: {}",
            safe_extension_text(&source.url),
            safe_extension_text(&source.commit)
        );
    }
    let _ = writeln!(output, "{}", safe_extension_text(&manifest.description));
    match (&manifest.publisher, &manifest.signature) {
        (None, None) => {
            let _ = writeln!(output, "publisher: unsigned local metadata");
        }
        (Some(publisher), None) => {
            let _ = writeln!(
                output,
                "publisher: {}{} (signature not declared)",
                safe_extension_text(&publisher.id),
                publisher.name.as_deref().map_or(String::new(), |name| {
                    format!(" — {}", safe_extension_text(name))
                })
            );
        }
        (Some(publisher), Some(signature)) => {
            let _ = writeln!(
                output,
                "publisher: {}{}",
                safe_extension_text(&publisher.id),
                publisher.name.as_deref().map_or(String::new(), |name| {
                    format!(" — {}", safe_extension_text(name))
                })
            );
            let _ = writeln!(
                output,
                "signature: declared {}, key {} ({signature_state})",
                safe_extension_text(&signature.algorithm),
                safe_extension_text(&signature.key_id)
            );
        }
        (None, Some(_)) => {
            unreachable!("manifest validation rejects signatures without publishers")
        }
    }
    let _ = writeln!(output, "Enabled resources: {resources}");
    let _ = writeln!(output, "\nDeclared resources:");
    for (kind, paths) in [
        ("agents", &manifest.agents),
        ("skills", &manifest.skills),
        ("commands", &manifest.commands),
        ("command_tools", &manifest.command_tools),
    ] {
        if !paths.is_empty() {
            let _ = writeln!(output, "  {kind}:");
            for path in paths {
                let _ =
                    writeln!(output, "    {}", safe_extension_text(&path.display().to_string()));
            }
        }
    }

    if manifest.command_tools.is_empty() {
        let _ = writeln!(output, "\nCommand tools: none");
    } else {
        let _ = writeln!(output, "\nCommand tools:");
        for member in &manifest.command_tools {
            let path = bundle.root.join(member);
            let source = read_bounded_text(&path, MAX_MEMBER_BYTES as usize)?;
            let tool: toml::Value = toml::from_str(&source)
                .map_err(|error| format!("invalid command tool {}: {error}", member.display()))?;
            let id = tool
                .get("id")
                .and_then(toml::Value::as_str)
                .ok_or_else(|| format!("command tool {} must declare an id", member.display()))?;
            validate_command_tool_id(id)?;
            let description = tool
                .get("description")
                .and_then(toml::Value::as_str)
                .map(safe_extension_text)
                .unwrap_or_else(|| "(missing description)".to_owned());
            let executable = tool
                .get("executable")
                .and_then(toml::Value::as_str)
                .map(safe_extension_text)
                .unwrap_or_else(|| "(missing executable)".to_owned());
            let argument_count =
                tool.get("args").and_then(toml::Value::as_array).map_or(0, Vec::len);
            let _ = writeln!(output, "  command_{}-{id}", safe_extension_text(&manifest.id));
            let _ = writeln!(output, "    {description}");
            let _ = writeln!(output, "    executable: {executable}");
            let _ = writeln!(output, "    fixed arguments: {argument_count} (values hidden)");

            let destinations = tool
                .get("destinations")
                .and_then(toml::Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|destination| {
                    let host = destination.get("host")?.as_str()?;
                    let port = destination.get("port")?.as_integer()?;
                    Some(format!("{}:{port}", safe_extension_text(host)))
                })
                .collect::<Vec<_>>();
            let network =
                if destinations.is_empty() { "none".to_owned() } else { destinations.join(", ") };
            let _ = writeln!(output, "    declared network destinations: {network}");
            if let Some(schema) = tool.get("input_schema") {
                let properties = schema
                    .get("properties")
                    .and_then(toml::Value::as_table)
                    .map(|properties| {
                        properties
                            .keys()
                            .take(32)
                            .map(|name| safe_extension_text(name))
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                let required = schema
                    .get("required")
                    .and_then(toml::Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(toml::Value::as_str)
                    .take(32)
                    .map(safe_extension_text)
                    .collect::<Vec<_>>();
                let _ = writeln!(
                    output,
                    "    input fields: {}",
                    if properties.is_empty() { "none".to_owned() } else { properties.join(", ") }
                );
                if !required.is_empty() {
                    let _ = writeln!(output, "    required fields: {}", required.join(", "));
                }
            }
        }
    }

    if !manifest.hooks.is_empty() {
        let _ = writeln!(output, "\nObservational hooks:");
        for hook in &manifest.hooks {
            let _ = writeln!(
                output,
                "  {} → command_{}-{}",
                hook.event.as_str(),
                safe_extension_text(&manifest.id),
                safe_extension_text(&hook.tool)
            );
        }
    }
    let _ = writeln!(
        output,
        "\nCommand-tool activation does not grant permission to run tools or access their declared network destinations. Each call remains subject to the session or task policy."
    );
    Ok(output)
}

/// Resolve an unprefixed command-tool ID to its installed bundle-qualified tool name.
pub fn installed_command_tool_name(
    store: &Path,
    bundle_id: &str,
    tool_id: &str,
) -> Result<String, String> {
    validate_id(bundle_id)?;
    validate_command_tool_id(tool_id)?;
    let installed = list_installed(store)?
        .into_iter()
        .find(|extension| extension.id == bundle_id)
        .ok_or_else(|| format!("extension `{bundle_id}` is not installed in this store"))?;
    let bundle = validate_directory(&installed.path)?;
    let canonical_store = store
        .canonicalize()
        .map_err(|error| format!("cannot resolve extension store {}: {error}", store.display()))?;
    if bundle.manifest.id != bundle_id || !bundle.root.starts_with(&canonical_store) {
        return Err(format!("extension `{bundle_id}` does not resolve to its installed bundle"));
    }
    for member in &bundle.manifest.command_tools {
        let source = read_bounded_text(&bundle.root.join(member), MAX_MEMBER_BYTES as usize)?;
        let tool: toml::Value = toml::from_str(&source)
            .map_err(|error| format!("invalid command tool {}: {error}", member.display()))?;
        let declared_id = tool
            .get("id")
            .and_then(toml::Value::as_str)
            .ok_or_else(|| format!("command tool {} must declare an id", member.display()))?;
        validate_command_tool_id(declared_id)?;
        if declared_id == tool_id {
            return Ok(format!("command_{bundle_id}-{tool_id}"));
        }
    }
    Err(format!("extension `{bundle_id}` has no command tool `{tool_id}`"))
}

fn safe_extension_text(value: &str) -> String {
    value.chars().filter(|character| !character.is_control()).take(512).collect()
}

fn validate_command_tool_id(id: &str) -> Result<(), String> {
    if id.is_empty()
        || id.len() > 48
        || !id.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_' || byte == b'-'
        })
    {
        return Err(format!("invalid command tool id `{id}`"));
    }
    Ok(())
}

/// Enable an installed bundle for inclusion in the next workspace config reload.
pub fn enable_installed(store: &Path, id: &str) -> Result<(), String> {
    set_installed_enabled(store, id, true)
}

/// Disable an installed bundle for inclusion in the next workspace config reload.
pub fn disable_installed(store: &Path, id: &str) -> Result<(), String> {
    set_installed_enabled(store, id, false)
}

/// Enable or disable one resource category in an installed bundle.
///
/// Hook activation includes the bundle's command tools because lifecycle
/// bindings dispatch through those tools. Disabling command tools also
/// disables hooks.
pub fn set_installed_resource_enabled(
    store: &Path,
    id: &str,
    kind: ExtensionResourceKind,
    enabled: bool,
) -> Result<(), String> {
    validate_id(id)?;
    let target = store.join(id);
    let metadata = fs::symlink_metadata(&target)
        .map_err(|error| format!("cannot inspect installed extension `{id}`: {error}"))?;
    if !metadata.file_type().is_dir() {
        return Err(format!("installed extension path is not a directory: {}", target.display()));
    }
    let bundle = validate_directory(&target)
        .map_err(|error| format!("cannot update extension `{id}`: {error}"))?;
    if bundle.manifest.id != id {
        return Err(format!("extension directory does not match manifest ID `{id}`"));
    }
    let available = available_resource_kinds(&bundle.manifest);
    if !available.contains(&kind) {
        return Err(format!("extension `{id}` has no `{}` resources", kind.as_str()));
    }

    let mut selected = enabled_resources(store, id, &bundle.manifest)?;
    if enabled {
        if !selected.contains(&kind) {
            selected.push(kind);
        }
        if kind == ExtensionResourceKind::Hooks
            && !selected.contains(&ExtensionResourceKind::CommandTools)
        {
            selected.push(ExtensionResourceKind::CommandTools);
        }
    } else {
        selected.retain(|selected_kind| *selected_kind != kind);
        if kind == ExtensionResourceKind::CommandTools {
            selected.retain(|selected_kind| *selected_kind != ExtensionResourceKind::Hooks);
        }
    }
    selected.sort();
    write_resource_selection(store, id, &selected)?;
    clear_legacy_enabled_marker(store, id)
}

fn set_installed_enabled(store: &Path, id: &str, enabled: bool) -> Result<(), String> {
    validate_id(id)?;
    let target = store.join(id);
    let target_metadata = fs::symlink_metadata(&target)
        .map_err(|error| format!("cannot inspect installed extension `{id}`: {error}"))?;
    if !target_metadata.file_type().is_dir() {
        return Err(format!("installed extension path is not a directory: {}", target.display()));
    }
    let bundle = validate_directory(&target)
        .map_err(|error| format!("cannot update extension `{id}`: {error}"))?;
    if bundle.manifest.id != id {
        return Err(format!("extension directory does not match manifest ID `{id}`"));
    }
    clear_resource_selection(store, id)?;
    let state = store.join(".enabled");
    let marker = state.join(id);
    if enabled {
        match fs::symlink_metadata(&state) {
            Ok(metadata) if metadata.file_type().is_dir() => {}
            Ok(_) => return Err(format!("unsafe extension state directory: {}", state.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(&state).map_err(|error| {
                    format!("cannot create extension state directory {}: {error}", state.display())
                })?;
            }
            Err(error) => {
                return Err(format!(
                    "cannot inspect extension state directory {}: {error}",
                    state.display()
                ));
            }
        }
        match fs::symlink_metadata(&marker) {
            Ok(metadata) if metadata.file_type().is_file() => Ok(()),
            Ok(_) => Err(format!("unsafe extension enable marker: {}", marker.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&marker)
                .map(|_| ())
                .map_err(|error| format!("cannot enable extension `{id}`: {error}")),
            Err(error) => {
                Err(format!("cannot inspect extension marker {}: {error}", marker.display()))
            }
        }
    } else {
        match fs::symlink_metadata(&state) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(format!(
                "cannot inspect extension state directory {}: {error}",
                state.display()
            )),
            Ok(metadata) if !metadata.file_type().is_dir() => {
                Err(format!("unsafe extension state directory: {}", state.display()))
            }
            Ok(_) => match fs::symlink_metadata(&marker) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => {
                    Err(format!("cannot inspect extension marker {}: {error}", marker.display()))
                }
                Ok(metadata) if metadata.file_type().is_file() => fs::remove_file(&marker)
                    .map_err(|error| format!("cannot disable extension `{id}`: {error}")),
                Ok(_) => Err(format!("unsafe extension enable marker: {}", marker.display())),
            },
        }
    }
}

fn enabled_resources(
    store: &Path,
    id: &str,
    manifest: &ExtensionManifest,
) -> Result<Vec<ExtensionResourceKind>, String> {
    let state = store.join(".enabled");
    match fs::symlink_metadata(&state) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!(
                "cannot inspect extension state directory {}: {error}",
                state.display()
            ));
        }
        Ok(metadata) if metadata.file_type().is_dir() => {}
        Ok(_) => return Err(format!("unsafe extension state directory: {}", state.display())),
    }
    let marker = state.join(id);
    match fs::symlink_metadata(&marker) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!("cannot inspect extension marker {}: {error}", marker.display()));
        }
        Ok(metadata) if metadata.file_type().is_file() => {
            return Ok(available_resource_kinds(manifest));
        }
        Ok(_) => return Err(format!("unsafe extension enable marker: {}", marker.display())),
    }
    let selection_directory = store.join(".enabled_resources");
    match fs::symlink_metadata(&selection_directory) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(format!(
                "cannot inspect extension resource state directory {}: {error}",
                selection_directory.display()
            ));
        }
        Ok(metadata) if metadata.file_type().is_dir() => {}
        Ok(_) => {
            return Err(format!(
                "unsafe extension resource state directory: {}",
                selection_directory.display()
            ));
        }
    }
    let selection_path = resource_selection_path(store, id);
    match fs::symlink_metadata(&selection_path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(format!(
            "cannot inspect extension resource selection {}: {error}",
            selection_path.display()
        )),
        Ok(metadata) if metadata.file_type().is_file() => {
            let source = read_bounded_text(&selection_path, MAX_RESOURCE_SELECTION_BYTES)?;
            let selection: ResourceSelection = toml::from_str(&source).map_err(|error| {
                format!("invalid resource selection for extension `{id}`: {error}")
            })?;
            if selection.version != 1 {
                return Err(format!("unsupported resource selection version for `{id}`"));
            }
            let available = available_resource_kinds(manifest);
            let mut selected = selection.resources;
            selected.sort();
            if selected.iter().any(|kind| !available.contains(kind))
                || selected.windows(2).any(|pair| pair[0] == pair[1])
                || selected.contains(&ExtensionResourceKind::Hooks)
                    && !selected.contains(&ExtensionResourceKind::CommandTools)
            {
                return Err(format!("invalid resource selection for extension `{id}`"));
            }
            Ok(selected)
        }
        Ok(_) => Err(format!("unsafe extension resource selection: {}", selection_path.display())),
    }
}

fn available_resource_kinds(manifest: &ExtensionManifest) -> Vec<ExtensionResourceKind> {
    let mut available = Vec::new();
    if !manifest.agents.is_empty() {
        available.push(ExtensionResourceKind::Agents);
    }
    if !manifest.skills.is_empty() {
        available.push(ExtensionResourceKind::Skills);
    }
    if !manifest.commands.is_empty() {
        available.push(ExtensionResourceKind::Commands);
    }
    if !manifest.command_tools.is_empty() {
        available.push(ExtensionResourceKind::CommandTools);
    }
    if !manifest.hooks.is_empty() {
        available.push(ExtensionResourceKind::Hooks);
    }
    available
}

fn resource_selection_path(store: &Path, id: &str) -> PathBuf {
    store.join(".enabled_resources").join(format!("{id}.toml"))
}

fn source_record_path(store: &Path, id: &str) -> PathBuf {
    store.join(".sources").join(format!("{id}.toml"))
}

fn source_record_directory(store: &Path, create: bool) -> Result<Option<PathBuf>, String> {
    let directory = store.join(".sources");
    match fs::symlink_metadata(&directory) {
        Ok(metadata) if metadata.file_type().is_dir() => Ok(Some(directory)),
        Ok(_) => Err(format!("unsafe extension source record directory: {}", directory.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && !create => Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir(&directory).map_err(|error| {
                format!(
                    "cannot create extension source record directory {}: {error}",
                    directory.display()
                )
            })?;
            Ok(Some(directory))
        }
        Err(error) => Err(format!(
            "cannot inspect extension source record directory {}: {error}",
            directory.display()
        )),
    }
}

fn read_source_record(store: &Path, id: &str) -> Result<Option<ExtensionSource>, String> {
    let Some(_) = source_record_directory(store, false)? else { return Ok(None) };
    let path = source_record_path(store, id);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!("cannot inspect extension source record `{id}`: {error}"));
        }
    };
    if !metadata.file_type().is_file() || metadata.len() > MAX_SOURCE_RECORD_BYTES as u64 {
        return Err(format!("invalid extension source record: {}", path.display()));
    }
    let text = read_bounded_text(&path, MAX_SOURCE_RECORD_BYTES)?;
    let record: StoredExtensionSource = toml::from_str(&text)
        .map_err(|error| format!("invalid extension source record `{id}`: {error}"))?;
    if record.version != 1 {
        return Err(format!("unsupported extension source record version for `{id}`"));
    }
    validate_git_source(&record.source.url)?;
    validate_git_commit(&record.source.commit)?;
    Ok(Some(record.source))
}

fn write_source_record(store: &Path, id: &str, source: &ExtensionSource) -> Result<(), String> {
    validate_id(id)?;
    validate_git_source(&source.url)?;
    validate_git_commit(&source.commit)?;
    let directory = source_record_directory(store, true)?.expect("created source record directory");
    let path = source_record_path(store, id);
    match fs::symlink_metadata(&path) {
        Ok(_) => return Err(format!("extension source record already exists for `{id}`")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!("cannot inspect extension source record `{id}`: {error}"));
        }
    }
    let text = toml::to_string(&StoredExtensionSource { version: 1, source: source.clone() })
        .map_err(|error| format!("cannot encode extension source record `{id}`: {error}"))?;
    if text.len() > MAX_SOURCE_RECORD_BYTES {
        return Err(format!("extension source record for `{id}` exceeds the size limit"));
    }
    let mut temporary = tempfile::Builder::new()
        .prefix(".picogent-extension-source-")
        .tempfile_in(&directory)
        .map_err(|error| format!("cannot stage extension source record `{id}`: {error}"))?;
    temporary
        .write_all(text.as_bytes())
        .and_then(|()| temporary.as_file().sync_all())
        .map_err(|error| format!("cannot write extension source record `{id}`: {error}"))?;
    temporary.persist_noclobber(&path).map_err(|error| {
        format!("cannot publish extension source record `{id}`: {}", error.error)
    })?;
    Ok(())
}

fn clear_source_record(store: &Path, id: &str) -> Result<(), String> {
    let Some(_) = source_record_directory(store, false)? else { return Ok(()) };
    let path = source_record_path(store, id);
    match fs::symlink_metadata(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("cannot inspect extension source record `{id}`: {error}")),
        Ok(metadata) if metadata.file_type().is_file() => fs::remove_file(&path)
            .map_err(|error| format!("cannot remove extension source record `{id}`: {error}")),
        Ok(_) => Err(format!("unsafe extension source record: {}", path.display())),
    }
}

fn write_resource_selection(
    store: &Path,
    id: &str,
    resources: &[ExtensionResourceKind],
) -> Result<(), String> {
    let directory = store.join(".enabled_resources");
    match fs::symlink_metadata(&directory) {
        Ok(metadata) if metadata.file_type().is_dir() => {}
        Ok(_) => {
            return Err(format!(
                "unsafe extension resource state directory: {}",
                directory.display()
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir(&directory).map_err(|error| {
                format!(
                    "cannot create extension resource state directory {}: {error}",
                    directory.display()
                )
            })?;
        }
        Err(error) => {
            return Err(format!(
                "cannot inspect extension resource state directory {}: {error}",
                directory.display()
            ));
        }
    }
    let path = resource_selection_path(store, id);
    if resources.is_empty() {
        return match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(format!(
                "cannot inspect extension resource selection {}: {error}",
                path.display()
            )),
            Ok(metadata) if metadata.file_type().is_file() => {
                fs::remove_file(&path).map_err(|error| {
                    format!("cannot clear extension resource selection `{id}`: {error}")
                })
            }
            Ok(_) => Err(format!("unsafe extension resource selection: {}", path.display())),
        };
    }
    let selection = ResourceSelection { version: 1, resources: resources.to_vec() };
    let source = toml::to_string(&selection)
        .map_err(|error| format!("cannot encode extension resource selection: {error}"))?;
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.file_type().is_file() => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!(
                "cannot inspect extension resource selection {}: {error}",
                path.display()
            ));
        }
        Ok(_) => return Err(format!("unsafe extension resource selection: {}", path.display())),
    }
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&path)
        .and_then(|mut file| file.write_all(source.as_bytes()))
        .map_err(|error| format!("cannot write extension resource selection `{id}`: {error}"))
}

fn clear_legacy_enabled_marker(store: &Path, id: &str) -> Result<(), String> {
    let directory = store.join(".enabled");
    match fs::symlink_metadata(&directory) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(format!(
                "cannot inspect extension state directory {}: {error}",
                directory.display()
            ));
        }
        Ok(metadata) if metadata.file_type().is_dir() => {}
        Ok(_) => return Err(format!("unsafe extension state directory: {}", directory.display())),
    }
    let marker = directory.join(id);
    match fs::symlink_metadata(&marker) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("cannot inspect extension marker {}: {error}", marker.display())),
        Ok(metadata) if metadata.file_type().is_file() => fs::remove_file(&marker)
            .map_err(|error| format!("cannot update extension `{id}` activation: {error}")),
        Ok(_) => Err(format!("unsafe extension enable marker: {}", marker.display())),
    }
}

fn clear_resource_selection(store: &Path, id: &str) -> Result<(), String> {
    let directory = store.join(".enabled_resources");
    match fs::symlink_metadata(&directory) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(format!(
                "cannot inspect extension resource state directory {}: {error}",
                directory.display()
            ));
        }
        Ok(metadata) if metadata.file_type().is_dir() => {}
        Ok(_) => {
            return Err(format!(
                "unsafe extension resource state directory: {}",
                directory.display()
            ));
        }
    }
    let path = resource_selection_path(store, id);
    match fs::symlink_metadata(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => {
            Err(format!("cannot inspect extension resource selection {}: {error}", path.display()))
        }
        Ok(metadata) if metadata.file_type().is_file() => fs::remove_file(&path)
            .map_err(|error| format!("cannot clear extension resource selection `{id}`: {error}")),
        Ok(_) => Err(format!("unsafe extension resource selection: {}", path.display())),
    }
}

/// Remove one bundle from the per-user extension store.
pub fn remove_installed(store: &Path, id: &str) -> Result<(), String> {
    validate_id(id)?;
    let target = store.join(id);
    let metadata = fs::symlink_metadata(&target)
        .map_err(|error| format!("cannot find installed extension `{id}`: {error}"))?;
    if !metadata.file_type().is_dir() {
        return Err(format!("installed extension path is not a directory: {}", target.display()));
    }
    let bundle = validate_directory(&target)
        .map_err(|error| format!("refusing to remove invalid extension `{id}`: {error}"))?;
    if bundle.manifest.id != id {
        return Err(format!(
            "refusing to remove `{id}`: installed directory contains extension `{}`",
            bundle.manifest.id
        ));
    }
    clear_resource_selection(store, id)?;
    clear_source_record(store, id)?;
    let state = store.join(".enabled");
    match fs::symlink_metadata(&state) {
        Ok(metadata) if metadata.file_type().is_dir() => {
            let marker = state.join(id);
            match fs::symlink_metadata(&marker) {
                Ok(metadata) if metadata.file_type().is_file() => fs::remove_file(&marker)
                    .map_err(|error| format!("cannot clear extension state `{id}`: {error}"))?,
                Ok(_) => {
                    return Err(format!("unsafe extension enable marker: {}", marker.display()));
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(format!(
                        "cannot inspect extension marker {}: {error}",
                        marker.display()
                    ));
                }
            }
        }
        Ok(_) => return Err(format!("unsafe extension state directory: {}", state.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!(
                "cannot inspect extension state directory {}: {error}",
                state.display()
            ));
        }
    }
    fs::remove_dir_all(&target)
        .map_err(|error| format!("cannot remove installed extension `{id}`: {error}"))
}

/// Read and validate a local extension directory without activating it.
///
/// # Errors
///
/// Returns an actionable error for malformed metadata, unsafe member paths,
/// unsupported member types, or excessive bundle size.
pub fn validate_directory(path: &Path) -> Result<ValidatedBundle, String> {
    let root = path.canonicalize().map_err(|error| {
        format!("cannot resolve extension directory {}: {error}", path.display())
    })?;
    let root_metadata = fs::symlink_metadata(&root).map_err(|error| {
        format!("cannot inspect extension directory {}: {error}", root.display())
    })?;
    if !root_metadata.file_type().is_dir() {
        return Err(format!("extension source is not a directory: {}", root.display()));
    }

    let manifest_path = root.join(MANIFEST_FILE);
    let manifest_metadata = fs::symlink_metadata(&manifest_path)
        .map_err(|error| format!("cannot inspect {}: {error}", manifest_path.display()))?;
    if !manifest_metadata.file_type().is_file() || manifest_metadata.len() > MAX_MANIFEST_BYTES {
        return Err(format!(
            "{} must be a regular file no larger than {MAX_MANIFEST_BYTES} bytes",
            manifest_path.display()
        ));
    }
    let manifest_text = fs::read_to_string(&manifest_path)
        .map_err(|error| format!("cannot read {}: {error}", manifest_path.display()))?;
    let manifest: ExtensionManifest = toml::from_str(&manifest_text)
        .map_err(|error| format!("invalid {}: {error}", manifest_path.display()))?;
    if manifest.schema_version != CURRENT_MANIFEST_SCHEMA_VERSION {
        return Err(format!(
            "unsupported extension manifest schema_version {}; this Picogent build supports schema version {}",
            manifest.schema_version, CURRENT_MANIFEST_SCHEMA_VERSION
        ));
    }
    validate_id(&manifest.id)?;
    if manifest.version.is_empty() || manifest.version.len() > 64 || manifest.version.contains('\0')
    {
        return Err("extension version must contain 1–64 non-NUL bytes".to_owned());
    }
    if manifest.description.trim().is_empty() || manifest.description.len() > 2048 {
        return Err("extension description must contain 1–2048 bytes".to_owned());
    }
    validate_publisher_signature(&manifest)?;
    if manifest.hooks.len() > MAX_HOOKS {
        return Err(format!("extension contains more than {MAX_HOOKS} hooks"));
    }
    for hook in &manifest.hooks {
        validate_id(&hook.tool)?;
    }

    let mut members = HashSet::new();
    let mut resolved_members = HashSet::new();
    let mut total_bytes = manifest_metadata.len();
    let mut member_count = 0;
    let mut issues = Vec::new();
    for (kind, paths) in [
        (RESOURCE_KINDS[0], &manifest.agents),
        (RESOURCE_KINDS[1], &manifest.skills),
        (RESOURCE_KINDS[2], &manifest.commands),
        (RESOURCE_KINDS[3], &manifest.command_tools),
    ] {
        for member in paths {
            if let Err(error) = validate_member_path(kind, member) {
                issues.push(format!("[{kind}] {}: {error}", member.display()));
                continue;
            }
            if !members.insert(member.clone()) {
                issues.push(format!(
                    "[{kind}] {}: extension member is listed more than once",
                    member.display()
                ));
                continue;
            }
            member_count += 1;
            if member_count > MAX_MEMBERS {
                if member_count == MAX_MEMBERS + 1 {
                    issues.push(format!("extension contains more than {MAX_MEMBERS} members"));
                }
                continue;
            }
            let file = match resolve_member(&root, member) {
                Ok(file) => file,
                Err(error) => {
                    issues.push(format!("[{kind}] {}: {error}", member.display()));
                    continue;
                }
            };
            if !resolved_members.insert(file.clone()) {
                issues.push(format!(
                    "[{kind}] {}: extension members resolve to the same file",
                    member.display()
                ));
                continue;
            }
            let metadata = match fs::symlink_metadata(&file) {
                Ok(metadata) => metadata,
                Err(error) => {
                    issues.push(format!(
                        "[{kind}] {}: cannot inspect member: {error}",
                        member.display()
                    ));
                    continue;
                }
            };
            if !metadata.file_type().is_file() {
                issues.push(format!("[{kind}] {}: member is not a regular file", member.display()));
                continue;
            }
            if metadata.len() > MAX_MEMBER_BYTES {
                issues.push(format!(
                    "[{kind}] {}: member exceeds the {MAX_MEMBER_BYTES} byte limit",
                    member.display()
                ));
                continue;
            }
            total_bytes = total_bytes.saturating_add(metadata.len());
            if total_bytes > MAX_TOTAL_BYTES {
                issues.push(format!(
                    "[{kind}] {}: extension contents exceed the {MAX_TOTAL_BYTES} byte limit",
                    member.display()
                ));
            }
            if kind == "command_tools"
                && file.extension().is_none_or(|extension| extension != "toml")
            {
                issues.push(format!(
                    "[{kind}] {}: command tool member must be TOML",
                    member.display()
                ));
                continue;
            }
            if kind != "command_tools" && file.extension().is_none_or(|extension| extension != "md")
            {
                issues.push(format!("[{kind}] {}: member must be Markdown", member.display()));
                continue;
            }
            let text = match fs::read_to_string(&file) {
                Ok(text) => text,
                Err(error) => {
                    issues.push(format!(
                        "[{kind}] {}: cannot read member as UTF-8 text: {error}",
                        member.display()
                    ));
                    continue;
                }
            };
            if kind == "command_tools"
                && let Err(error) = toml::from_str::<toml::Value>(&text)
            {
                issues.push(format!(
                    "[{kind}] {}: invalid command tool TOML: {error}",
                    member.display()
                ));
            }
        }
    }
    if member_count == 0 {
        issues.push("extension manifest must declare at least one member".to_owned());
    }
    if let Err(error) = validate_hook_tools(&root, &manifest) {
        issues.push(format!("[hooks]: {error}"));
    }
    if !issues.is_empty() {
        const MAX_REPORTED_ISSUES: usize = 32;
        let total = issues.len();
        issues.truncate(MAX_REPORTED_ISSUES);
        let mut report = format!("extension validation found {total} issue(s):");
        for issue in issues {
            report.push_str("\n- ");
            report.push_str(&issue);
        }
        if total > MAX_REPORTED_ISSUES {
            report.push_str(&format!(
                "\n- {} additional issue(s) omitted",
                total - MAX_REPORTED_ISSUES
            ));
        }
        return Err(report);
    }

    Ok(ValidatedBundle { root, manifest, member_count, total_bytes, _staging: None })
}

fn validate_hook_tools(root: &Path, manifest: &ExtensionManifest) -> Result<(), String> {
    if manifest.hooks.is_empty() {
        return Ok(());
    }
    let mut available = HashSet::new();
    for path in &manifest.command_tools {
        let source = read_bounded_text(&root.join(path), MAX_MEMBER_BYTES as usize)?;
        let value: toml::Value = toml::from_str(&source)
            .map_err(|error| format!("invalid command tool {}: {error}", path.display()))?;
        let id = value
            .get("id")
            .and_then(toml::Value::as_str)
            .ok_or_else(|| format!("command tool {} must declare an id", path.display()))?;
        validate_id(id)
            .map_err(|_| format!("command tool {} has an invalid id `{id}`", path.display()))?;
        if !available.insert(id.to_owned()) {
            return Err(format!("extension has duplicate command tool ID `{id}`"));
        }
    }
    for hook in &manifest.hooks {
        if !available.contains(&hook.tool) {
            return Err(format!(
                "hook for `{}` references missing command tool `{}`",
                hook.event.as_str(),
                hook.tool
            ));
        }
    }
    Ok(())
}

fn read_bounded_text(path: &Path, limit: usize) -> Result<String, String> {
    let mut contents = Vec::new();
    fs::File::open(path)
        .and_then(|file| file.take(limit.saturating_add(1) as u64).read_to_end(&mut contents))
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    if contents.len() > limit {
        return Err(format!("{} exceeds the {limit} byte limit", path.display()));
    }
    String::from_utf8(contents)
        .map_err(|error| format!("{} is not valid UTF-8: {error}", path.display()))
}

/// Validate a local directory bundle or a `.tar.gz`/`.tgz` archive.
pub fn validate_local_source(path: &Path) -> Result<ValidatedBundle, String> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| format!("cannot inspect extension source {}: {error}", path.display()))?;
    if metadata.file_type().is_dir() {
        return validate_directory(path);
    }
    if metadata.file_type().is_file() {
        let name = path.file_name().and_then(|name| name.to_str()).unwrap_or_default();
        if name.to_ascii_lowercase().ends_with(".tar.gz")
            || name.to_ascii_lowercase().ends_with(".tgz")
        {
            return validate_tar_gz(path);
        }
        return Err(format!("unsupported extension archive format: {}", path.display()));
    }
    Err(format!("extension source must be a directory or tar.gz archive: {}", path.display()))
}

/// Validate a gzip-compressed tar bundle without applying archived metadata.
///
/// Only regular files and directories are accepted. Files are copied into a
/// private temporary directory, so archive modes, ownership, links, and special
/// files never reach the host filesystem.
pub fn validate_tar_gz(path: &Path) -> Result<ValidatedBundle, String> {
    let metadata = fs::metadata(path)
        .map_err(|error| format!("cannot inspect extension archive {}: {error}", path.display()))?;
    if metadata.len() > MAX_TOTAL_BYTES {
        return Err(format!("extension archive exceeds the {MAX_TOTAL_BYTES} byte limit"));
    }
    let input = fs::File::open(path)
        .map_err(|error| format!("cannot open extension archive {}: {error}", path.display()))?;
    let decoder = flate2::read::GzDecoder::new(input);
    let mut archive = tar::Archive::new(decoder);
    let staging = tempfile::Builder::new()
        .prefix("picogent-extension-")
        .tempdir()
        .map_err(|error| format!("cannot create extension staging directory: {error}"))?;
    let root = staging.path();
    let mut files = HashSet::new();
    let mut directories = HashSet::new();
    let mut total_bytes = 0_u64;
    let mut entry_count = 0_usize;

    let entries = archive
        .entries()
        .map_err(|error| format!("cannot read extension archive {}: {error}", path.display()))?;
    for entry in entries {
        let mut entry =
            entry.map_err(|error| format!("invalid extension archive entry: {error}"))?;
        entry_count += 1;
        if entry_count > MAX_ARCHIVE_ENTRIES {
            return Err(format!(
                "extension archive contains more than {MAX_ARCHIVE_ENTRIES} entries"
            ));
        }
        let archive_path = entry
            .path()
            .map_err(|error| format!("invalid extension archive path: {error}"))?
            .into_owned();
        if archive_path.as_os_str().len() > MAX_ARCHIVE_PATH_BYTES {
            return Err("extension archive path exceeds the 1024 byte limit".to_owned());
        }
        let normalized = normalize_archive_path(&archive_path)?;
        let entry_type = entry.header().entry_type();
        if entry_type.is_dir() {
            if !normalized.as_os_str().is_empty() {
                directories.insert(normalized.clone());
                fs::create_dir_all(root.join(&normalized)).map_err(|error| {
                    format!("cannot create extension staging directory: {error}")
                })?;
            }
            continue;
        }
        if !entry_type.is_file() || normalized.as_os_str().is_empty() {
            return Err(format!(
                "extension archive contains an unsupported entry: {}",
                archive_path.display()
            ));
        }
        if !files.insert(normalized.clone()) {
            return Err(format!("extension archive repeats a file: {}", normalized.display()));
        }
        if files.len() > MAX_MEMBERS + 1 {
            return Err(format!("extension archive contains more than {} files", MAX_MEMBERS + 1));
        }
        let declared_size = entry.size();
        if declared_size > MAX_MEMBER_BYTES.max(MAX_MANIFEST_BYTES) {
            return Err(format!("extension archive member is too large: {}", normalized.display()));
        }
        let mut contents = Vec::with_capacity(declared_size.min(MAX_MEMBER_BYTES) as usize);
        entry
            .by_ref()
            .take(MAX_MEMBER_BYTES.max(MAX_MANIFEST_BYTES).saturating_add(1))
            .read_to_end(&mut contents)
            .map_err(|error| {
                format!("cannot read extension archive member {}: {error}", normalized.display())
            })?;
        if contents.len() as u64 != declared_size {
            return Err(format!(
                "extension archive member has an invalid size: {}",
                normalized.display()
            ));
        }
        total_bytes = total_bytes.saturating_add(declared_size);
        if total_bytes > MAX_TOTAL_BYTES {
            return Err(format!(
                "extension archive contents exceed the {MAX_TOTAL_BYTES} byte limit"
            ));
        }
        let destination = root.join(&normalized);
        let parent = destination.parent().expect("validated archive member has a parent");
        fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create extension staging directory: {error}"))?;
        let mut output =
            OpenOptions::new().write(true).create_new(true).open(&destination).map_err(
                |error| format!("cannot stage extension member {}: {error}", normalized.display()),
            )?;
        output.write_all(&contents).map_err(|error| {
            format!("cannot stage extension member {}: {error}", normalized.display())
        })?;
    }

    let mut bundle = validate_directory(root)?;
    let mut expected = HashSet::from([PathBuf::from(MANIFEST_FILE)]);
    for member in bundle
        .manifest
        .agents
        .iter()
        .chain(&bundle.manifest.skills)
        .chain(&bundle.manifest.commands)
        .chain(&bundle.manifest.command_tools)
    {
        expected.insert(member.clone());
    }
    if files != expected {
        let extra = files.difference(&expected).next();
        let missing = expected.difference(&files).next();
        return Err(match (extra, missing) {
            (Some(extra), _) => {
                format!("extension archive contains undeclared file: {}", extra.display())
            }
            (_, Some(missing)) => {
                format!("extension archive is missing declared file: {}", missing.display())
            }
            _ => "extension archive contents do not match the manifest".to_owned(),
        });
    }
    if let Some(directory) = directories
        .iter()
        .find(|directory| !expected.iter().any(|member| member.starts_with(directory.as_path())))
    {
        return Err(format!(
            "extension archive contains undeclared directory: {}",
            directory.display()
        ));
    }
    bundle._staging = Some(staging);
    Ok(bundle)
}

fn validate_id(id: &str) -> Result<(), String> {
    if id.is_empty()
        || id.len() > 48
        || !id.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_' || byte == b'-'
        })
    {
        return Err(format!(
            "invalid extension id `{id}`; use 1–48 lowercase letters, digits, `_` or `-`"
        ));
    }
    Ok(())
}

fn validate_publisher_signature(manifest: &ExtensionManifest) -> Result<(), String> {
    let Some(publisher) = &manifest.publisher else {
        if manifest.signature.is_some() {
            return Err("extension signature metadata requires a publisher table".to_owned());
        }
        return Ok(());
    };
    validate_publisher_field("publisher id", &publisher.id, 128, |byte| {
        byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b':' | b'/')
    })?;
    if let Some(name) = &publisher.name {
        validate_text_field("publisher name", name, 256)?;
    }
    if let Some(key_id) = &publisher.key_id {
        validate_publisher_field("publisher key_id", key_id, 256, |byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b':' | b'/')
        })?;
    }
    let Some(signature) = &manifest.signature else {
        return Ok(());
    };
    if signature.algorithm != "ed25519-sha256" {
        return Err(format!(
            "unsupported extension signature algorithm `{}`; expected `ed25519-sha256`",
            signature.algorithm
        ));
    }
    validate_publisher_field("signature key_id", &signature.key_id, 256, |byte| {
        byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b':' | b'/')
    })?;
    if let Some(publisher_key_id) = &publisher.key_id
        && publisher_key_id != &signature.key_id
    {
        return Err("extension signature key_id does not match publisher key_id".to_owned());
    }
    if signature.value.len() > 4096 {
        return Err("extension signature value exceeds the 4096-byte limit".to_owned());
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(&signature.value)
        .map_err(|_| "extension signature value must be standard base64".to_owned())?;
    if decoded.len() != 64 {
        return Err("ed25519-sha256 extension signatures must decode to 64 bytes".to_owned());
    }
    Ok(())
}

fn validate_text_field(field: &str, value: &str, max_bytes: usize) -> Result<(), String> {
    if value.is_empty() || value.len() > max_bytes || value.chars().any(char::is_control) {
        return Err(format!("{field} must contain 1–{max_bytes} non-control bytes"));
    }
    Ok(())
}

fn validate_publisher_field(
    field: &str,
    value: &str,
    max_bytes: usize,
    allowed: impl Fn(u8) -> bool,
) -> Result<(), String> {
    if value.is_empty() || value.len() > max_bytes || !value.bytes().all(allowed) {
        return Err(format!("{field} contains invalid characters or exceeds {max_bytes} bytes"));
    }
    Ok(())
}

fn validate_member_path(kind: &str, path: &Path) -> Result<(), String> {
    if path.as_os_str().is_empty()
        || path.is_absolute()
        || path.components().any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(format!("invalid {kind} member path: {}", path.display()));
    }
    let components = path.components().collect::<Vec<_>>();
    let (root, minimum_depth) = match kind {
        "agents" => (Some("agents"), 2),
        "skills" => (Some("skills"), 3),
        "commands" => (Some("commands"), 2),
        "command_tools" => (None, 1),
        _ => return Err(format!("unknown extension resource kind: {kind}")),
    };
    let root_matches = root.is_none_or(|root| {
        matches!(components.first(), Some(Component::Normal(component)) if *component == std::ffi::OsStr::new(root))
    });
    if components.len() < minimum_depth || !root_matches {
        return Err(format!(
            "{kind} member must use its documented directory layout: {}",
            path.display()
        ));
    }
    Ok(())
}

fn normalize_archive_path(path: &Path) -> Result<PathBuf, String> {
    let mut normalized = PathBuf::new();
    let mut depth = 0;
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => {
                depth += 1;
                if depth > 32 {
                    return Err(format!("extension archive path is too deep: {}", path.display()));
                }
                normalized.push(part);
            }
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!("extension archive path escapes its root: {}", path.display()));
            }
        }
    }
    Ok(normalized)
}

fn resolve_member(root: &Path, member: &Path) -> Result<PathBuf, String> {
    let mut current = root.to_path_buf();
    for component in member.components() {
        let Component::Normal(part) = component else {
            return Err(format!("invalid extension member path: {}", member.display()));
        };
        current.push(part);
        let metadata = fs::symlink_metadata(&current).map_err(|error| {
            format!("cannot inspect extension member {}: {error}", member.display())
        })?;
        if metadata.file_type().is_symlink() {
            return Err(format!("extension member path contains a symlink: {}", member.display()));
        }
    }
    let canonical = current.canonicalize().map_err(|error| {
        format!("cannot resolve extension member {}: {error}", member.display())
    })?;
    if !canonical.starts_with(root) {
        return Err(format!("extension member escaped its directory: {}", member.display()));
    }
    Ok(canonical)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::KeyPair;
    use std::fs;

    fn write_archive(path: &Path, members: &[(&str, &[u8])]) {
        let output = fs::File::create(path).unwrap();
        let encoder = flate2::write::GzEncoder::new(output, flate2::Compression::default());
        let mut archive = tar::Builder::new(encoder);
        for (name, contents) in members {
            let mut header = tar::Header::new_gnu();
            header.set_size(contents.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            archive.append_data(&mut header, name, *contents).unwrap();
        }
        archive.into_inner().unwrap().finish().unwrap();
    }

    fn bundle(root: &Path, manifest: &str) {
        fs::create_dir_all(root.join("agents")).unwrap();
        fs::write(root.join(MANIFEST_FILE), manifest).unwrap();
        fs::write(root.join("agents/reviewer.md"), "Review changes carefully.").unwrap();
    }

    #[test]
    fn validates_manifest_and_declared_markdown_members() {
        let root = tempfile::tempdir().unwrap();
        bundle(
            root.path(),
            "id = 'review-kit'\nversion = '1.0.0'\ndescription = 'Review helpers'\nagents = ['agents/reviewer.md']\n",
        );

        let result = validate_directory(root.path()).unwrap();
        assert_eq!(result.manifest.id, "review-kit");
        assert_eq!(result.manifest.schema_version, CURRENT_MANIFEST_SCHEMA_VERSION);
        assert_eq!(result.member_count, 1);
        assert!(result.total_bytes > 0);
    }

    #[test]
    fn rejects_incompatible_manifest_schema_before_install() {
        let current = tempfile::tempdir().unwrap();
        bundle(
            current.path(),
            "schema_version = 1\nid = 'review-kit'\nversion = '1.0.0'\ndescription = 'Review helpers'\nagents = ['agents/reviewer.md']\n",
        );
        assert_eq!(
            validate_directory(current.path()).unwrap().manifest.schema_version,
            CURRENT_MANIFEST_SCHEMA_VERSION
        );

        let source = tempfile::tempdir().unwrap();
        bundle(
            source.path(),
            "schema_version = 2\nid = 'review-kit'\nversion = '1.0.0'\ndescription = 'Review helpers'\nagents = ['agents/reviewer.md']\n",
        );
        let error = install_local(source.path(), &source.path().join("store")).unwrap_err();
        assert!(error.contains("unsupported extension manifest schema_version 2"), "{error}");
    }

    #[test]
    fn accepts_unsigned_and_declared_publisher_signature_metadata() {
        let unsigned = tempfile::tempdir().unwrap();
        bundle(
            unsigned.path(),
            "id = 'review-kit'\nversion = '1.0.0'\ndescription = 'Review helpers'\nagents = ['agents/reviewer.md']\n",
        );
        assert!(validate_directory(unsigned.path()).is_ok());

        let signed = tempfile::tempdir().unwrap();
        bundle(
            signed.path(),
            "id = 'review-kit'\nversion = '1.0.0'\ndescription = 'Review helpers'\nagents = ['agents/reviewer.md']\n\n[publisher]\nid = 'example.org/review'\nname = 'Example Review Team'\nkey_id = 'review-key-1'\n\n[signature]\nalgorithm = 'ed25519-sha256'\nkey_id = 'review-key-1'\nvalue = 'AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=='\n",
        );
        let validated = validate_directory(signed.path()).unwrap();
        assert_eq!(validated.manifest.publisher.as_ref().unwrap().id, "example.org/review");
        assert_eq!(validated.manifest.signature.as_ref().unwrap().algorithm, "ed25519-sha256");
        let store = signed.path().join("store");
        install_local(signed.path(), &store).unwrap();
        let report = inspect_installed(&store, "review-kit").unwrap();
        assert!(report.contains("publisher: example.org/review"), "{report}");
        assert!(report.contains("signature: declared ed25519-sha256"), "{report}");
        assert!(report.contains("(untrusted)"), "{report}");
    }

    #[test]
    fn rejects_malformed_or_inconsistent_signature_metadata() {
        let cases = [
            (
                "signature without publisher",
                "id = 'review-kit'\nversion = '1'\ndescription = 'Review'\nsignature = { algorithm = 'ed25519-sha256', key_id = 'key', value = 'AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==' }\n",
                "requires a publisher",
            ),
            (
                "unsupported algorithm",
                "id = 'review-kit'\nversion = '1'\ndescription = 'Review'\npublisher = { id = 'example.org/review' }\nsignature = { algorithm = 'rsa', key_id = 'key', value = 'AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==' }\n",
                "unsupported extension signature algorithm",
            ),
            (
                "key mismatch",
                "id = 'review-kit'\nversion = '1'\ndescription = 'Review'\npublisher = { id = 'example.org/review', key_id = 'publisher-key' }\nsignature = { algorithm = 'ed25519-sha256', key_id = 'other-key', value = 'AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==' }\n",
                "does not match publisher",
            ),
            (
                "invalid value",
                "id = 'review-kit'\nversion = '1'\ndescription = 'Review'\npublisher = { id = 'example.org/review' }\nsignature = { algorithm = 'ed25519-sha256', key_id = 'key', value = 'not-base64' }\n",
                "standard base64",
            ),
        ];
        for (label, manifest, expected) in cases {
            let root = tempfile::tempdir().unwrap();
            bundle(root.path(), manifest);
            let error = validate_directory(root.path()).unwrap_err();
            assert!(error.contains(expected), "{label}: {error}");
        }
    }

    #[test]
    fn verifies_trusted_publisher_signatures_and_rejects_tampering() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let store = root.path().join("store");
        fs::create_dir_all(&source).unwrap();
        bundle(
            &source,
            "id = 'review-kit'\nversion = '1.0.0'\ndescription = 'Review helpers'\nagents = ['agents/reviewer.md']\n",
        );

        let signing_key =
            ring::signature::Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new())
                .unwrap();
        let key_pair = ring::signature::Ed25519KeyPair::from_pkcs8(signing_key.as_ref()).unwrap();
        let mut manifest = validate_directory(&source).unwrap().manifest;
        manifest.publisher = Some(ExtensionPublisher {
            id: "example.org/review".to_owned(),
            name: Some("Example Review Team".to_owned()),
            key_id: Some("review-key".to_owned()),
        });
        let unsigned_manifest = toml::to_string_pretty(&manifest).unwrap();
        fs::write(source.join(MANIFEST_FILE), unsigned_manifest).unwrap();
        let signature =
            key_pair.sign(&signature_message(&validate_directory(&source).unwrap()).unwrap());
        manifest.signature = Some(ExtensionSignature {
            algorithm: "ed25519-sha256".to_owned(),
            key_id: "review-key".to_owned(),
            value: base64::engine::general_purpose::STANDARD.encode(signature.as_ref()),
        });
        fs::write(source.join(MANIFEST_FILE), toml::to_string_pretty(&manifest).unwrap()).unwrap();

        install_local(&source, &store).unwrap();
        let untrusted = inspect_installed(&store, "review-kit").unwrap();
        assert!(
            untrusted.contains("signature: declared ed25519-sha256, key review-key (untrusted)")
        );

        trust_key(
            &store,
            "review-key",
            &base64::engine::general_purpose::STANDARD.encode(key_pair.public_key().as_ref()),
        )
        .unwrap();
        assert_eq!(list_installed(&store).unwrap().len(), 1);
        let verified = inspect_installed(&store, "review-kit").unwrap();
        assert!(verified.contains("signature: declared ed25519-sha256, key review-key (verified)"));

        fs::write(store.join("review-kit/agents/reviewer.md"), "tampered").unwrap();
        let error = list_installed(&store).unwrap_err();
        assert!(error.contains("failed signature verification"), "{error}");
    }

    #[test]
    fn inspection_shows_command_authority_without_printing_fixed_argument_values() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let store = root.path().join("store");
        fs::create_dir_all(source.join("command_tools")).unwrap();
        fs::write(
            source.join(MANIFEST_FILE),
            "id = 'review-kit'\nversion = '1'\ndescription = 'Review helpers'\ncommand_tools = ['command_tools/notify.toml']\n",
        )
        .unwrap();
        fs::write(
            source.join("command_tools/notify.toml"),
            r#"id = "notify"
description = "Send a review notification"
executable = "/usr/bin/notify"
args = ["--token", "secret-value"]
input_schema = { type = "object", properties = { message = { type = "string" } }, required = ["message"] }
destinations = [{ host = "notify.example.test", port = 443 }]
"#,
        )
        .unwrap();
        install_local(&source, &store).unwrap();

        let report = inspect_installed(&store, "review-kit").unwrap();

        assert_eq!(
            installed_command_tool_name(&store, "review-kit", "notify").unwrap(),
            "command_review-kit-notify"
        );
        assert!(report.contains("command_review-kit-notify"), "{report}");
        assert!(report.contains("/usr/bin/notify"), "{report}");
        assert!(report.contains("notify.example.test:443"), "{report}");
        assert!(report.contains("fixed arguments: 2 (values hidden)"), "{report}");
        assert!(!report.contains("secret-value"), "{report}");
        assert!(report.contains("does not grant permission"), "{report}");
    }

    #[test]
    fn loads_only_materialized_hook_bindings() {
        let root = tempfile::tempdir().unwrap();
        let asset_dir = root.path().join("workspace-config-assets/workspace/version");
        let hooks = asset_dir.join("hooks");
        fs::create_dir_all(&hooks).unwrap();
        fs::write(
            hooks.join("review-kit__0.toml"),
            "event = 'turn_completed'\ntool = 'command_review-kit-notify'\n",
        )
        .unwrap();
        let project_dir = root.path().join("workspace/.picogent/hooks");
        fs::create_dir_all(&project_dir).unwrap();
        fs::write(
            project_dir.join("untrusted.toml"),
            "event = 'turn_completed'\ntool = 'command_untrusted'\n",
        )
        .unwrap();

        let bindings =
            load_hook_bindings(&[asset_dir, root.path().join("workspace/.picogent")], root.path())
                .unwrap();

        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings[0].event, HookEvent::TurnCompleted);
        assert_eq!(bindings[0].tool, "command_review-kit-notify");
    }

    #[test]
    fn hooks_must_reference_a_declared_command_tool() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("agents")).unwrap();
        fs::create_dir_all(root.path().join("command_tools")).unwrap();
        fs::write(
            root.path().join(MANIFEST_FILE),
            "id = 'review-kit'\nversion = '1'\ndescription = 'Review helpers'\nagents = ['agents/reviewer.md']\ncommand_tools = ['command_tools/notify.toml']\n[[hooks]]\nevent = 'turn_completed'\ntool = 'missing'\n",
        )
        .unwrap();
        fs::write(root.path().join("agents/reviewer.md"), "Review changes.").unwrap();
        fs::write(root.path().join("command_tools/notify.toml"), "id = 'notify'\n").unwrap();

        assert!(
            validate_directory(root.path())
                .unwrap_err()
                .contains("references missing command tool")
        );
    }

    #[test]
    fn rejects_parent_traversal_unknown_fields_and_duplicate_members() {
        let root = tempfile::tempdir().unwrap();
        bundle(
            root.path(),
            "id = 'review-kit'\nversion = '1'\ndescription = 'Review helpers'\nagents = ['../outside.md']\n",
        );
        assert!(
            validate_directory(root.path()).unwrap_err().contains("invalid agents member path")
        );

        bundle(
            root.path(),
            "id = 'review-kit'\nversion = '1'\ndescription = 'Review helpers'\nagents = ['agents/reviewer.md', 'agents/reviewer.md']\n",
        );
        assert!(validate_directory(root.path()).unwrap_err().contains("listed more than once"));

        bundle(
            root.path(),
            "id = 'review-kit'\nversion = '1'\ndescription = 'Review helpers'\nunknown = true\n",
        );
        assert!(validate_directory(root.path()).unwrap_err().contains("unknown field"));
    }

    #[test]
    fn rejects_empty_bundles() {
        let root = tempfile::tempdir().unwrap();
        fs::write(
            root.path().join(MANIFEST_FILE),
            "id = 'review-kit'\nversion = '1'\ndescription = 'Review helpers'\n",
        )
        .unwrap();

        assert!(validate_directory(root.path()).unwrap_err().contains("at least one member"));
    }

    #[test]
    fn reports_multiple_member_activation_issues_together() {
        let root = tempfile::tempdir().unwrap();
        bundle(
            root.path(),
            "id = 'review-kit'\nversion = '1'\ndescription = 'Review helpers'\nagents = ['agents/reviewer.md', 'agents/missing.md']\nskills = ['skills/review/SKILL.md']\ncommand_tools = ['command_tools/broken.toml']\n",
        );
        fs::create_dir_all(root.path().join("command_tools")).unwrap();
        fs::write(root.path().join("command_tools/broken.toml"), "id = [\n").unwrap();

        let error = validate_directory(root.path()).unwrap_err();

        assert!(error.contains("[agents] agents/missing.md"), "{error}");
        assert!(error.contains("[skills] skills/review/SKILL.md"), "{error}");
        assert!(error.contains("[command_tools] command_tools/broken.toml"), "{error}");
        assert!(error.contains("3 issue(s)"), "{error}");
    }

    #[test]
    fn validates_tar_gz_archive_and_keeps_staged_files_alive() {
        let root = tempfile::tempdir().unwrap();
        let archive = root.path().join("review-kit.tar.gz");
        write_archive(
            &archive,
            &[
                (
                    MANIFEST_FILE,
                    b"id = 'review-kit'\nversion = '1.0.0'\ndescription = 'Review helpers'\nagents = ['agents/reviewer.md']\n",
                ),
                ("agents/reviewer.md", b"Review changes carefully."),
            ],
        );

        let bundle = validate_local_source(&archive).unwrap();
        assert_eq!(bundle.manifest.id, "review-kit");
        assert!(bundle._staging.is_some());
        assert!(bundle.root.join("agents/reviewer.md").is_file());
    }

    #[test]
    fn archive_rejects_unlisted_files_and_traversal() {
        let root = tempfile::tempdir().unwrap();
        let archive = root.path().join("review-kit.tgz");
        write_archive(
            &archive,
            &[
                (
                    MANIFEST_FILE,
                    b"id = 'review-kit'\nversion = '1'\ndescription = 'Review helpers'\nagents = ['agents/reviewer.md']\n",
                ),
                ("agents/reviewer.md", b"Review changes carefully."),
                ("extra.txt", b"undeclared"),
            ],
        );
        assert!(validate_tar_gz(&archive).unwrap_err().contains("undeclared file"));

        assert!(normalize_archive_path(Path::new("../outside.txt")).is_err());
        assert!(normalize_archive_path(Path::new("/outside.txt")).is_err());
    }

    #[test]
    fn installs_lists_and_removes_a_bundle_without_overwriting() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        bundle(
            &source,
            "id = 'review-kit'\nversion = '1.0.0'\ndescription = 'Review helpers'\nagents = ['agents/reviewer.md']\n",
        );
        let store = root.path().join("data/extensions");

        let installed = install_local(&source, &store).unwrap();
        assert_eq!(installed.id, "review-kit");
        assert_eq!(installed.version, "1.0.0");
        assert_eq!(
            fs::read_to_string(installed.path.join("agents/reviewer.md")).unwrap(),
            "Review changes carefully."
        );
        assert_eq!(list_installed(&store).unwrap(), vec![installed]);
        assert!(install_local(&source, &store).unwrap_err().contains("already installed"));

        enable_installed(&store, "review-kit").unwrap();
        assert!(list_installed(&store).unwrap()[0].enabled);
        disable_installed(&store, "review-kit").unwrap();
        assert!(!list_installed(&store).unwrap()[0].enabled);
        enable_installed(&store, "review-kit").unwrap();

        remove_installed(&store, "review-kit").unwrap();
        assert!(list_installed(&store).unwrap().is_empty());
        let reinstalled = install_local(&source, &store).unwrap();
        assert!(!reinstalled.enabled);
    }

    #[test]
    fn installs_only_the_requested_pinned_git_commit() {
        use std::process::Command;

        if Command::new("git").arg("--version").output().is_err() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source-repository");
        bundle(
            &source,
            "id = 'review-kit'\nversion = '1.0.0'\ndescription = 'Review helpers'\nagents = ['agents/reviewer.md']\n",
        );
        let git = |args: &[&str]| {
            let status = Command::new("git").arg("-C").arg(&source).args(args).status().unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        let status = Command::new("git").args(["init", "--quiet"]).arg(&source).status().unwrap();
        assert!(status.success());
        git(&["config", "user.name", "Picogent tests"]);
        git(&["config", "user.email", "picogent@example.invalid"]);
        git(&["config", "commit.gpgsign", "false"]);
        git(&["add", "."]);
        git(&["commit", "--quiet", "-m", "initial"]);
        let commit = Command::new("git")
            .arg("-C")
            .arg(&source)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        assert!(commit.status.success());
        let commit = String::from_utf8(commit.stdout).unwrap().trim().to_owned();
        fs::write(source.join("agents/reviewer.md"), "A later revision.").unwrap();
        git(&["add", "."]);
        git(&["commit", "--quiet", "-m", "later revision"]);
        let source_url = url::Url::from_file_path(&source).unwrap().to_string();
        let store = root.path().join("extensions");

        let installed = install_git(&source_url, &commit, &store).unwrap();

        assert_eq!(installed.id, "review-kit");
        assert_eq!(
            fs::read_to_string(installed.path.join("agents/reviewer.md")).unwrap(),
            "Review changes carefully."
        );
        assert_eq!(
            installed.source,
            Some(ExtensionSource { url: source_url.clone(), commit: commit.clone() })
        );
        assert_eq!(list_installed(&store).unwrap()[0].source, installed.source);
        let report = inspect_installed(&store, "review-kit").unwrap();
        assert!(report.contains(&format!("source: {source_url}")));
        assert!(report.contains(&format!("commit: {commit}")));
        assert!(!installed.enabled);
        assert!(
            install_git(&source_url, &commit, &store).unwrap_err().contains("already installed")
        );
        assert!(
            install_git(&source_url, "deadbeef", &root.path().join("other-store"))
                .unwrap_err()
                .contains("full")
        );
        remove_installed(&store, "review-kit").unwrap();
        assert!(!source_record_path(&store, "review-kit").exists());
    }

    #[test]
    fn checks_and_updates_a_pinned_git_bundle_while_preserving_activation() {
        use std::process::Command;

        if Command::new("git").arg("--version").output().is_err() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source-repository");
        bundle(
            &source,
            "id = 'review-kit'\nversion = '1.0.0'\ndescription = 'Review helpers'\nagents = ['agents/reviewer.md']\n",
        );
        let git = |args: &[&str]| {
            let status = Command::new("git").arg("-C").arg(&source).args(args).status().unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        let status = Command::new("git").args(["init", "--quiet"]).arg(&source).status().unwrap();
        assert!(status.success());
        git(&["config", "user.name", "Picogent tests"]);
        git(&["config", "user.email", "picogent@example.invalid"]);
        git(&["add", "."]);
        git(&["commit", "--quiet", "-m", "initial"]);
        fs::write(
            source.join("picogent-extension.toml"),
            "id = 'review-kit'\nversion = '1.1.0'\ndescription = 'Review helpers'\nagents = ['agents/reviewer.md']\n",
        )
        .unwrap();
        fs::write(source.join("agents/reviewer.md"), "The updated review guidance.").unwrap();
        git(&["add", "."]);
        git(&["commit", "--quiet", "-m", "update"]);
        let commit = Command::new("git")
            .arg("-C")
            .arg(&source)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        assert!(commit.status.success());
        let commit = String::from_utf8(commit.stdout).unwrap().trim().to_owned();
        fs::write(
            source.join("picogent-extension.toml"),
            "id = 'another-bundle'\nversion = '2.0.0'\ndescription = 'Mismatched update'\nagents = ['agents/reviewer.md']\n",
        )
        .unwrap();
        git(&["add", "."]);
        git(&["commit", "--quiet", "-m", "invalid bundle ID"]);
        let invalid_commit = Command::new("git")
            .arg("-C")
            .arg(&source)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        assert!(invalid_commit.status.success());
        let invalid_commit = String::from_utf8(invalid_commit.stdout).unwrap().trim().to_owned();
        let source_url = url::Url::from_file_path(&source).unwrap().to_string();
        let store = root.path().join("extensions");
        install_git(&source_url, &"0".repeat(40), &store).unwrap_err();
        let initial = Command::new("git")
            .arg("-C")
            .arg(&source)
            .args(["rev-list", "--max-parents=0", "HEAD"])
            .output()
            .unwrap();
        let initial = String::from_utf8(initial.stdout).unwrap().trim().to_owned();
        install_git(&source_url, &initial, &store).unwrap();
        enable_installed(&store, "review-kit").unwrap();

        let error = update_git(&store, "review-kit", &invalid_commit).unwrap_err();
        assert!(error.contains("expected `review-kit`"), "{error}");
        let unchanged = list_installed(&store).unwrap().remove(0);
        assert_eq!(unchanged.version, "1.0.0");
        assert!(unchanged.enabled);
        assert_eq!(unchanged.source.unwrap().commit, initial);
        assert_eq!(
            fs::read_to_string(unchanged.path.join("agents/reviewer.md")).unwrap(),
            "Review changes carefully."
        );

        let check = check_git_update(&store, "review-kit", &commit).unwrap();
        assert!(check.changed);
        assert_eq!(check.current_version, "1.0.0");
        assert_eq!(check.candidate_version, "1.1.0");

        let updated = update_git(&store, "review-kit", &commit).unwrap();
        assert_eq!(updated.version, "1.1.0");
        assert!(updated.enabled);
        assert_eq!(
            fs::read_to_string(updated.path.join("agents/reviewer.md")).unwrap(),
            "The updated review guidance."
        );
        assert_eq!(updated.source.unwrap().commit, commit);
    }

    #[test]
    fn source_record_rejects_symlinks_and_malformed_metadata() {
        let root = tempfile::tempdir().unwrap();
        let store = root.path().join("extensions");
        let directory = store.join(".sources");
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join("review-kit.toml"), "version = 9\n").unwrap();
        assert!(
            read_source_record(&store, "review-kit")
                .unwrap_err()
                .contains("invalid extension source record")
        );

        fs::remove_file(directory.join("review-kit.toml")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.path().join("missing"), directory.join("review-kit.toml"))
            .unwrap();
        #[cfg(windows)]
        fs::create_dir(directory.join("review-kit.toml")).unwrap();
        assert!(
            read_source_record(&store, "review-kit")
                .unwrap_err()
                .contains("invalid extension source record")
        );
    }

    #[test]
    fn git_extension_source_rejects_embedded_passwords_and_unsupported_protocols() {
        assert!(validate_git_source("https://user:secret@example.com/repo.git").is_err());
        assert!(validate_git_source("git@example.com:repo\u{1b}[31m.git").is_err());
        assert!(validate_git_source("ext::sh -c echo").is_err());
        assert!(validate_git_source("ssh://git@example.com/repo.git").is_ok());
    }

    #[test]
    fn resource_activation_preserves_legacy_all_and_supports_partial_selection() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        fs::create_dir_all(source.join("skills/review")).unwrap();
        fs::write(
            source.join(MANIFEST_FILE),
            "id = 'review-kit'\nversion = '1'\ndescription = 'Review helpers'\nagents = ['agents/reviewer.md']\nskills = ['skills/review/SKILL.md']\n",
        )
        .unwrap();
        fs::create_dir_all(source.join("agents")).unwrap();
        fs::write(source.join("agents/reviewer.md"), "review").unwrap();
        fs::write(source.join("skills/review/SKILL.md"), "skill").unwrap();
        let store = root.path().join("data/extensions");
        install_local(&source, &store).unwrap();

        set_installed_resource_enabled(&store, "review-kit", ExtensionResourceKind::Skills, true)
            .unwrap();
        let listed = list_installed(&store).unwrap();
        assert!(listed[0].enabled);
        assert_eq!(listed[0].enabled_resources, vec![ExtensionResourceKind::Skills]);
        assert!(
            read_bounded_text(
                &resource_selection_path(&store, "review-kit"),
                MAX_RESOURCE_SELECTION_BYTES
            )
            .unwrap()
            .contains("skills")
        );

        set_installed_resource_enabled(&store, "review-kit", ExtensionResourceKind::Agents, true)
            .unwrap();
        assert_eq!(
            list_installed(&store).unwrap()[0].enabled_resources,
            vec![ExtensionResourceKind::Agents, ExtensionResourceKind::Skills]
        );
        set_installed_resource_enabled(&store, "review-kit", ExtensionResourceKind::Skills, false)
            .unwrap();
        assert_eq!(
            list_installed(&store).unwrap()[0].enabled_resources,
            vec![ExtensionResourceKind::Agents]
        );
        set_installed_resource_enabled(&store, "review-kit", ExtensionResourceKind::Agents, false)
            .unwrap();
        assert!(!list_installed(&store).unwrap()[0].enabled);

        enable_installed(&store, "review-kit").unwrap();
        let legacy = list_installed(&store).unwrap();
        assert_eq!(
            legacy[0].enabled_resources,
            vec![ExtensionResourceKind::Agents, ExtensionResourceKind::Skills]
        );
        set_installed_resource_enabled(&store, "review-kit", ExtensionResourceKind::Skills, false)
            .unwrap();
        assert_eq!(
            list_installed(&store).unwrap()[0].enabled_resources,
            vec![ExtensionResourceKind::Agents]
        );
    }

    #[test]
    fn enabling_hooks_also_enables_tools_and_disabling_tools_disables_hooks() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        fs::create_dir_all(source.join("command_tools")).unwrap();
        fs::write(
            source.join(MANIFEST_FILE),
            "id = 'review-kit'\nversion = '1'\ndescription = 'Review helpers'\ncommand_tools = ['command_tools/notify.toml']\n[[hooks]]\nevent = 'turn_completed'\ntool = 'notify'\n",
        )
        .unwrap();
        fs::write(source.join("command_tools/notify.toml"), "id = 'notify'\n").unwrap();
        let store = root.path().join("data/extensions");
        install_local(&source, &store).unwrap();

        set_installed_resource_enabled(&store, "review-kit", ExtensionResourceKind::Hooks, true)
            .unwrap();
        assert_eq!(
            list_installed(&store).unwrap()[0].enabled_resources,
            vec![ExtensionResourceKind::CommandTools, ExtensionResourceKind::Hooks]
        );
        set_installed_resource_enabled(
            &store,
            "review-kit",
            ExtensionResourceKind::CommandTools,
            false,
        )
        .unwrap();
        assert!(!list_installed(&store).unwrap()[0].enabled);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinked_members() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::NamedTempFile::new().unwrap();
        fs::create_dir_all(root.path().join("agents")).unwrap();
        fs::write(
            root.path().join(MANIFEST_FILE),
            "id = 'review-kit'\nversion = '1'\ndescription = 'Review helpers'\nagents = ['agents/reviewer.md']\n",
        )
        .unwrap();
        symlink(outside.path(), root.path().join("agents/reviewer.md")).unwrap();

        assert!(validate_directory(root.path()).unwrap_err().contains("symlink"));
    }
}
