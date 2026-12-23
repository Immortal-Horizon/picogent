//! Ordered config layers and the live, in-memory key/value view.
//!
//! `neurust::config::Config::load` remains the authority for discovering files
//! and their precedence. This module turns its ordered source list into an
//! explicit walk, retaining each layer and the merged operational document.

use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use toml::{Value as TomlValue, map::Map as TomlMap};

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigArea {
    /// Administrator-owned configuration shared by users; clients can inspect
    /// it but cannot edit it.
    System,
    /// This OS user's global preferences under their Picogent config root.
    Global,
    /// Configuration stored in a workspace or one of its ancestors.
    Project,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct ConfigSnapshot {
    pub tree: Value,
    pub layers: Vec<ConfigSnapshotLayer>,
    #[serde(default)]
    pub assets: Vec<ConfigSnapshotAsset>,
    /// The per-user credential backend selected by the client.
    #[serde(default)]
    pub credential_backend: crate::credential_store::Backend,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct ConfigSnapshotAsset {
    /// Path relative to the user's Picogent config directory.
    pub path: PathBuf,
    pub contents: String,
}

const MAX_CONFIG_ASSET_COUNT: usize = 128;
const MAX_CONFIG_ASSET_BYTES: usize = 64 * 1024;
const MAX_CONFIG_ASSETS_BYTES: usize = 512 * 1024;
const MAX_CONFIG_SOURCE_BYTES: usize = neurust::config::MAX_CONFIG_DOCUMENT_BYTES as usize;

pub(crate) fn read_text_bounded(path: &Path, max_bytes: usize) -> std::io::Result<String> {
    use std::io::Read;

    let file = fs::File::open(path)?;
    let mut bytes = Vec::new();
    file.take((max_bytes as u64).saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("file exceeds the {max_bytes} byte limit"),
        ));
    }
    String::from_utf8(bytes).map_err(|error| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, format!("file is not UTF-8: {error}"))
    })
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct ConfigSnapshotLayer {
    pub area: ConfigArea,
    pub path: PathBuf,
    pub values: Value,
}

#[derive(Clone, Debug)]
pub struct ConfigLayer {
    pub area: ConfigArea,
    pub path: PathBuf,
    pub values: TomlValue,
    /// Exact source text cached at load time for recovery if the file vanishes.
    pub contents: String,
}

#[derive(Clone, Debug)]
pub struct PendingConfigEdit {
    pub area: ConfigArea,
    pub path: PathBuf,
    pub key: String,
    /// `Some` sets a value; `None` removes the key.
    pub value: Option<Value>,
}

#[derive(Debug)]
pub enum ConfigEditError {
    MissingFile(Box<PendingConfigEdit>),
    Other(String),
}

fn ensure_writable_area(area: ConfigArea) -> Result<(), ConfigEditError> {
    if area == ConfigArea::System {
        Err(ConfigEditError::Other("system configuration is read-only for this client".into()))
    } else {
        Ok(())
    }
}

/// Builds the two config edits needed to explicitly enable or disable an MCP server.
///
/// # Errors
///
/// Returns an error when the server name cannot be represented as one TOML
/// config-path component.
pub fn mcp_server_enabled_updates(
    server: &str,
    enabled: bool,
) -> Result<Vec<(String, Value)>, String> {
    let valid_name = !server.is_empty()
        && server.len() <= 64
        && server.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'));
    if !valid_name {
        return Err("MCP server name must contain 1–64 ASCII letters, digits, '-' or '_'".into());
    }
    Ok(vec![
        (format!("mcp.{server}.enabled"), Value::Bool(enabled)),
        (format!("mcp.{server}.disabled"), Value::Bool(!enabled)),
    ])
}

/// Creates a default-off config value for a local stdio MCP server.
///
/// # Errors
///
/// Returns an error when the command is empty, oversized, or contains an empty
/// argument.
pub fn mcp_stdio_server_config(command: &[String], cwd: Option<&str>) -> Result<Value, String> {
    let total_bytes = command.iter().fold(0usize, |total, part| total.saturating_add(part.len()));
    if command.is_empty()
        || command[0].trim().is_empty()
        || command.len() > 128
        || command.iter().any(|part| part.is_empty() || part.len() > 8192)
        || total_bytes > 64 * 1024
    {
        return Err(
            "MCP command must contain 1–128 non-empty values totaling at most 64 KiB".into()
        );
    }
    let mut config = serde_json::json!({
        "command": command,
        "enabled": false,
        "disabled": false,
    });
    if let Some(cwd) = cwd {
        if cwd.is_empty() || cwd.len() > 4096 || cwd.chars().any(char::is_control) {
            return Err("MCP cwd must be a workspace-relative directory path".into());
        }
        config["cwd"] = Value::String(cwd.into());
    }
    Ok(config)
}

/// Creates a default-off config value for a remote HTTP MCP server.
///
/// # Errors
///
/// Returns an error when the endpoint is malformed or contains user info or a
/// fragment. Credentials belong in configured headers, not in the URL.
pub fn mcp_http_server_config(endpoint: &str) -> Result<Value, String> {
    if endpoint.is_empty() || endpoint.len() > 8192 || endpoint.chars().any(char::is_control) {
        return Err("MCP endpoint must be a URL of at most 8192 bytes".into());
    }
    let url = url::Url::parse(endpoint).map_err(|_| "MCP endpoint URL is invalid".to_string())?;
    if !matches!(url.scheme(), "https" | "http")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(
            "MCP endpoint must be an HTTP(S) URL with a host and without user info or a fragment"
                .into(),
        );
    }
    Ok(serde_json::json!({
        "server_url": url.to_string(),
        "enabled": false,
        "disabled": false,
        "headers": {},
        "tool_egress": {},
    }))
}

/// Validates the public URL used as an OAuth Client ID Metadata Document.
///
/// # Errors
///
/// Returns an error unless the URL is HTTPS, has a host, and contains no user
/// info or fragment.
pub fn validate_mcp_oauth_client_metadata_url(value: &str) -> Result<String, String> {
    if value.is_empty() || value.len() > 8192 || value.chars().any(char::is_control) {
        return Err("MCP OAuth client metadata URL must be at most 8192 bytes".into());
    }
    let url = url::Url::parse(value)
        .map_err(|_| "MCP OAuth client metadata URL is invalid".to_string())?;
    if url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(
            "MCP OAuth client metadata URL must be HTTPS with a host and without user info or a fragment".into(),
        );
    }
    Ok(url.to_string())
}

/// Creates a default-off remote HTTP MCP config with an optional Client ID
/// Metadata Document URL.
pub fn mcp_http_server_config_with_client_metadata(
    endpoint: &str,
    client_metadata_url: Option<&str>,
) -> Result<Value, String> {
    let mut config = mcp_http_server_config(endpoint)?;
    if let Some(client_metadata_url) = client_metadata_url {
        config["oauth_client_metadata_url"] =
            Value::String(validate_mcp_oauth_client_metadata_url(client_metadata_url)?);
    }
    Ok(config)
}

/// Resolves an MCP working directory and returns its canonical workspace-relative path.
///
/// # Errors
///
/// Returns an error when the path is absolute, missing, not a directory, or
/// resolves outside the workspace.
pub fn validate_mcp_cwd(workspace: &Path, cwd: &str) -> Result<String, String> {
    use std::path::Component;

    let path = Path::new(cwd);
    if cwd.is_empty()
        || path.is_absolute()
        || path.components().any(|part| matches!(part, Component::ParentDir | Component::Prefix(_)))
    {
        return Err("MCP cwd must be a relative directory inside the workspace".into());
    }
    let workspace = workspace
        .canonicalize()
        .map_err(|error| format!("cannot resolve MCP workspace: {error}"))?;
    let resolved = workspace
        .join(path)
        .canonicalize()
        .map_err(|error| format!("cannot resolve MCP cwd: {error}"))?;
    if !resolved.starts_with(&workspace) {
        return Err("MCP cwd resolves outside its workspace".into());
    }
    if !resolved.is_dir() {
        return Err("MCP cwd is not a workspace directory".into());
    }
    let relative = resolved
        .strip_prefix(&workspace)
        .map_err(|_| "MCP cwd resolves outside its workspace".to_string())?;
    Ok(if relative.as_os_str().is_empty() {
        ".".to_owned()
    } else {
        relative.to_string_lossy().into_owned()
    })
}

/// Builds a config replacement for one config layer's per-tool egress map.
///
/// `Some(destinations)` replaces that tool's list; `None` overrides it with an
/// empty list, preserving config scope and other tool grants.
///
/// # Errors
///
/// Returns an error for an invalid tool name or destination, or a grant that
/// violates a remote server's endpoint-only policy. Clearing a remote grant is
/// valid: the server remains discoverable while its tools have no call egress.
pub fn mcp_tool_egress_update(
    server_config: &neurust::config::McpServerConfig,
    current_egress: &std::collections::HashMap<String, Vec<neurust::tool::NetworkDestination>>,
    server: &str,
    tool: &str,
    destinations: Option<&[neurust::tool::NetworkDestination]>,
) -> Result<(String, Value), String> {
    mcp_server_enabled_updates(server, false)?;
    if tool.is_empty() || tool.len() > 256 || tool.chars().any(char::is_control) {
        return Err("MCP tool name must contain 1–256 non-control characters".into());
    }
    let mut egress = serde_json::to_value(current_egress)
        .map_err(|error| format!("cannot encode MCP egress config: {error}"))?
        .as_object()
        .cloned()
        .ok_or_else(|| "MCP egress config is not an object".to_string())?;
    if let Some(destinations) = destinations {
        if destinations.is_empty() || destinations.len() > 64 {
            return Err("MCP egress grants require 1–64 destinations".into());
        }
        for destination in destinations {
            crate::egress_broker::validate_destination(destination)?;
            if !valid_mcp_egress_host(&destination.host) {
                return Err(format!("invalid MCP egress host {:?}", destination.host));
            }
        }
        if let Some(endpoint) = &server_config.server_url {
            let endpoint = url::Url::parse(endpoint)
                .map_err(|_| "remote MCP endpoint URL is invalid".to_string())?;
            let host =
                endpoint.host_str().ok_or_else(|| "remote MCP endpoint has no host".to_string())?;
            let port = endpoint
                .port_or_known_default()
                .ok_or_else(|| "remote MCP endpoint has no TCP port".to_string())?;
            if destinations.iter().any(|destination| {
                !destination.host.trim_matches(['[', ']']).eq_ignore_ascii_case(host)
                    || destination.port != port
            }) {
                return Err(format!(
                    "remote MCP tool grants must contain only the configured endpoint {host}:{port}"
                ));
            }
        }
        let mut sorted = destinations.to_vec();
        sorted.sort_by(|left, right| {
            left.host
                .to_ascii_lowercase()
                .cmp(&right.host.to_ascii_lowercase())
                .then(left.port.cmp(&right.port))
        });
        sorted.dedup_by(|left, right| {
            left.port == right.port && left.host.eq_ignore_ascii_case(&right.host)
        });
        egress.insert(
            tool.to_owned(),
            serde_json::to_value(sorted).map_err(|error| error.to_string())?,
        );
    } else {
        egress.insert(tool.to_owned(), serde_json::json!([]));
    }
    Ok((format!("mcp.{server}.tool_egress"), Value::Object(egress)))
}

/// Parses a `host:port` or `[IPv6]:port` MCP destination.
///
/// # Errors
///
/// Returns an error when the authority is malformed or uses port zero.
pub fn parse_mcp_destination(value: &str) -> Result<neurust::tool::NetworkDestination, String> {
    let (host, port) = if let Some(bracketed) = value.strip_prefix('[') {
        let (host, suffix) = bracketed
            .split_once(']')
            .ok_or_else(|| "IPv6 MCP destinations must use [address]:port".to_string())?;
        let port = suffix
            .strip_prefix(':')
            .ok_or_else(|| "MCP destination must include a port".to_string())?;
        (format!("[{host}]"), port)
    } else {
        let (host, port) = value
            .rsplit_once(':')
            .ok_or_else(|| "MCP destination must use host:port".to_string())?;
        if host.contains(':') {
            return Err("IPv6 MCP destinations must use [address]:port".into());
        }
        (host.to_owned(), port)
    };
    let destination = neurust::tool::NetworkDestination {
        host,
        port: port.parse().map_err(|_| "MCP destination port is invalid".to_string())?,
    };
    crate::egress_broker::validate_destination(&destination)?;
    if !valid_mcp_egress_host(&destination.host) {
        return Err(format!("invalid MCP egress host {:?}", destination.host));
    }
    Ok(destination)
}

fn valid_mcp_egress_host(host: &str) -> bool {
    let host = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host)
        .trim_end_matches('.');
    if host.parse::<std::net::IpAddr>().is_ok() {
        return true;
    }
    !host.is_empty()
        && host.len() <= 253
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
}

impl std::fmt::Display for ConfigEditError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConfigEditError::MissingFile(edit) => {
                write!(f, "config file disappeared: {}", edit.path.display())
            }
            ConfigEditError::Other(message) => f.write_str(message),
        }
    }
}

/// Config files ordered from broadest scope to closest scope.
#[derive(Clone, Debug)]
pub struct ConfigWalk {
    pub layers: Vec<ConfigLayer>,
    /// Effective config used as the operational key/value tree.
    pub tree: TomlValue,
    /// Flattened leaf keys for editors and lookup without losing the tree shape.
    pub values: BTreeMap<String, TomlValue>,
    /// Typed projection of `tree` for code that consumes structured settings.
    pub structured: neurust::config::Config,
    /// Effective administrator and user security ceilings.
    pub effective_security_policy: crate::security_policy::SystemSecurityPolicy,
    /// Credential storage selected by the client for this workspace snapshot.
    pub credential_backend: crate::credential_store::Backend,
    global_dir: PathBuf,
    project_dir: PathBuf,
}

impl ConfigWalk {
    /// Whether the user has explicitly allowed scheduled work to use a
    /// ChatGPT plan connection, subject to the administrator's prohibition.
    #[must_use]
    pub fn allows_chatgpt_plan_background_usage(&self) -> bool {
        if self.effective_security_policy.deny_chatgpt_plan_background_usage {
            return false;
        }
        self.layers.iter().any(|layer| {
            layer.area == ConfigArea::Global
                && layer
                    .values
                    .get("extensions")
                    .and_then(|value| value.get("picogent"))
                    .and_then(|value| value.get("security"))
                    .and_then(|value| value.get("allow_chatgpt_plan_background_usage"))
                    .and_then(TomlValue::as_bool)
                    == Some(true)
        })
    }

    /// Whether a provider is configured to use the ChatGPT plan connection.
    /// This marker is host-owned and is not part of Neurust's provider schema.
    #[must_use]
    pub fn uses_chatgpt_plan_auth(&self, provider: &str) -> bool {
        self.tree
            .get("extensions")
            .and_then(|value| value.get("picogent"))
            .and_then(|value| value.get("auth"))
            .and_then(|value| value.get(provider))
            .and_then(TomlValue::as_str)
            == Some("chatgpt")
    }

    /// Refuses ChatGPT Plan credentials in a centrally managed multi-user
    /// daemon. That daemon is not a runtime controlled by the individual
    /// account whose credentials and requests it would handle.
    pub(crate) fn validate_daemon_provider_auth(&self, system_daemon: bool) -> Result<(), String> {
        if system_daemon && self.uses_chatgpt_plan_auth("openai") {
            return Err(
                "ChatGPT Plan sign-in and requests are disabled in multi-user system-daemon mode; use a per-user daemon".to_owned(),
            );
        }
        Ok(())
    }

    /// Produces a presentation snapshot with provider credentials removed.
    /// The snapshot intentionally omits source text so client processes do not
    /// receive comments or secret-bearing config bytes.
    #[must_use]
    pub fn redacted_snapshot(&self) -> ConfigSnapshot {
        ConfigSnapshot {
            tree: toml_json_value(&redact_provider_secrets(&self.tree)),
            layers: self
                .layers
                .iter()
                .map(|layer| ConfigSnapshotLayer {
                    area: layer.area,
                    path: layer.path.clone(),
                    values: toml_json_value(&redact_provider_secrets(&layer.values)),
                })
                .collect(),
            assets: Vec::new(),
            credential_backend: self.credential_backend,
        }
    }

    pub fn redacted_document(&self) -> Result<TomlValue, String> {
        Ok(neurust_config_projection(&redact_provider_secrets(&self.tree)))
    }

    /// Redacts provider credentials from the typed config exposed to the UI.
    /// Raw source layers remain client-owned so an edit can preserve secrets.
    pub fn redact_for_presentation(&mut self) -> Result<(), String> {
        let document = redact_provider_secrets(&self.tree);
        let projected = neurust_config_projection(&document);
        let mut structured = decode_config_projection(projected, "presentation config")?;
        structured.document = document;
        structured.sources = self.structured.sources.clone();
        structured.dirs = self.structured.dirs.clone();
        self.structured = structured;
        Ok(())
    }

    /// Builds a UI-side view from the daemon's redacted snapshot without
    /// reading any config file on the client process.
    pub fn from_snapshot(
        snapshot: ConfigSnapshot,
        identity: &neurust::Identity,
        cwd: &Path,
    ) -> Result<Self, String> {
        let global_dir = identity.paths().config_dir.clone();
        let project_root = neurust::config::project_dirs(cwd)
            .into_iter()
            .next()
            .unwrap_or_else(|| cwd.to_path_buf());
        let project_dir = project_root.join(identity.project_dir());
        let layers = snapshot
            .layers
            .into_iter()
            .map(|layer| {
                Ok(ConfigLayer {
                    area: layer.area,
                    path: layer.path,
                    contents: String::new(),
                    values: toml_config_value(&layer.values)?,
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        let tree = toml_config_value(&snapshot.tree)?;
        let mut values = BTreeMap::new();
        flatten("", &tree, &mut values);
        let mut structured =
            decode_config_projection(neurust_config_projection(&tree), "daemon config snapshot")?;
        structured.document = tree.clone();
        structured.sources = layers.iter().map(|layer| layer.path.clone()).collect();
        let effective_security_policy = effective_security_policy(&layers)?;
        Ok(Self {
            layers,
            tree,
            values,
            structured,
            effective_security_policy,
            credential_backend: snapshot.credential_backend,
            global_dir,
            project_dir,
        })
    }

    /// Applies the daemon's trusted system layer to the client-owned view while
    /// retaining local source text and the local Neurust search directories.
    pub fn merge_daemon_system_layer(
        &mut self,
        snapshot: &ConfigSnapshot,
        identity: &neurust::Identity,
    ) -> Result<(), String> {
        let system_layers = snapshot
            .layers
            .iter()
            .filter(|layer| layer.area == ConfigArea::System)
            .cloned()
            .collect::<Vec<_>>();
        let system_dir = crate::paths::system_config_dir();
        for layer in &system_layers {
            let expected = layer.path.parent() == Some(system_dir.as_path())
                && layer.path.file_name().is_some_and(|file| {
                    file.to_str().is_some_and(|name| {
                        identity.config_files().iter().any(|candidate| candidate == name)
                    })
                });
            let values = toml_config_value(&layer.values)?;
            if !expected || contains_provider_secret(&values) {
                return Err("daemon returned an invalid system config layer".into());
            }
        }
        let mut layers = system_layers
            .into_iter()
            .map(|layer| {
                Ok(ConfigLayer {
                    area: layer.area,
                    path: layer.path,
                    contents: String::new(),
                    values: toml_config_value(&layer.values)?,
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        layers.extend(self.layers.iter().filter(|layer| layer.area != ConfigArea::System).cloned());
        let mut merged = TomlMap::new();
        for layer in &layers {
            neurust::config::merge_into(&mut merged, layer.values.clone());
        }
        let tree = TomlValue::Table(merged);
        let dirs = self.structured.dirs.clone();
        let mut structured =
            decode_config_projection(neurust_config_projection(&tree), "reloaded config snapshot")?;
        structured.document = tree.clone();
        structured.sources = layers.iter().map(|layer| layer.path.clone()).collect();
        structured.dirs = dirs;
        self.effective_security_policy = effective_security_policy(&layers)?;
        self.values.clear();
        flatten("", &tree, &mut self.values);
        self.tree = tree;
        self.layers = layers;
        self.structured = structured;
        Ok(())
    }

    pub fn from_config(
        config: &neurust::config::Config,
        identity: &neurust::Identity,
        cwd: &Path,
    ) -> Result<Self, String> {
        Self::from_config_with_system_dir(config, identity, cwd, &crate::paths::system_config_dir())
    }

    /// Builds the daemon's normal config view and adds explicitly enabled
    /// extension resources to its bounded, materialized search roots.
    pub fn from_config_with_extensions(
        config: &neurust::config::Config,
        identity: &neurust::Identity,
        cwd: &Path,
    ) -> Result<Self, String> {
        Self::from_config_with_extensions_and_system_dir(
            config,
            identity,
            cwd,
            &crate::paths::system_config_dir(),
        )
    }

    fn from_config_with_extensions_and_system_dir(
        config: &neurust::config::Config,
        identity: &neurust::Identity,
        cwd: &Path,
        system_dir: &Path,
    ) -> Result<Self, String> {
        let mut walk = Self::from_config_with_system_dir(config, identity, cwd, system_dir)?;
        let assets = collect_enabled_extension_assets(identity, cwd)?;
        if !assets.is_empty() {
            let asset_dir = materialize_client_config_assets(identity, cwd, &assets)?;
            walk.structured.dirs = runtime_config_dirs(identity, cwd, &asset_dir);
        }
        Ok(walk)
    }

    /// Loads the per-user and workspace/project layers in the client process,
    /// then sends only the bounded, redacted effective snapshot to the daemon.
    /// Administrator policy is deliberately excluded and must be loaded by
    /// the daemon from its trusted system config root.
    pub fn client_snapshot(
        identity: &neurust::Identity,
        cwd: &Path,
    ) -> Result<ConfigSnapshot, String> {
        let walk = Self::load_client(identity, cwd)?;
        if walk.layers.iter().any(|layer| layer.area == ConfigArea::System) {
            return Err("client config snapshot unexpectedly contains a system layer".into());
        }
        let mut snapshot = walk.redacted_snapshot();
        snapshot.credential_backend =
            crate::credential_store::backend(&identity.paths().config_dir)?;
        snapshot.assets = collect_client_config_assets(identity, &toml_json_value(&walk.tree))?;
        snapshot.assets.extend(collect_enabled_extension_assets(identity, cwd)?);
        checked_config_snapshot(snapshot)
    }

    /// Loads user and project config with source text for client-owned edits.
    pub fn load_client(identity: &neurust::Identity, cwd: &Path) -> Result<Self, String> {
        let config = neurust::config::Config::load_with_global(identity, cwd)?;
        let walk = Self::from_config(&config, identity, cwd)?;
        if walk.layers.iter().any(|layer| layer.area == ConfigArea::System) {
            return Err("client config snapshot unexpectedly contains a system layer".into());
        }
        Ok(walk)
    }

    /// Rebuilds an operational config view from a client snapshot and the
    /// daemon's independently loaded administrator policy.
    pub fn from_client_snapshot(
        snapshot: ConfigSnapshot,
        identity: &neurust::Identity,
        cwd: &Path,
    ) -> Result<Self, String> {
        Self::from_client_snapshot_with_system_dir(
            snapshot,
            identity,
            cwd,
            &crate::paths::system_config_dir(),
        )
    }

    fn from_client_snapshot_with_system_dir(
        snapshot: ConfigSnapshot,
        identity: &neurust::Identity,
        cwd: &Path,
        system_dir: &Path,
    ) -> Result<Self, String> {
        let snapshot = checked_config_snapshot(snapshot)?;
        if snapshot.layers.iter().any(|layer| layer.area == ConfigArea::System) {
            return Err("client config snapshot must not contain a system layer".into());
        }
        if snapshot.layers.iter().any(|layer| layer.values.get("security").is_some()) {
            return Err("client config snapshot cannot set administrator security policy".into());
        }
        validate_client_snapshot_paths(&snapshot.layers, identity, cwd)?;
        validate_client_snapshot_assets(
            &snapshot.assets,
            &snapshot.tree,
            &identity.paths().config_dir,
        )?;
        let mut merged = TomlMap::new();
        for layer in &snapshot.layers {
            let values = layer.values.as_object().ok_or_else(|| {
                format!("config layer {} must be an object", layer.path.display())
            })?;
            neurust::config::merge_into(
                &mut merged,
                toml_config_value(&Value::Object(values.clone()))?,
            );
        }
        if toml_json_value(&TomlValue::Table(merged)) != snapshot.tree {
            return Err("client config snapshot tree does not match its ordered layers".into());
        }
        let mut layers = Vec::new();
        if let Some(system) = load_system_config_layer(identity, system_dir)? {
            layers.push(ConfigSnapshotLayer {
                area: ConfigArea::System,
                path: system.path,
                values: toml_json_value(&system.values),
            });
        }
        layers.extend(snapshot.layers);
        let mut merged = TomlMap::new();
        for layer in &layers {
            let values = layer.values.as_object().ok_or_else(|| {
                format!("config layer {} must be an object", layer.path.display())
            })?;
            neurust::config::merge_into(
                &mut merged,
                toml_config_value(&Value::Object(values.clone()))?,
            );
        }
        let asset_dir = materialize_client_config_assets(identity, cwd, &snapshot.assets)?;
        let mut walk = Self::from_snapshot(
            checked_config_snapshot(ConfigSnapshot {
                tree: toml_json_value(&TomlValue::Table(merged)),
                layers,
                assets: Vec::new(),
                credential_backend: snapshot.credential_backend,
            })?,
            identity,
            cwd,
        )?;
        walk.structured.dirs = runtime_config_dirs(identity, cwd, &asset_dir);
        let user_config_dir = &identity.paths().config_dir;
        for instruction in &mut walk.structured.instructions {
            let path = Path::new(instruction);
            if let Ok(relative) = path.strip_prefix(user_config_dir) {
                *instruction = asset_dir.join(relative).to_string_lossy().into_owned();
            }
        }
        Ok(walk)
    }

    fn from_config_with_system_dir(
        config: &neurust::config::Config,
        identity: &neurust::Identity,
        cwd: &Path,
        system_dir: &Path,
    ) -> Result<Self, String> {
        let global_dir = identity.paths().config_dir.clone();
        let project_root = neurust::config::project_dirs(cwd)
            .into_iter()
            .next()
            .unwrap_or_else(|| cwd.to_path_buf());
        let project_dir = project_root.join(identity.project_dir());
        let mut layers = Vec::new();
        let mut tree = TomlMap::new();
        for path in &config.sources {
            let text = read_text_bounded(path, MAX_CONFIG_SOURCE_BYTES)
                .map_err(|e| format!("cannot read config {}: {e}", path.display()))?;
            let values = parse_toml_config(&text)
                .map_err(|e| format!("cannot parse config {}: {e}", path.display()))?;
            let is_system = path.parent() == Some(system_dir)
                && identity.config_files().iter().any(|name| {
                    path.file_name().and_then(|file| file.to_str()) == Some(name.as_str())
                });
            let is_global = path.parent() == Some(global_dir.as_path())
                && identity.config_files().iter().any(|name| {
                    path.file_name().and_then(|file| file.to_str()) == Some(name.as_str())
                });
            let area = if is_system {
                validate_system_config_source(path, system_dir)?;
                ConfigArea::System
            } else if is_global {
                ConfigArea::Global
            } else {
                ConfigArea::Project
            };
            if area == ConfigArea::System && contains_provider_secret(&values) {
                return Err(format!(
                    "system config {} cannot contain per-user provider credentials",
                    path.display()
                ));
            }
            neurust::config::merge_into(&mut tree, values.clone());
            layers.push(ConfigLayer { area, path: path.clone(), values, contents: text });
        }
        let tree = TomlValue::Table(tree);
        if tree != config.document {
            return Err("config walk does not match the runtime's merged config document".into());
        }
        let effective_security_policy = effective_security_policy(&layers)?;
        let mut values = BTreeMap::new();
        flatten("", &tree, &mut values);
        let mut structured = config.clone();
        structured.dirs = bounded_config_dirs(
            &structured.dirs,
            &[system_dir.to_path_buf(), global_dir.clone()],
            cwd,
        );
        Ok(Self {
            layers,
            tree,
            values,
            structured,
            effective_security_policy,
            credential_backend: crate::credential_store::backend(&global_dir)?,
            global_dir,
            project_dir,
        })
    }

    pub fn source_for(&self, key: &str) -> Option<&Path> {
        self.layers
            .iter()
            .rev()
            .find(|layer| get_path(&layer.values, key).is_some())
            .map(|l| l.path.as_path())
    }

    /// Whether a key is present in a specific config layer.
    #[must_use]
    pub fn contains_in(&self, area: ConfigArea, key: &str) -> bool {
        self.layers.iter().any(|layer| layer.area == area && get_path(&layer.values, key).is_some())
    }

    pub fn target_for(&self, area: ConfigArea) -> PathBuf {
        self.layers
            .iter()
            .rev()
            .find(|layer| layer.area == area)
            .map(|l| l.path.clone())
            .unwrap_or_else(|| match area {
                ConfigArea::System => crate::paths::system_config_dir().join("picogent.toml"),
                ConfigArea::Global => self.global_dir.join("picogent.toml"),
                ConfigArea::Project => self.project_dir.join("picogent.toml"),
            })
    }

    /// Persists a provider profile while retaining configured secret values
    /// omitted from a redacted client update.
    pub fn set_provider(
        &mut self,
        area: ConfigArea,
        provider_id: &str,
        value: Value,
    ) -> Result<(), ConfigEditError> {
        ensure_writable_area(area)?;
        let target = self.target_for(area);
        let existing = self
            .layers
            .iter()
            .find(|layer| layer.path == target)
            .and_then(|layer| layer.values.get("provider"))
            .and_then(|providers| providers.get(provider_id))
            .map(toml_json_value)
            .and_then(|provider| provider.as_object().cloned())
            .unwrap_or_default();
        let updated = value.as_object();
        let merged = merge_provider_update(existing, updated);
        self.set(area, &format!("provider.{provider_id}"), Value::Object(merged))
    }

    /// Writes one provider secret into the selected layer. This method is
    /// called by the client for config-file storage and to retain empty field
    /// markers for keyring storage. Secret values never enter config snapshots.
    pub fn set_provider_secret(
        &mut self,
        area: ConfigArea,
        provider_id: &str,
        field: &str,
        value: &str,
    ) -> Result<(), ConfigEditError> {
        ensure_writable_area(area)?;
        let mut provider = self.target_provider(area, provider_id);
        match field {
            "api_key" => {
                provider.insert("api_key".into(), Value::String(value.into()));
            }
            header if header.strip_prefix("header:").is_some() => {
                let name = &header[7..];
                validate_provider_secret_header(name).map_err(ConfigEditError::Other)?;
                let headers = provider
                    .entry("headers")
                    .or_insert_with(|| Value::Object(Map::new()))
                    .as_object_mut()
                    .ok_or_else(|| {
                        ConfigEditError::Other("provider headers must be an object".into())
                    })?;
                headers.insert(name.into(), Value::String(value.into()));
            }
            _ => return Err(ConfigEditError::Other("unsupported provider secret field".into())),
        }
        self.set_provider(area, provider_id, Value::Object(provider))
    }

    /// Removes one provider secret from a specific source layer after the
    /// daemon has verified the corresponding keyring write.
    pub fn remove_provider_secret(
        &mut self,
        area: ConfigArea,
        provider_id: &str,
        field: &str,
    ) -> Result<(), ConfigEditError> {
        let mut provider = self.target_provider(area, provider_id);
        match field {
            "api_key" => {
                provider.remove("api_key");
            }
            header if header.strip_prefix("header:").is_some() => {
                let name = &header[7..];
                validate_provider_secret_header(name).map_err(ConfigEditError::Other)?;
                if let Some(headers) = provider.get_mut("headers").and_then(Value::as_object_mut) {
                    headers.remove(name);
                }
            }
            _ => return Err(ConfigEditError::Other("unsupported provider secret field".into())),
        }
        self.set(area, &format!("provider.{provider_id}"), Value::Object(provider))
    }

    fn target_provider(&self, area: ConfigArea, provider_id: &str) -> Map<String, Value> {
        let target = self.target_for(area);
        self.layers
            .iter()
            .find(|layer| layer.path == target)
            .and_then(|layer| layer.values.get("provider"))
            .and_then(|providers| providers.get(provider_id))
            .map(toml_json_value)
            .and_then(|provider| provider.as_object().cloned())
            .unwrap_or_default()
    }

    pub fn provider_secrets(&self) -> Vec<(PathBuf, String, String, String)> {
        let mut secrets = Vec::new();
        for layer in &self.layers {
            let Some(providers) = layer.values.get("provider").and_then(TomlValue::as_table) else {
                continue;
            };
            for (provider_id, provider) in providers {
                let Some(provider) = provider.as_table() else { continue };
                let api_key = provider
                    .get("api_key")
                    .and_then(TomlValue::as_str)
                    .filter(|value| !value.is_empty());
                if let Some(value) = api_key {
                    secrets.push((
                        layer.path.clone(),
                        provider_id.clone(),
                        "api_key".into(),
                        value.into(),
                    ));
                }
                if let Some(headers) = provider.get("headers").and_then(TomlValue::as_table) {
                    for (name, value) in headers {
                        if is_secret_header(name)
                            && let Some(value) = value.as_str().filter(|v| !v.is_empty())
                        {
                            secrets.push((
                                layer.path.clone(),
                                provider_id.clone(),
                                format!("header:{name}"),
                                value.into(),
                            ));
                        }
                    }
                }
            }
        }
        secrets
    }

    pub fn provider_secret_source(&self, provider_id: &str, field: &str) -> Option<&Path> {
        self.layers.iter().rev().find_map(|layer| {
            let provider = layer.values.get("provider")?.get(provider_id)?.as_table()?;
            let present = match field {
                "api_key" => {
                    provider.contains_key("api_key")
                        || provider
                            .get("_picogentSecretPresence")
                            .and_then(TomlValue::as_table)
                            .and_then(|presence| presence.get("api_key"))
                            .and_then(TomlValue::as_bool)
                            == Some(true)
                }
                header if header.starts_with("header:") => {
                    provider.get("headers").and_then(TomlValue::as_table).is_some_and(|headers| {
                        headers.keys().any(|name| name.eq_ignore_ascii_case(&header[7..]))
                    }) || provider
                        .get("_picogentSecretPresence")
                        .and_then(TomlValue::as_table)
                        .and_then(|presence| presence.get("headers"))
                        .and_then(TomlValue::as_array)
                        .is_some_and(|headers| {
                            headers
                                .iter()
                                .filter_map(TomlValue::as_str)
                                .any(|name| name.eq_ignore_ascii_case(&header[7..]))
                        })
                }
                _ => false,
            };
            present.then_some(layer.path.as_path())
        })
    }

    pub fn remove_provider_secret_at(
        &mut self,
        path: &Path,
        provider_id: &str,
        field: &str,
    ) -> Result<(), ConfigEditError> {
        let layer = self.layers.iter().find(|layer| layer.path == path).ok_or_else(|| {
            ConfigEditError::Other(format!("config source disappeared: {}", path.display()))
        })?;
        let area = layer.area;
        ensure_writable_area(area)?;
        let original = read_text_bounded(path, MAX_CONFIG_SOURCE_BYTES).map_err(|error| {
            ConfigEditError::Other(format!("cannot read {}: {error}", path.display()))
        })?;
        let mut provider = layer
            .values
            .get("provider")
            .and_then(|providers| providers.get(provider_id))
            .map(toml_json_value)
            .and_then(|provider| provider.as_object().cloned())
            .ok_or_else(|| {
                ConfigEditError::Other(format!("provider `{provider_id}` disappeared"))
            })?;
        match field {
            "api_key" => {
                provider.insert("api_key".into(), Value::String(String::new()));
            }
            header if header.starts_with("header:") => {
                let name = &header[7..];
                validate_provider_secret_header(name).map_err(ConfigEditError::Other)?;
                if let Some(headers) = provider.get_mut("headers").and_then(Value::as_object_mut) {
                    let key = headers.keys().find(|key| key.eq_ignore_ascii_case(name)).cloned();
                    if let Some(key) = key {
                        headers.insert(key, Value::String(String::new()));
                    }
                }
            }
            _ => return Err(ConfigEditError::Other("unsupported provider secret field".into())),
        }
        self.apply_edit(
            area,
            path,
            &format!("provider.{provider_id}"),
            Value::Object(provider),
            &original,
        )
        .map_err(ConfigEditError::Other)
    }

    /// Persist one setting as normalized TOML. The live KV tree changes only
    /// once the disk edit succeeds.
    pub fn set(
        &mut self,
        area: ConfigArea,
        key: &str,
        value: Value,
    ) -> Result<(), ConfigEditError> {
        ensure_writable_area(area)?;
        let path = self.target_for(area);
        let cached = self.layers.iter().find(|layer| layer.path == path);
        let original = match read_text_bounded(&path, MAX_CONFIG_SOURCE_BYTES) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && cached.is_some() => {
                return Err(ConfigEditError::MissingFile(Box::new(PendingConfigEdit {
                    area,
                    path,
                    key: key.into(),
                    value: Some(value),
                })));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(error) => {
                return Err(ConfigEditError::Other(format!(
                    "cannot read {}: {error}",
                    path.display()
                )));
            }
        };
        self.apply_edit(area, &path, key, value, &original).map_err(ConfigEditError::Other)
    }

    /// Applies several keys to one config document with one disk replacement.
    pub fn set_many(
        &mut self,
        area: ConfigArea,
        updates: &[(String, Value)],
    ) -> Result<(), ConfigEditError> {
        if updates.is_empty() {
            return Ok(());
        }
        ensure_writable_area(area)?;
        let path = self.target_for(area);
        let cached = self.layers.iter().find(|layer| layer.path == path);
        let original = match read_text_bounded(&path, MAX_CONFIG_SOURCE_BYTES) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && cached.is_some() => {
                let (key, value) = &updates[0];
                return Err(ConfigEditError::MissingFile(Box::new(PendingConfigEdit {
                    area,
                    path,
                    key: key.clone(),
                    value: Some(value.clone()),
                })));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(error) => {
                return Err(ConfigEditError::Other(format!(
                    "cannot read {}: {error}",
                    path.display()
                )));
            }
        };
        let updated = updates
            .iter()
            .try_fold(original, |contents, (key, value)| patch_toml(&contents, key, value))
            .map_err(ConfigEditError::Other)?;
        self.apply_document(area, &path, updated).map_err(ConfigEditError::Other)
    }

    /// Remove one key from the selected TOML layer and normalize the document.
    pub fn remove(&mut self, area: ConfigArea, key: &str) -> Result<(), ConfigEditError> {
        ensure_writable_area(area)?;
        let path = self.target_for(area);
        let cached = self.layers.iter().find(|layer| layer.path == path);
        let original = match read_text_bounded(&path, MAX_CONFIG_SOURCE_BYTES) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && cached.is_some() => {
                return Err(ConfigEditError::MissingFile(Box::new(PendingConfigEdit {
                    area,
                    path,
                    key: key.into(),
                    value: None,
                })));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(ConfigEditError::Other(format!(
                    "{key} is not configured in {}",
                    path.display()
                )));
            }
            Err(error) => {
                return Err(ConfigEditError::Other(format!(
                    "cannot read {}: {error}",
                    path.display()
                )));
            }
        };
        let updated = patch_toml_remove(&original, key).map_err(ConfigEditError::Other)?;
        self.apply_document(area, &path, updated).map_err(ConfigEditError::Other)
    }

    /// Reapplies an edit after the user approves restoring a vanished layer.
    /// If another process recreated the file while the dialog was open, its
    /// current contents win and receive only the requested key change.
    pub fn restore_and_set(&mut self, edit: &PendingConfigEdit) -> Result<(), String> {
        ensure_writable_area(edit.area).map_err(|error| error.to_string())?;
        let original = match read_text_bounded(&edit.path, MAX_CONFIG_SOURCE_BYTES) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => self
                .layers
                .iter()
                .find(|layer| layer.path == edit.path)
                .map(|layer| layer.contents.clone())
                .ok_or_else(|| {
                    format!("no in-memory copy is available for {}", edit.path.display())
                })?,
            Err(error) => return Err(format!("cannot read {}: {error}", edit.path.display())),
        };
        match &edit.value {
            Some(value) => {
                self.apply_edit(edit.area, &edit.path, &edit.key, value.clone(), &original)
            }
            None => {
                let updated = patch_toml_remove(&original, &edit.key)?;
                self.apply_document(edit.area, &edit.path, updated)
            }
        }
    }

    fn apply_edit(
        &mut self,
        area: ConfigArea,
        path: &Path,
        key: &str,
        value: Value,
        original: &str,
    ) -> Result<(), String> {
        let updated = patch_toml(original, key, &value)?;
        self.apply_document(area, path, updated)
    }

    fn apply_document(
        &mut self,
        area: ConfigArea,
        path: &Path,
        updated: String,
    ) -> Result<(), String> {
        ensure_writable_area(area).map_err(|error| error.to_string())?;
        let layer_values =
            parse_toml_config(&updated).map_err(|e| format!("config patch is invalid: {e}"))?;
        let mut layers = self.layers.clone();
        if let Some(layer) = layers.iter_mut().find(|layer| layer.path == path) {
            layer.values = layer_values;
            layer.contents = updated.clone();
        } else {
            let layer = ConfigLayer {
                area,
                path: path.to_path_buf(),
                values: layer_values,
                contents: updated.clone(),
            };
            if area == ConfigArea::Global {
                let position = layers
                    .iter()
                    .position(|existing| existing.area == ConfigArea::Project)
                    .unwrap_or(layers.len());
                layers.insert(position, layer);
            } else {
                layers.push(layer);
            }
        }
        let mut merged = TomlMap::new();
        for layer in &layers {
            neurust::config::merge_into(&mut merged, layer.values.clone());
        }
        let tree = TomlValue::Table(merged);
        let mut structured =
            decode_config_projection(neurust_config_projection(&tree), "updated config")?;
        structured.document = tree.clone();
        structured.sources = layers.iter().map(|layer| layer.path.clone()).collect();
        let mut values = BTreeMap::new();
        flatten("", &tree, &mut values);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
        }
        atomic_write(path, updated.as_bytes())?;
        self.layers = layers;
        self.tree = tree;
        self.values = values;
        self.structured = structured;
        Ok(())
    }
}

fn validate_client_snapshot_paths(
    layers: &[ConfigSnapshotLayer],
    identity: &neurust::Identity,
    cwd: &Path,
) -> Result<(), String> {
    let mut global_paths = Vec::new();
    for name in identity.config_files() {
        global_paths.push(identity.paths().config_dir.join(name));
    }
    let mut project_paths = Vec::new();
    for directory in neurust::config::project_dirs(cwd) {
        let mut config_dirs = vec![directory.clone().join(identity.project_dir())];
        config_dirs.extend(identity.config_dirs().iter().map(|name| directory.join(name)));
        for config_dir in config_dirs {
            for name in identity.config_files() {
                project_paths.push(config_dir.join(name));
            }
        }
        for name in identity.config_files() {
            project_paths.push(directory.join(name));
        }
    }
    for layer in layers {
        let allowed = match layer.area {
            ConfigArea::System => {
                return Err("client config snapshot must not contain a system layer".into());
            }
            ConfigArea::Global => &global_paths,
            ConfigArea::Project => &project_paths,
        };
        let layer_path = normalize_absolute_path(&layer.path).ok_or_else(|| {
            format!("client config layer path is not absolute: {}", layer.path.display())
        })?;
        if !allowed
            .iter()
            .filter_map(|candidate| normalize_absolute_path(candidate))
            .any(|candidate| candidate == layer_path)
        {
            return Err(format!(
                "client config layer path is outside its declared scope: {}",
                layer.path.display()
            ));
        }
    }
    Ok(())
}

fn collect_client_config_assets(
    identity: &neurust::Identity,
    tree: &Value,
) -> Result<Vec<ConfigSnapshotAsset>, String> {
    let root = &identity.paths().config_dir;
    let mut paths = Vec::new();
    for directory in ["agent", "agents", "mode", "modes"] {
        collect_markdown_files(&root.join(directory), 0, &mut paths)?;
    }
    for entry in tree.get("instructions").and_then(Value::as_array).into_iter().flatten() {
        let Some(entry) = entry.as_str() else { continue };
        if entry.contains('*') || entry.contains('?') || entry.contains('[') {
            let matches = neurust::util::glob_files(root, entry, MAX_CONFIG_ASSET_COUNT + 1);
            paths.extend(matches.into_iter().filter(|path| {
                path.starts_with(root)
                    && path.extension().is_some_and(|extension| extension == "md")
            }));
        } else {
            let path = Path::new(entry);
            let path = if path.is_absolute() { path.to_path_buf() } else { root.join(path) };
            if path.starts_with(root) && path.extension().is_some_and(|ext| ext == "md") {
                paths.push(path);
            }
        }
    }
    paths.sort();
    paths.dedup();
    if paths.len() > MAX_CONFIG_ASSET_COUNT {
        return Err(format!("user config assets exceed the {MAX_CONFIG_ASSET_COUNT} file limit"));
    }
    let mut total = 0usize;
    let mut assets = Vec::with_capacity(paths.len());
    for path in paths {
        let relative = path
            .strip_prefix(root)
            .map_err(|_| "user config asset escaped its config directory".to_string())?;
        validate_config_asset_path(relative)?;
        let metadata = fs::symlink_metadata(&path).map_err(|error| {
            format!("cannot inspect user config asset {}: {error}", path.display())
        })?;
        if !metadata.file_type().is_file() {
            continue;
        }
        if metadata.len() as usize > MAX_CONFIG_ASSET_BYTES {
            return Err(format!(
                "user config asset {} exceeds the per-file size limit",
                path.display()
            ));
        }
        let contents = read_text_bounded(&path, MAX_CONFIG_ASSET_BYTES).map_err(|error| {
            format!("cannot read user config asset {}: {error}", path.display())
        })?;
        total = total.saturating_add(contents.len());
        if total > MAX_CONFIG_ASSETS_BYTES {
            return Err(format!(
                "user config assets exceed the {MAX_CONFIG_ASSETS_BYTES} byte limit"
            ));
        }
        assets.push(ConfigSnapshotAsset { path: relative.to_path_buf(), contents });
    }
    Ok(assets)
}

fn collect_enabled_extension_assets(
    identity: &neurust::Identity,
    workspace: &Path,
) -> Result<Vec<ConfigSnapshotAsset>, String> {
    let user_store = identity.paths().data_dir.join("extensions");
    let workspace_root = workspace
        .canonicalize()
        .map_err(|error| format!("cannot resolve workspace {}: {error}", workspace.display()))?;
    let local_store = workspace_root.join(".picogent").join("extensions");
    for path in [workspace_root.join(".picogent"), local_store.clone()] {
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_dir() => {}
            Ok(_) => {
                return Err(format!(
                    "workspace extension store component must be a real directory: {}",
                    path.display()
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "cannot inspect workspace extension store {}: {error}",
                    path.display()
                ));
            }
        }
    }

    let mut by_id = BTreeMap::<String, Vec<ConfigSnapshotAsset>>::new();
    for store in [&user_store, &local_store] {
        for installed in crate::extensions::list_installed(store)? {
            let mut assets = Vec::new();
            if installed.enabled {
                let bundle = crate::extensions::validate_directory(&installed.path)?;
                let enabled = &installed.enabled_resources;
                if enabled.contains(&crate::extensions::ExtensionResourceKind::Agents) {
                    for member in &bundle.manifest.agents {
                        assets.push(bundle_asset(&bundle, member, BundleAssetKind::Agent)?);
                    }
                }
                if enabled.contains(&crate::extensions::ExtensionResourceKind::Skills) {
                    for member in &bundle.manifest.skills {
                        assets.push(bundle_asset(&bundle, member, BundleAssetKind::Skill)?);
                    }
                }
                if enabled.contains(&crate::extensions::ExtensionResourceKind::Commands) {
                    for member in &bundle.manifest.commands {
                        assets.push(bundle_asset(&bundle, member, BundleAssetKind::Command)?);
                    }
                }
                if enabled.contains(&crate::extensions::ExtensionResourceKind::CommandTools) {
                    for member in &bundle.manifest.command_tools {
                        assets.push(bundle_asset(&bundle, member, BundleAssetKind::CommandTool)?);
                    }
                }
                if enabled.contains(&crate::extensions::ExtensionResourceKind::Hooks) {
                    for (index, hook) in bundle.manifest.hooks.iter().enumerate() {
                        let binding = crate::extensions::HookBinding {
                            event: hook.event,
                            tool: format!("command_{}-{}", installed.id, hook.tool),
                        };
                        let contents = toml::to_string(&binding).map_err(|error| {
                            format!("cannot encode extension hook for `{}`: {error}", installed.id)
                        })?;
                        assets.push(ConfigSnapshotAsset {
                            path: PathBuf::from("hooks")
                                .join(format!("{}__{index}.toml", installed.id)),
                            contents,
                        });
                    }
                }
            }
            // Workspace-local bundles override same-ID per-user bundles only
            // in this workspace, including when locally disabled. Bundle
            // identity stays stable across scopes.
            by_id.insert(installed.id, assets);
        }
    }
    Ok(by_id.into_values().flatten().collect())
}

#[derive(Clone, Copy)]
enum BundleAssetKind {
    Agent,
    Skill,
    Command,
    CommandTool,
}

fn bundle_asset(
    bundle: &crate::extensions::ValidatedBundle,
    member: &Path,
    kind: BundleAssetKind,
) -> Result<ConfigSnapshotAsset, String> {
    let contents = read_text_bounded(&bundle.root.join(member), MAX_CONFIG_ASSET_BYTES)
        .map_err(|error| format!("cannot read extension member {}: {error}", member.display()))?;
    let components = member
        .components()
        .filter_map(|component| match component {
            std::path::Component::Normal(part) => part.to_str(),
            _ => None,
        })
        .collect::<Vec<_>>();
    if components.is_empty() {
        return Err(format!("invalid extension member path: {}", member.display()));
    }
    let id = &bundle.manifest.id;
    let path = match kind {
        BundleAssetKind::Agent => {
            let file_name = components.last().expect("member has components");
            let stem = Path::new(file_name)
                .file_stem()
                .and_then(|stem| stem.to_str())
                .ok_or_else(|| format!("invalid agent member name: {}", member.display()))?;
            let extension =
                Path::new(file_name).extension().and_then(|ext| ext.to_str()).unwrap_or("md");
            let parent = components
                .iter()
                .skip(1)
                .take(components.len().saturating_sub(2))
                .copied()
                .collect::<Vec<_>>()
                .join("__");
            let name = if parent.is_empty() {
                format!("{id}__{stem}.{extension}")
            } else {
                format!("{id}__{parent}__{stem}.{extension}")
            };
            PathBuf::from("agents").join(name)
        }
        BundleAssetKind::Skill => {
            if components.len() < 3 {
                return Err(format!(
                    "skill members must be inside a named skill directory: {}",
                    member.display()
                ));
            }
            let name = format!("{id}__{}", components[1]);
            let mut path = PathBuf::from("skills").join(name);
            for component in components.iter().skip(2) {
                path.push(component);
            }
            let contents = namespace_skill_name(&contents, id)?;
            return Ok(ConfigSnapshotAsset { path, contents });
        }
        BundleAssetKind::Command => {
            if components.len() < 2 {
                return Err(format!(
                    "command member must be below a commands directory: {}",
                    member.display()
                ));
            }
            let mut path = PathBuf::from("commands").join(id);
            for component in components.iter().skip(1) {
                path.push(component);
            }
            path
        }
        BundleAssetKind::CommandTool => {
            use sha2::Digest;

            let member_key = components.join("/");
            let digest = sha2::Sha256::digest(member_key.as_bytes());
            let file_name =
                digest[..16].iter().map(|byte| format!("{byte:02x}")).collect::<String>();
            let mut tool: toml::Value = toml::from_str(&contents)
                .map_err(|error| format!("invalid command tool {}: {error}", member.display()))?;
            let table = tool.as_table_mut().ok_or_else(|| {
                format!("command tool {} must contain a TOML table", member.display())
            })?;
            let tool_id = table
                .get("id")
                .and_then(toml::Value::as_str)
                .ok_or_else(|| format!("command tool {} must declare an id", member.display()))?
                .to_owned();
            let namespaced_id = format!("{id}-{tool_id}");
            if namespaced_id.len() > 48 {
                return Err(format!(
                    "namespaced command tool ID `{namespaced_id}` exceeds the 48-character limit"
                ));
            }
            table.insert("id".to_owned(), toml::Value::String(namespaced_id));
            let contents = toml::to_string(&tool).map_err(|error| {
                format!("cannot encode command tool {}: {error}", member.display())
            })?;
            return Ok(ConfigSnapshotAsset {
                path: PathBuf::from("command_tools").join(format!("{id}__{file_name}.toml")),
                contents,
            });
        }
    };
    Ok(ConfigSnapshotAsset { path, contents })
}

fn namespace_skill_name(contents: &str, bundle_id: &str) -> Result<String, String> {
    let parsed = neurust::config::markdown::parse_skill(contents);
    let name = format!("{bundle_id}__");
    match parsed.data {
        neurust::config::markdown::FrontmatterData::Toml(mut metadata) => {
            let Some(table) = metadata.as_table_mut() else {
                return Err("extension skill frontmatter must be a TOML table".into());
            };
            let Some(value) = table.get_mut("name") else {
                return Ok(contents.to_owned());
            };
            let Some(skill_name) = value.as_str() else {
                return Err("extension skill frontmatter name must be a string".into());
            };
            if !skill_name.starts_with(&name) {
                *value = toml::Value::String(format!("{name}{skill_name}"));
            }
            let metadata = toml::to_string(&metadata).map_err(|error| {
                format!("cannot encode namespaced extension skill metadata: {error}")
            })?;
            Ok(format!("+++\n{metadata}+++\n{}", parsed.body))
        }
        neurust::config::markdown::FrontmatterData::Yaml(metadata) => {
            let mut metadata: serde_json::Value =
                neurust::config::markdown::FrontmatterData::Yaml(metadata)
                    .deserialize()
                    .map_err(|error| format!("invalid extension skill metadata: {error}"))?;
            let Some(table) = metadata.as_object_mut() else {
                return Err("extension skill frontmatter must be a YAML mapping".into());
            };
            let Some(value) = table.get_mut("name") else {
                return Ok(contents.to_owned());
            };
            let Some(skill_name) = value.as_str() else {
                return Err("extension skill frontmatter name must be a string".into());
            };
            if !skill_name.starts_with(&name) {
                *value = serde_json::Value::String(format!("{name}{skill_name}"));
            }
            let metadata = serde_saphyr::to_string(&metadata).map_err(|error| {
                format!("cannot encode namespaced extension skill metadata: {error}")
            })?;
            Ok(format!("---\n{metadata}---\n{}", parsed.body))
        }
        neurust::config::markdown::FrontmatterData::Invalid(error) => {
            Err(format!("cannot namespace extension skill with invalid frontmatter: {error}"))
        }
    }
}

fn collect_markdown_files(
    directory: &Path,
    depth: usize,
    paths: &mut Vec<PathBuf>,
) -> Result<(), String> {
    if depth > 16 {
        return Err(format!(
            "user config asset directory is nested too deeply: {}",
            directory.display()
        ));
    }
    let metadata = match fs::symlink_metadata(directory) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(format!(
                "cannot inspect user config asset directory {}: {error}",
                directory.display()
            ));
        }
    };
    if !metadata.file_type().is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(directory).map_err(|error| {
        format!("cannot read user config asset directory {}: {error}", directory.display())
    })? {
        let entry = entry.map_err(|error| error.to_string())?;
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path).map_err(|error| {
            format!("cannot inspect user config asset {}: {error}", path.display())
        })?;
        if metadata.file_type().is_symlink() {
            continue;
        }
        if metadata.file_type().is_dir() {
            collect_markdown_files(&path, depth + 1, paths)?;
        } else if metadata.file_type().is_file() && path.extension().is_some_and(|ext| ext == "md")
        {
            paths.push(path);
        }
        if paths.len() > MAX_CONFIG_ASSET_COUNT {
            return Err(format!(
                "user config assets exceed the {MAX_CONFIG_ASSET_COUNT} file limit"
            ));
        }
    }
    Ok(())
}

fn validate_config_asset_path(path: &Path) -> Result<(), String> {
    if path.is_absolute()
        || path.extension().is_none_or(|extension| extension != "md" && extension != "toml")
        || path.components().any(|component| !matches!(component, std::path::Component::Normal(_)))
    {
        return Err(format!("invalid user config asset path: {}", path.display()));
    }
    Ok(())
}

fn materialize_client_config_assets(
    identity: &neurust::Identity,
    workspace: &Path,
    assets: &[ConfigSnapshotAsset],
) -> Result<PathBuf, String> {
    use sha2::Digest;

    let assets = validate_config_assets(assets)?;
    let mut hasher = sha2::Sha256::new();
    for asset in &assets {
        hasher.update(asset.path.to_string_lossy().as_bytes());
        hasher.update([0]);
        hasher.update(asset.contents.as_bytes());
        hasher.update([0]);
    }
    let version =
        hasher.finalize().iter().take(16).map(|byte| format!("{byte:02x}")).collect::<String>();
    let workspace_hash = sha2::Sha256::digest(workspace.to_string_lossy().as_bytes())
        .iter()
        .take(16)
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let root = identity
        .paths()
        .data_dir
        .join("workspace-config-assets")
        .join(workspace_hash)
        .join(version);
    fs::create_dir_all(&root).map_err(|error| {
        format!("cannot create workspace config asset store {}: {error}", root.display())
    })?;
    let metadata = fs::symlink_metadata(&root).map_err(|error| {
        format!("cannot inspect workspace config asset store {}: {error}", root.display())
    })?;
    if !metadata.file_type().is_dir() {
        return Err(format!("refusing unsafe workspace config asset store {}", root.display()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).map_err(|error| {
            format!("cannot protect workspace config asset store {}: {error}", root.display())
        })?;
    }
    for asset in assets {
        let path = root.join(&asset.path);
        let parent = path.parent().expect("validated asset path has a parent");
        ensure_config_asset_parent(&root, parent)?;
        if let Ok(metadata) = fs::symlink_metadata(&path)
            && !metadata.file_type().is_file()
        {
            return Err(format!("refusing unsafe workspace config asset {}", path.display()));
        }
        atomic_write(&path, asset.contents.as_bytes())?;
    }
    Ok(root)
}

fn ensure_config_asset_parent(root: &Path, parent: &Path) -> Result<(), String> {
    let relative = parent
        .strip_prefix(root)
        .map_err(|_| "workspace config asset parent escaped its store".to_string())?;
    let mut current = root.to_path_buf();
    for component in relative.components() {
        let std::path::Component::Normal(component) = component else {
            return Err("workspace config asset parent has an invalid component".into());
        };
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_dir() => {}
            Ok(_) => {
                return Err(format!(
                    "refusing unsafe workspace config asset directory {}",
                    current.display()
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(&current).map_err(|error| {
                    format!(
                        "cannot create workspace config asset directory {}: {error}",
                        current.display()
                    )
                })?;
            }
            Err(error) => {
                return Err(format!(
                    "cannot inspect workspace config asset directory {}: {error}",
                    current.display()
                ));
            }
        }
    }
    Ok(())
}

fn validate_config_assets(
    assets: &[ConfigSnapshotAsset],
) -> Result<Vec<ConfigSnapshotAsset>, String> {
    if assets.len() > MAX_CONFIG_ASSET_COUNT {
        return Err(format!("user config assets exceed the {MAX_CONFIG_ASSET_COUNT} file limit"));
    }
    let mut seen = std::collections::HashSet::new();
    let mut total = 0usize;
    for asset in assets {
        validate_config_asset_path(&asset.path)?;
        if !seen.insert(&asset.path) {
            return Err(format!("duplicate user config asset path: {}", asset.path.display()));
        }
        if asset.contents.len() > MAX_CONFIG_ASSET_BYTES {
            return Err(format!(
                "user config asset {} exceeds the per-file size limit",
                asset.path.display()
            ));
        }
        total = total.saturating_add(asset.contents.len());
    }
    if total > MAX_CONFIG_ASSETS_BYTES {
        return Err(format!("user config assets exceed the {MAX_CONFIG_ASSETS_BYTES} byte limit"));
    }
    let mut assets = assets.to_vec();
    assets.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(assets)
}

fn validate_client_snapshot_assets(
    assets: &[ConfigSnapshotAsset],
    tree: &Value,
    config_dir: &Path,
) -> Result<(), String> {
    let instruction_entries = tree
        .get("instructions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>();
    for asset in assets {
        let path = asset.path.to_string_lossy().replace('\\', "/");
        let is_agent_asset = asset.path.components().next().is_some_and(|component| {
            matches!(component, std::path::Component::Normal(name) if name.to_str().is_some_and(|name| ["agent", "agents", "mode", "modes"].contains(&name)))
        });
        let is_extension_resource = asset.path.components().next().is_some_and(|component| {
            matches!(component, std::path::Component::Normal(name) if name.to_str().is_some_and(|name| ["skills", "commands", "command_tools", "hooks"].contains(&name)))
        });
        let is_toml_resource = asset.path.components().next().is_some_and(|component| {
            matches!(component, std::path::Component::Normal(name) if name.to_str().is_some_and(|name| ["command_tools", "hooks"].contains(&name)))
        });
        let expected_extension = if is_toml_resource { "toml" } else { "md" };
        if asset.path.extension().is_none_or(|extension| extension != expected_extension) {
            return Err(format!(
                "user config asset has an invalid extension for its resource type: {}",
                asset.path.display()
            ));
        }
        let is_instruction_asset = instruction_entries.iter().any(|entry| {
            let configured = Path::new(entry);
            let configured = if configured.is_absolute() {
                let Ok(relative) = configured.strip_prefix(config_dir) else { return false };
                relative.to_string_lossy().replace('\\', "/")
            } else {
                configured.to_string_lossy().replace('\\', "/")
            };
            if configured.contains('*') || configured.contains('?') {
                neurust::util::wildcard_match(&path, &configured)
            } else {
                configured == path
            }
        });
        if !is_agent_asset && !is_extension_resource && !is_instruction_asset {
            return Err(format!(
                "user config asset is not referenced by config: {}",
                asset.path.display()
            ));
        }
    }
    Ok(())
}

fn runtime_config_dirs(
    identity: &neurust::Identity,
    cwd: &Path,
    user_asset_dir: &Path,
) -> Vec<PathBuf> {
    let system_dir = crate::paths::system_config_dir();
    let mut candidates = vec![system_dir.clone(), user_asset_dir.to_path_buf()];
    for directory in neurust::config::project_dirs(cwd) {
        let mut project_candidates = vec![directory.join(identity.project_dir())];
        project_candidates.extend(identity.config_dirs().iter().map(|name| directory.join(name)));
        if let Some(path) = project_candidates.into_iter().find(|path| path.is_dir()) {
            candidates.push(path);
        } else {
            candidates.push(directory);
        }
    }
    bounded_config_dirs(&candidates, &[system_dir, user_asset_dir.to_path_buf()], cwd)
}

fn bounded_config_dirs(
    candidates: &[PathBuf],
    trusted_roots: &[PathBuf],
    workspace: &Path,
) -> Vec<PathBuf> {
    let workspace = workspace.canonicalize().ok();
    let trusted_roots =
        trusted_roots.iter().map(|root| (root, root.canonicalize().ok())).collect::<Vec<_>>();
    candidates
        .iter()
        .filter_map(|candidate| {
            let canonical = candidate.canonicalize().ok();
            let trusted = trusted_roots.iter().any(|(root, canonical_root)| {
                candidate == *root || canonical.is_some() && canonical == *canonical_root
            });
            let inside_workspace = workspace
                .as_ref()
                .zip(canonical.as_ref())
                .is_some_and(|(workspace, candidate)| candidate.starts_with(workspace));
            (trusted || inside_workspace).then(|| canonical.unwrap_or_else(|| candidate.clone()))
        })
        .collect()
}

fn normalize_absolute_path(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::Prefix(_) | std::path::Component::RootDir => {
                normalized.push(component.as_os_str());
            }
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !normalized.pop() {
                    return None;
                }
            }
            std::path::Component::Normal(part) => normalized.push(part),
        }
    }
    Some(normalized)
}

fn validate_system_config_source(path: &Path, system_dir: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;

        let directory = fs::symlink_metadata(system_dir).map_err(|error| {
            format!("cannot inspect system config directory {}: {error}", system_dir.display())
        })?;
        if !directory.file_type().is_dir() || directory.uid() != 0 || directory.mode() & 0o022 != 0
        {
            return Err(format!(
                "system config directory must be root-owned and not group or world writable: {}",
                system_dir.display()
            ));
        }
        let file = fs::symlink_metadata(path).map_err(|error| {
            format!("cannot inspect system config file {}: {error}", path.display())
        })?;
        if !file.file_type().is_file() || file.uid() != 0 || file.mode() & 0o022 != 0 {
            return Err(format!(
                "system config file must be root-owned, regular, and not group or world writable: {}",
                path.display()
            ));
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        let _ = system_dir;
        Err(format!(
            "cannot trust system config until its Windows ACL is verified: {}",
            path.display()
        ))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = system_dir;
        Err(format!(
            "system config ownership cannot be verified on this platform: {}",
            path.display()
        ))
    }
}

fn load_system_config_layer(
    identity: &neurust::Identity,
    directory: &Path,
) -> Result<Option<ConfigLayer>, String> {
    for name in identity.config_files() {
        let path = directory.join(name);
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(format!("cannot inspect system config {}: {error}", path.display()));
            }
        };
        if metadata.len() > MAX_CONFIG_SNAPSHOT_BYTES as u64 {
            return Err(format!("system config {} exceeds the size limit", path.display()));
        }
        validate_system_config_source(&path, directory)?;
        let contents = read_text_bounded(&path, MAX_CONFIG_SNAPSHOT_BYTES)
            .map_err(|error| format!("cannot read system config {}: {error}", path.display()))?;
        let values = parse_toml_config(&contents)
            .map_err(|error| format!("cannot parse system config {}: {error}", path.display()))?;
        if contains_provider_secret(&values) {
            return Err(format!(
                "system config {} cannot contain per-user provider credentials",
                path.display()
            ));
        }
        return Ok(Some(ConfigLayer { area: ConfigArea::System, path, values, contents }));
    }
    Ok(None)
}

fn merge_provider_update(
    mut provider: Map<String, Value>,
    updated: Option<&Map<String, Value>>,
) -> Map<String, Value> {
    let mut headers =
        provider.get("headers").and_then(Value::as_object).cloned().unwrap_or_default();
    if let Some(updated_headers) =
        updated.and_then(|fields| fields.get("headers")).and_then(Value::as_object)
    {
        for (name, value) in updated_headers {
            let prior =
                headers.keys().find(|existing| existing.eq_ignore_ascii_case(name)).cloned();
            let preserve_secret = value.as_str() == Some("")
                && is_secret_header(name)
                && prior.as_ref().is_some_and(|existing| {
                    headers
                        .get(existing)
                        .and_then(Value::as_str)
                        .is_some_and(|secret| !secret.is_empty())
                });
            if !preserve_secret {
                if let Some(prior) = prior {
                    headers.remove(&prior);
                }
                headers.insert(name.clone(), value.clone());
            }
        }
    }
    if !headers.is_empty() || provider.contains_key("headers") {
        provider.insert("headers".into(), Value::Object(headers));
    }

    if let Some(updated) = updated {
        for (name, value) in updated {
            if name == "headers" || name == "_picogentSecretPresence" {
                continue;
            }
            let preserve_secret = name == "api_key"
                && value.as_str() == Some("")
                && provider
                    .get(name)
                    .and_then(Value::as_str)
                    .is_some_and(|secret| !secret.is_empty());
            if !preserve_secret {
                provider.insert(name.clone(), value.clone());
            }
        }
    }
    provider
}

pub fn validate_provider_secret_header(name: &str) -> Result<(), String> {
    if name.is_empty()
        || !name.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
    {
        return Err("provider secret header name is invalid".into());
    }
    let lowered = name.to_ascii_lowercase();
    if !["auth", "key", "token", "secret", "cookie", "credential"]
        .iter()
        .any(|marker| lowered.contains(marker))
    {
        return Err("only sensitive provider headers can use the credential store".into());
    }
    Ok(())
}

fn redact_provider_secrets(config: &TomlValue) -> TomlValue {
    let mut safe = config.clone();
    let Some(providers) = safe.get_mut("provider").and_then(TomlValue::as_table_mut) else {
        return safe;
    };
    for (_, provider) in providers.iter_mut() {
        let presence = provider_secret_presence(provider);
        redact_provider_value(provider);
        if let Some(provider) = provider.as_table_mut() {
            provider.insert("_picogentSecretPresence".into(), presence);
        }
    }
    safe
}

fn contains_provider_secret(config: &TomlValue) -> bool {
    config.get("provider").and_then(TomlValue::as_table).is_some_and(|providers| {
        providers.values().any(|provider| {
            provider_secret_presence(provider).as_table().is_some_and(|presence| {
                ["api_key", "authorization", "other_headers"]
                    .iter()
                    .any(|name| presence.get(*name).and_then(TomlValue::as_bool) == Some(true))
            })
        })
    })
}

fn effective_security_policy(
    layers: &[ConfigLayer],
) -> Result<crate::security_policy::SystemSecurityPolicy, String> {
    let mut effective = crate::security_policy::SystemSecurityPolicy::default();
    for layer in layers {
        let scoped = match layer.area {
            ConfigArea::System => {
                crate::security_policy::SystemSecurityPolicy::from_config(&layer.values)?
            }
            ConfigArea::Global => {
                crate::security_policy::SystemSecurityPolicy::from_user_config(&layer.values)?
            }
            ConfigArea::Project => crate::security_policy::SystemSecurityPolicy::default(),
        };
        effective = effective.intersect(&scoped);
    }
    Ok(effective)
}

fn provider_secret_presence(provider: &TomlValue) -> TomlValue {
    let key_configured = provider
        .get("api_key")
        .and_then(TomlValue::as_str)
        .is_some_and(|secret| !secret.is_empty());
    let headers = provider
        .get("headers")
        .and_then(TomlValue::as_table)
        .into_iter()
        .flat_map(|headers| headers.iter());
    let mut authorization = false;
    let mut other_headers = false;
    let mut secret_headers = std::collections::BTreeSet::new();
    for (name, value) in headers {
        if is_secret_header(name) {
            secret_headers.insert(name.clone());
            let configured = value.as_str().is_some_and(|secret| !secret.is_empty());
            if configured && name.eq_ignore_ascii_case("authorization") {
                authorization = true;
            } else if configured {
                other_headers = true;
            }
        }
    }
    let mut presence = TomlMap::new();
    presence.insert("api_key".into(), TomlValue::Boolean(key_configured));
    presence.insert("authorization".into(), TomlValue::Boolean(authorization));
    presence.insert("other_headers".into(), TomlValue::Boolean(other_headers));
    presence.insert(
        "headers".into(),
        TomlValue::Array(secret_headers.into_iter().map(TomlValue::String).collect()),
    );
    TomlValue::Table(presence)
}

fn redact_provider_value(value: &mut TomlValue) {
    match value {
        TomlValue::Table(table) => {
            table.retain(|name, _| !is_secret_field(name));
            for (name, value) in table.iter_mut() {
                if name.eq_ignore_ascii_case("headers")
                    && let Some(headers) = value.as_table_mut()
                {
                    headers.retain(|key, _| !is_secret_header(key));
                }
                redact_provider_value(value);
            }
        }
        TomlValue::Array(items) => items.iter_mut().for_each(redact_provider_value),
        _ => {}
    }
}

fn is_secret_field(name: &str) -> bool {
    let name = name.to_ascii_lowercase().replace(['_', '-'], "");
    ["apikey", "token", "secret", "password", "credential"]
        .iter()
        .any(|marker| name.contains(marker))
}

fn is_secret_header(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    ["auth", "key", "token", "secret", "cookie", "credential"]
        .iter()
        .any(|marker| name.contains(marker))
}

pub(crate) const MAX_CONFIG_SNAPSHOT_BYTES: usize = 1024 * 1024;

pub(crate) fn checked_config_snapshot(snapshot: ConfigSnapshot) -> Result<ConfigSnapshot, String> {
    let assets = validate_config_assets(&snapshot.assets)?;
    let snapshot = ConfigSnapshot { assets, ..snapshot };
    let size = serde_json::to_vec(&snapshot).map_err(|error| error.to_string())?.len();
    if size > MAX_CONFIG_SNAPSHOT_BYTES {
        return Err(format!(
            "redacted workspace config snapshot is {size} bytes; limit is {MAX_CONFIG_SNAPSHOT_BYTES} bytes"
        ));
    }
    Ok(snapshot)
}

fn flatten(prefix: &str, value: &TomlValue, out: &mut BTreeMap<String, TomlValue>) {
    match value {
        TomlValue::Table(map) if !map.is_empty() => {
            for (key, value) in map {
                let path = if prefix.is_empty() { key.clone() } else { format!("{prefix}.{key}") };
                flatten(&path, value, out);
            }
        }
        _ if !prefix.is_empty() => {
            out.insert(prefix.to_string(), value.clone());
        }
        _ => {}
    }
}
fn get_path<'a>(root: &'a TomlValue, key: &str) -> Option<&'a TomlValue> {
    key.split('.').try_fold(root, |v, part| v.get(part))
}
fn toml_config_value(value: &Value) -> Result<TomlValue, String> {
    let document = toml::Value::try_from(value.clone())
        .map_err(|error| format!("cannot convert JSON config snapshot to TOML values: {error}"))?;
    if !document.is_table() {
        return Err("configuration snapshot must contain a TOML table".into());
    }
    Ok(document)
}

/// Converts a TOML value into the JSON representation used by config RPCs.
pub fn toml_json_value(value: &TomlValue) -> Value {
    serde_json::to_value(value).expect("TOML configuration values serialize as JSON")
}

/// Removes Picogent-only administrator policy before typed settings cross into
/// Neurust. Host presentation settings stay in Neurust's generic extension map.
/// `ConfigWalk` retains the original document and extracts security policy
/// separately; the redacted UI document retains the provider marker for status.
fn neurust_config_projection(config: &TomlValue) -> TomlValue {
    let mut projected = config.clone();
    if let Some(table) = projected.as_table_mut() {
        table.remove("security");
    }
    if let Some(providers) = projected.get_mut("provider").and_then(TomlValue::as_table_mut) {
        for (_, provider) in providers.iter_mut() {
            if let Some(provider) = provider.as_table_mut() {
                provider.remove("_picogentSecretPresence");
            }
        }
    }
    projected
}

fn decode_config_projection(
    projected: TomlValue,
    context: &str,
) -> Result<neurust::config::Config, String> {
    projected
        .try_into()
        .map_err(|_| format!("{context} values do not match the expected Neurust schema"))
}
fn parse_toml_config(source: &str) -> Result<TomlValue, String> {
    neurust::config::parse_document(source)
}

fn patch_toml(source: &str, key: &str, value: &Value) -> Result<String, String> {
    let mut document = neurust::config::parse_document(source)?;
    let parts = key.split('.').collect::<Vec<_>>();
    if parts.iter().any(|part| part.is_empty()) {
        return Err("config key contains an empty path component".into());
    }
    let value = toml::Value::try_from(value.clone())
        .map_err(|error| format!("value cannot be represented in TOML: {error}"))?;
    set_toml_path(&mut document, &parts, value)?;
    toml::to_string_pretty(&document).map_err(|error| error.to_string())
}

fn set_toml_path(
    document: &mut toml::Value,
    path: &[&str],
    value: toml::Value,
) -> Result<(), String> {
    let Some((head, tail)) = path.split_first() else {
        return Err("config key is empty".into());
    };
    let table = document.as_table_mut().ok_or_else(|| {
        format!("cannot edit {head}: an intermediate config value is not a TOML table")
    })?;
    if tail.is_empty() {
        table.insert((*head).to_owned(), value);
        return Ok(());
    }
    let child = table
        .entry((*head).to_owned())
        .or_insert_with(|| toml::Value::Table(toml::map::Map::new()));
    set_toml_path(child, tail, value)
}

fn patch_toml_remove(source: &str, key: &str) -> Result<String, String> {
    let mut document = neurust::config::parse_document(source)?;
    let parts = key.split('.').collect::<Vec<_>>();
    if parts.iter().any(|part| part.is_empty()) {
        return Err("config key contains an empty path component".into());
    }
    if !remove_toml_path(&mut document, &parts) {
        return Err(format!("{key} is not configured"));
    }
    toml::to_string_pretty(&document).map_err(|error| error.to_string())
}

fn remove_toml_path(document: &mut toml::Value, path: &[&str]) -> bool {
    let Some((head, tail)) = path.split_first() else { return false };
    let Some(table) = document.as_table_mut() else { return false };
    if tail.is_empty() {
        return table.remove(*head).is_some();
    }
    let Some(child) = table.get_mut(*head) else { return false };
    if !remove_toml_path(child, tail) {
        return false;
    }
    if child.as_table().is_some_and(toml::map::Map::is_empty) {
        table.remove(*head);
    }
    true
}
fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let parent = path.parent().ok_or("config path has no parent")?;
    let temp = path.with_extension("picogent-tmp");
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)
        .map_err(|e| format!("cannot create config temporary file: {e}"))?;
    let permissions = fs::metadata(path).ok().map(|metadata| metadata.permissions());
    file.write_all(bytes).and_then(|_| file.sync_all()).map_err(|e| {
        let _ = fs::remove_file(&temp);
        format!("cannot write config: {e}")
    })?;
    if let Some(permissions) = permissions {
        file.set_permissions(permissions).and_then(|()| file.sync_all()).map_err(|e| {
            let _ = fs::remove_file(&temp);
            format!("cannot preserve config permissions: {e}")
        })?;
    }
    // `ReplaceFileW` cannot move its replacement file while our own handle is
    // still open. Reading is already handle-free here; release the temp writer
    // before asking Windows to install the completed replacement.
    drop(file);
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW, ReplaceFileW,
        };
        let from: Vec<u16> = temp.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        let to: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        // SAFETY: both paths are valid, NUL-terminated UTF-16 buffers kept
        // alive for the call; MoveFileExW does not retain either pointer.
        let moved = unsafe {
            if path.exists() {
                // ReplaceFile retains the destination file's security metadata.
                ReplaceFileW(
                    to.as_ptr(),
                    from.as_ptr(),
                    std::ptr::null(),
                    0,
                    std::ptr::null(),
                    std::ptr::null_mut(),
                )
            } else {
                MoveFileExW(
                    from.as_ptr(),
                    to.as_ptr(),
                    MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
                )
            }
        };
        if moved == 0 {
            let _ = fs::remove_file(&temp);
            return Err(format!(
                "cannot install config in {}: Windows error {}",
                parent.display(),
                std::io::Error::last_os_error()
            ));
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        fs::rename(&temp, path).map_err(|e| {
            let _ = fs::remove_file(&temp);
            format!("cannot install config in {}: {e}", parent.display())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn bounded_config_reads_accept_the_limit_and_reject_growth_past_it() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.toml");
        std::fs::write(&path, "x = '1234'").unwrap();
        assert_eq!(read_text_bounded(&path, 10).unwrap(), "x = '1234'");

        std::fs::write(&path, "x = '12345'").unwrap();
        let error = read_text_bounded(&path, 10).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn mcp_enable_edits_set_both_compatibility_flags_and_reject_path_syntax() {
        assert_eq!(
            mcp_server_enabled_updates("review_server-1", true).unwrap(),
            vec![
                ("mcp.review_server-1.enabled".into(), Value::Bool(true)),
                ("mcp.review_server-1.disabled".into(), Value::Bool(false)),
            ]
        );
        assert_eq!(
            mcp_server_enabled_updates("review_server-1", false).unwrap(),
            vec![
                ("mcp.review_server-1.enabled".into(), Value::Bool(false)),
                ("mcp.review_server-1.disabled".into(), Value::Bool(true)),
            ]
        );
        assert!(mcp_server_enabled_updates("nested.server", true).is_err());
        assert!(mcp_server_enabled_updates("", true).is_err());
    }

    #[test]
    fn stdio_mcp_setup_is_validated_and_default_off() {
        let command = vec!["/usr/bin/node".to_owned(), "server.js".to_owned()];
        let value = mcp_stdio_server_config(&command, Some("tools/docs")).unwrap();
        let config: neurust::config::McpServerConfig =
            serde_json::from_value(value.clone()).unwrap();
        assert_eq!(config.command.as_deref(), Some(command.as_slice()));
        assert_eq!(config.cwd.as_deref(), Some("tools/docs"));
        assert_eq!(config.enabled, Some(false));
        assert!(!config.is_enabled());
        assert!(mcp_stdio_server_config(&[], None).is_err());
        assert!(mcp_stdio_server_config(&["".to_owned()], None).is_err());
    }

    #[test]
    fn remote_mcp_setup_validates_endpoint_and_stays_disabled() {
        let value = mcp_http_server_config("https://mcp.example.test/v1").unwrap();
        let config: neurust::config::McpServerConfig =
            serde_json::from_value(value.clone()).unwrap();
        assert_eq!(config.server_url.as_deref(), Some("https://mcp.example.test/v1"));
        assert_eq!(config.enabled, Some(false));
        assert!(!config.is_enabled());
        assert!(config.tool_egress.is_empty());
        assert!(config.headers.is_empty());

        for endpoint in [
            "file:///etc/passwd",
            "https://",
            "https://user:password@mcp.example.test/",
            "https://mcp.example.test/#fragment",
            "https://mcp.example.test/\n",
        ] {
            assert!(mcp_http_server_config(endpoint).is_err(), "accepted {endpoint:?}");
        }
    }

    #[test]
    fn mcp_oauth_metadata_url_requires_public_https_url_shape() {
        assert_eq!(
            validate_mcp_oauth_client_metadata_url(
                "https://client.example.test/.well-known/oauth-client"
            )
            .unwrap(),
            "https://client.example.test/.well-known/oauth-client"
        );
        for value in [
            "http://client.example.test/metadata",
            "file:///tmp/client.json",
            "https://user:password@client.example.test/metadata",
            "https://client.example.test/metadata#fragment",
            "https://client.example.test/metadata\n",
        ] {
            assert!(validate_mcp_oauth_client_metadata_url(value).is_err(), "accepted {value:?}");
        }
        let config = mcp_http_server_config_with_client_metadata(
            "https://mcp.example.test/mcp",
            Some("https://client.example.test/.well-known/oauth-client"),
        )
        .unwrap();
        assert_eq!(
            config["oauth_client_metadata_url"],
            "https://client.example.test/.well-known/oauth-client"
        );
        assert_eq!(config["enabled"], false);
    }

    #[test]
    fn mcp_cwd_must_resolve_inside_the_workspace() {
        let workspace = tempfile::tempdir().unwrap();
        std::fs::create_dir(workspace.path().join("tools")).unwrap();
        assert_eq!(validate_mcp_cwd(workspace.path(), "tools").unwrap(), "tools");
        assert_eq!(validate_mcp_cwd(workspace.path(), ".").unwrap(), ".");
        assert!(validate_mcp_cwd(workspace.path(), "../outside").is_err());
        assert!(validate_mcp_cwd(workspace.path(), "missing").is_err());
    }

    #[test]
    fn mcp_egress_updates_preserve_other_tools_and_bound_remote_grants() {
        let mut config = neurust::config::Config::default();
        config.mcp.insert(
            "local".into(),
            neurust::config::McpServerConfig {
                tool_egress: std::collections::HashMap::from([(
                    "existing".into(),
                    vec![neurust::tool::NetworkDestination {
                        host: "keep.example".into(),
                        port: 443,
                    }],
                )]),
                ..Default::default()
            },
        );
        let destination = parse_mcp_destination("api.example:8443").unwrap();
        let (key, value) = mcp_tool_egress_update(
            config.mcp.get("local").unwrap(),
            &config.mcp["local"].tool_egress,
            "local",
            "fetch",
            Some(&[destination]),
        )
        .unwrap();
        assert_eq!(key, "mcp.local.tool_egress");
        assert_eq!(value["existing"][0]["host"], "keep.example");
        assert_eq!(value["fetch"][0]["port"], 8443);
        let (_, cleared) = mcp_tool_egress_update(
            config.mcp.get("local").unwrap(),
            &config.mcp["local"].tool_egress,
            "local",
            "existing",
            None,
        )
        .unwrap();
        assert_eq!(cleared["existing"], serde_json::json!([]));

        config.mcp.insert(
            "remote".into(),
            neurust::config::McpServerConfig {
                server_url: Some("https://mcp.example:443/rpc".into()),
                ..Default::default()
            },
        );
        let wrong = parse_mcp_destination("other.example:443").unwrap();
        assert!(
            mcp_tool_egress_update(
                config.mcp.get("remote").unwrap(),
                &config.mcp["remote"].tool_egress,
                "remote",
                "search",
                Some(&[wrong])
            )
            .is_err()
        );
        let (_, cleared) = mcp_tool_egress_update(
            config.mcp.get("remote").unwrap(),
            &config.mcp["remote"].tool_egress,
            "remote",
            "search",
            None,
        )
        .expect("remote tool egress can be cleared while discovery stays enabled");
        assert_eq!(cleared["search"], serde_json::json!([]));
    }

    #[test]
    fn mcp_destination_parser_requires_a_host_and_nonzero_port() {
        assert_eq!(parse_mcp_destination("api.example:443").unwrap().port, 443);
        assert_eq!(parse_mcp_destination("[2001:db8::1]:443").unwrap().host, "[2001:db8::1]");
        assert!(parse_mcp_destination("api.example:0").is_err());
        assert!(parse_mcp_destination("2001:db8::1:443").is_err());
        assert!(parse_mcp_destination("bad!.example:443").is_err());
    }

    #[test]
    fn agent_profile_update_and_removal_preserve_other_config_entries() {
        let source = "[agent.reviewer]\nsystem = 'Inspect changes'\ndescription = 'Reviewer'\n\n[agent.writer]\nsystem = 'Write code'\n";
        let updated = patch_toml(source, "agent.reviewer.tools.read", &json!(true)).unwrap();
        let updated = patch_toml(&updated, "agent.reviewer.model", &json!("local/coder")).unwrap();
        let updated: toml::Value = toml::from_str(&updated).unwrap();
        assert_eq!(updated["agent"]["reviewer"]["description"].as_str(), Some("Reviewer"));
        assert!(updated["agent"]["reviewer"]["tools"]["read"].as_bool().unwrap());
        assert_eq!(updated["agent"]["writer"]["system"].as_str(), Some("Write code"));

        let updated =
            patch_toml_remove(&toml::to_string_pretty(&updated).unwrap(), "agent.reviewer")
                .unwrap();
        let updated: toml::Value = toml::from_str(&updated).unwrap();
        assert!(updated["agent"].get("reviewer").is_none());
        assert_eq!(updated["agent"]["writer"]["system"].as_str(), Some("Write code"));
    }

    #[test]
    fn repository_configuration_loads_through_the_strict_schema() {
        let temporary = tempfile::tempdir().unwrap();
        let identity = neurust::identity::Identity::under(
            "picogent",
            env!("CARGO_PKG_VERSION"),
            temporary.path(),
            temporary.path(),
        );
        let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("Picogent crate is inside the workspace");

        let config = neurust::config::Config::load_with_global(&identity, repository)
            .expect("repository config must follow the checked-in TOML schema");

        assert_eq!(config.default_agent.as_deref(), Some("build"));
        assert!(config.permissions.rules().is_empty());
    }

    #[test]
    fn snapshot_redacts_provider_secrets_from_tree_and_each_layer() {
        let config = json!({
            "provider": {
                "example": {
                    "api_key": "top-key",
                    "access_token": "access-token",
                    "clientSecret": "client-secret",
                    "password": "password",
                    "headers": {
                        "Authorization": "auth-value",
                        "X-Subscription-Key": "header-key",
                        "Proxy-Authorization": "proxy-value",
                        "X-Tenant": "tenant-a"
                    }
                }
            }
        });
        let walk = ConfigWalk {
            layers: vec![ConfigLayer {
                area: ConfigArea::Project,
                path: PathBuf::from("config.toml"),
                values: toml_config_value(&config).unwrap(),
                contents: "raw secret-bearing source".into(),
            }],
            tree: toml_config_value(&config).unwrap(),
            values: BTreeMap::new(),
            structured: neurust::config::Config::default(),
            effective_security_policy: crate::security_policy::SystemSecurityPolicy::default(),
            credential_backend: crate::credential_store::Backend::Config,
            global_dir: PathBuf::new(),
            project_dir: PathBuf::new(),
        };

        let snapshot = walk.redacted_snapshot();
        let encoded = serde_json::to_string(&snapshot).unwrap();

        for secret in [
            "top-key",
            "access-token",
            "client-secret",
            "password",
            "auth-value",
            "header-key",
            "proxy-value",
            "raw secret-bearing source",
        ] {
            assert!(!encoded.contains(secret), "snapshot leaked {secret}");
        }
        assert!(
            snapshot.tree["provider"]["example"]["_picogentSecretPresence"]["api_key"]
                .as_bool()
                .unwrap()
        );
        assert_eq!(
            snapshot.tree["provider"]["example"]["_picogentSecretPresence"]["headers"],
            serde_json::json!(["Authorization", "Proxy-Authorization", "X-Subscription-Key"])
        );
        assert_eq!(snapshot.tree["provider"]["example"]["headers"]["X-Tenant"], "tenant-a");

        let document = walk.redacted_document().unwrap();
        let text = toml::to_string_pretty(&document).unwrap();
        assert!(!text.contains("top-key"));
        assert!(!text.contains("auth-value"));
        assert!(!text.contains("_picogentSecretPresence"));
    }

    #[test]
    fn chatgpt_background_consent_is_global_and_admin_can_forbid_it() {
        let system: TomlValue =
            toml::from_str("[security]\ndeny_chatgpt_plan_background_usage = false\n").unwrap();
        let global: TomlValue = toml::from_str(
            "[extensions.picogent.security]\nallow_chatgpt_plan_background_usage = true\n[extensions.picogent.auth]\nopenai = 'chatgpt'\n",
        )
        .unwrap();
        let layers = vec![
            ConfigLayer {
                area: ConfigArea::System,
                path: PathBuf::from("/usr/local/etc/picogent.toml"),
                values: system,
                contents: String::new(),
            },
            ConfigLayer {
                area: ConfigArea::Global,
                path: PathBuf::from("/user/config/picogent.toml"),
                values: global.clone(),
                contents: String::new(),
            },
        ];
        let walk = ConfigWalk {
            effective_security_policy: effective_security_policy(&layers).unwrap(),
            layers,
            tree: global,
            values: BTreeMap::new(),
            structured: neurust::config::Config::default(),
            credential_backend: crate::credential_store::Backend::Config,
            global_dir: PathBuf::new(),
            project_dir: PathBuf::new(),
        };
        assert!(walk.allows_chatgpt_plan_background_usage());
        assert!(walk.uses_chatgpt_plan_auth("openai"));
        assert!(walk.validate_daemon_provider_auth(false).is_ok());
        assert!(
            walk.validate_daemon_provider_auth(true)
                .unwrap_err()
                .contains("disabled in multi-user system-daemon mode")
        );

        let mut denied = walk.clone();
        denied.effective_security_policy.deny_chatgpt_plan_background_usage = true;
        assert!(!denied.allows_chatgpt_plan_background_usage());

        let mut project_only = walk;
        project_only.layers.retain(|layer| layer.area == ConfigArea::System);
        project_only.layers.push(ConfigLayer {
            area: ConfigArea::Project,
            path: PathBuf::from("/workspace/picogent.toml"),
            values: toml::from_str(
                "[extensions.picogent.security]\nallow_chatgpt_plan_background_usage = true\n",
            )
            .unwrap(),
            contents: String::new(),
        });
        assert!(!project_only.allows_chatgpt_plan_background_usage());
    }

    #[test]
    fn snapshot_size_limit_returns_a_clear_error() {
        let snapshot = ConfigSnapshot {
            tree: json!({"large": "x".repeat(MAX_CONFIG_SNAPSHOT_BYTES)}),
            layers: vec![],
            assets: vec![],
            credential_backend: crate::credential_store::Backend::Config,
        };

        let error = checked_config_snapshot(snapshot).unwrap_err();

        assert!(error.contains("redacted workspace config snapshot"));
        assert!(error.contains("limit is 1048576 bytes"));
    }

    #[test]
    fn client_snapshot_combines_user_and_project_layers_without_system_policy() {
        let root = tempfile::tempdir().unwrap();
        let config_dir = root.path().join("config");
        let workspace = root.path().join("workspace");
        let project_config = workspace.join(".picogent");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::create_dir_all(&project_config).unwrap();
        std::fs::write(
            config_dir.join("picogent.toml"),
            "model = 'provider/global'\n\n[provider.sample]\napi_key = 'user-secret'\n\n[extensions.picogent.security]\nallowed_tools = ['read']\nmax_memory_bytes = 536870912",
        )
        .unwrap();
        crate::credential_store::set_backend(
            &config_dir,
            crate::credential_store::Backend::Keyring,
        )
        .unwrap();
        std::fs::write(project_config.join("picogent.toml"), "small_model = 'provider/project'")
            .unwrap();
        let identity = neurust::identity::Identity::new(
            "picogent",
            env!("CARGO_PKG_VERSION"),
            neurust::identity::Paths {
                home: root.path().to_path_buf(),
                config_dir: config_dir.clone(),
                data_dir: root.path().join("data"),
                state_dir: root.path().join("state"),
                cache_dir: root.path().join("cache"),
                database: root.path().join("data/picogent.db"),
            },
        );
        let snapshot = ConfigWalk::client_snapshot(&identity, &workspace).unwrap();
        let encoded = serde_json::to_string(&snapshot).unwrap();
        let loaded_config =
            neurust::config::Config::load_with_global(&identity, &workspace).unwrap();
        let loaded_walk = ConfigWalk::from_config_with_system_dir(
            &loaded_config,
            &identity,
            &workspace,
            &root.path().join("system-config"),
        )
        .unwrap();

        assert_eq!(snapshot.credential_backend, crate::credential_store::Backend::Keyring);
        assert_eq!(snapshot.tree["model"], "provider/global");
        assert_eq!(snapshot.tree["small_model"], "provider/project");
        assert_eq!(snapshot.layers.len(), 2);
        assert!(snapshot.layers.iter().all(|layer| {
            layer.path.file_name().and_then(|name| name.to_str()) == Some("picogent.toml")
        }));
        assert!(snapshot.layers.iter().all(|layer| layer.area != ConfigArea::System));
        assert!(loaded_walk.effective_security_policy.allows_tool("read"));
        assert!(!loaded_walk.effective_security_policy.allows_tool("shell"));
        assert_eq!(loaded_walk.effective_security_policy.max_memory_bytes, Some(536_870_912));
        assert!(!encoded.contains("user-secret"));
        assert!(
            snapshot.tree["provider"]["sample"]["_picogentSecretPresence"]["api_key"]
                .as_bool()
                .unwrap()
        );
    }

    #[test]
    fn client_snapshot_cannot_supply_administrator_security_policy() {
        let root = tempfile::tempdir().unwrap();
        let config_dir = root.path().join("config");
        let workspace = root.path().join("workspace");
        let config_path = config_dir.join("picogent.toml");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();
        let identity = neurust::identity::Identity::new(
            "picogent",
            env!("CARGO_PKG_VERSION"),
            neurust::identity::Paths {
                home: root.path().to_path_buf(),
                config_dir,
                data_dir: root.path().join("data"),
                state_dir: root.path().join("state"),
                cache_dir: root.path().join("cache"),
                database: root.path().join("data/picogent.db"),
            },
        );
        let snapshot = ConfigSnapshot {
            tree: json!({"security":{"allowed_tools":["read"]}}),
            layers: vec![ConfigSnapshotLayer {
                area: ConfigArea::Global,
                path: config_path,
                values: json!({"security":{"allowed_tools":["read"]}}),
            }],
            assets: vec![],
            credential_backend: crate::credential_store::Backend::Config,
        };

        let error = ConfigWalk::from_client_snapshot(snapshot, &identity, &workspace)
            .expect_err("client data cannot provide administrator policy");

        assert!(error.contains("cannot set administrator security policy"), "{error}");
    }

    #[test]
    fn ui_config_merges_daemon_system_values_without_losing_client_sources() {
        let root = tempfile::tempdir().unwrap();
        let config_dir = root.path().join("config");
        let workspace = root.path().join("workspace");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();
        let global_config = config_dir.join("picogent.toml");
        let text = "model = 'provider/user'";
        std::fs::write(&global_config, text).unwrap();
        let identity = neurust::identity::Identity::new(
            "picogent",
            env!("CARGO_PKG_VERSION"),
            neurust::identity::Paths {
                home: root.path().to_path_buf(),
                config_dir,
                data_dir: root.path().join("data"),
                state_dir: root.path().join("state"),
                cache_dir: root.path().join("cache"),
                database: root.path().join("data/picogent.db"),
            },
        );
        let mut walk = ConfigWalk::load_client(&identity, &workspace).unwrap();
        let system_path = crate::paths::system_config_dir().join(&identity.config_files()[0]);
        let system_snapshot = ConfigSnapshot {
            tree: json!({
                "model":"provider/admin",
                "small_model":"provider/fast",
                "security":{"allowed_tools":["read"]}
            }),
            layers: vec![ConfigSnapshotLayer {
                area: ConfigArea::System,
                path: system_path.clone(),
                values: json!({
                    "model":"provider/admin",
                    "small_model":"provider/fast",
                    "security":{"allowed_tools":["read"]}
                }),
            }],
            assets: vec![],
            credential_backend: crate::credential_store::Backend::Config,
        };

        walk.merge_daemon_system_layer(&system_snapshot, &identity).unwrap();

        assert_eq!(walk.structured.model.as_deref(), Some("provider/user"));
        assert_eq!(walk.structured.small_model.as_deref(), Some("provider/fast"));
        assert_eq!(walk.layers[0].area, ConfigArea::System);
        assert_eq!(walk.layers[0].path, system_path);
        assert_eq!(walk.layers[1].path, global_config);
        assert_eq!(walk.layers[1].contents, text);
        assert!(walk.effective_security_policy.allows_tool("read"));
        assert!(!walk.effective_security_policy.allows_tool("shell"));
    }

    #[test]
    fn client_snapshot_carries_bounded_agent_and_instruction_assets() {
        let root = tempfile::tempdir().unwrap();
        let config_dir = root.path().join("config");
        let workspace = root.path().join("workspace");
        std::fs::create_dir_all(config_dir.join("agents")).unwrap();
        std::fs::create_dir_all(config_dir.join("guidance")).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();
        let absolute_instruction = config_dir.join("guidance/absolute.md");
        std::fs::write(
            config_dir.join("picogent.toml"),
            format!(
                "instructions = ['guidance/guide.md', {:?}]\n\n[extensions.picogent.security]\nallowed_tools = ['read']",
                absolute_instruction.to_string_lossy()
            ),
        )
        .unwrap();
        std::fs::write(
            config_dir.join("agents/reviewer.md"),
            "+++\nname = 'Reviewer'\n+++\nReview code.",
        )
        .unwrap();
        std::fs::write(config_dir.join("guidance/guide.md"), "Follow the local guide.").unwrap();
        std::fs::write(&absolute_instruction, "Follow the absolute guide.").unwrap();
        std::fs::write(config_dir.join("unreferenced.md"), "Do not include this.").unwrap();
        let identity = neurust::identity::Identity::new(
            "picogent",
            env!("CARGO_PKG_VERSION"),
            neurust::identity::Paths {
                home: root.path().to_path_buf(),
                config_dir: config_dir.clone(),
                data_dir: root.path().join("data"),
                state_dir: root.path().join("state"),
                cache_dir: root.path().join("cache"),
                database: root.path().join("data/picogent.db"),
            },
        );

        let snapshot = ConfigWalk::client_snapshot(&identity, &workspace).unwrap();

        assert_eq!(snapshot.assets.len(), 3);
        assert!(snapshot.assets.iter().any(|asset| asset.path == Path::new("agents/reviewer.md")));
        assert!(snapshot.assets.iter().any(|asset| asset.path == Path::new("guidance/guide.md")));
        assert!(
            snapshot.assets.iter().any(|asset| asset.path == Path::new("guidance/absolute.md"))
        );
        assert!(!snapshot.assets.iter().any(|asset| asset.path == Path::new("unreferenced.md")));
        let walk = ConfigWalk::from_client_snapshot_with_system_dir(
            snapshot,
            &identity,
            &workspace,
            &root.path().join("system-config"),
        )
        .unwrap();
        assert!(walk.effective_security_policy.allows_tool("read"));
        assert!(!walk.effective_security_policy.allows_tool("shell"));
        let user_assets = walk.structured.dirs.get(1).unwrap();
        assert!(user_assets.join("agents/reviewer.md").is_file());
        assert_eq!(
            std::fs::read_to_string(user_assets.join("guidance/guide.md")).unwrap(),
            "Follow the local guide."
        );
        let instructions = neurust::instructions::from_config(&walk.structured);
        assert_eq!(instructions.len(), 2);
        assert!(
            instructions.iter().any(|instruction| instruction.content == "Follow the local guide.")
        );
        assert!(instructions.iter().any(|instruction| {
            instruction.content == "Follow the absolute guide."
                && instruction.path.starts_with(user_assets.canonicalize().unwrap())
        }));
    }

    #[test]
    fn client_snapshot_includes_enabled_extensions_with_workspace_override() {
        let root = tempfile::tempdir().unwrap();
        let config_dir = root.path().join("config");
        let data_dir = root.path().join("data");
        let workspace = root.path().join("workspace");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();
        let identity = neurust::identity::Identity::new(
            "picogent",
            env!("CARGO_PKG_VERSION"),
            neurust::identity::Paths {
                home: root.path().to_path_buf(),
                config_dir,
                data_dir: data_dir.clone(),
                state_dir: root.path().join("state"),
                cache_dir: root.path().join("cache"),
                database: data_dir.join("picogent.db"),
            },
        );
        let user_source = root.path().join("user-bundle");
        std::fs::create_dir_all(user_source.join("agents")).unwrap();
        std::fs::write(
            user_source.join(crate::extensions::MANIFEST_FILE),
            "id = 'review-kit'\nversion = '1'\ndescription = 'Review helpers'\nagents = ['agents/reviewer.md']\n",
        )
        .unwrap();
        std::fs::write(user_source.join("agents/reviewer.md"), "User bundle agent.").unwrap();
        let user_store = data_dir.join("extensions");
        crate::extensions::install_local(&user_source, &user_store).unwrap();
        crate::extensions::enable_installed(&user_store, "review-kit").unwrap();

        let local_bundle = workspace.join(".picogent/extensions/review-kit");
        std::fs::create_dir_all(local_bundle.join("agents")).unwrap();
        std::fs::write(
            local_bundle.join(crate::extensions::MANIFEST_FILE),
            "id = 'review-kit'\nversion = '2'\ndescription = 'Workspace review helpers'\nagents = ['agents/reviewer.md']\n",
        )
        .unwrap();
        std::fs::write(local_bundle.join("agents/reviewer.md"), "Workspace bundle agent.").unwrap();

        let snapshot = ConfigWalk::client_snapshot(&identity, &workspace).unwrap();
        assert!(
            !snapshot
                .assets
                .iter()
                .any(|asset| asset.path == Path::new("agents/review-kit__reviewer.md"))
        );

        crate::extensions::enable_installed(&workspace.join(".picogent/extensions"), "review-kit")
            .unwrap();
        let snapshot = ConfigWalk::client_snapshot(&identity, &workspace).unwrap();
        let agent = snapshot
            .assets
            .iter()
            .find(|asset| asset.path == Path::new("agents/review-kit__reviewer.md"))
            .expect("workspace extension agent should be active");
        assert_eq!(agent.contents, "Workspace bundle agent.");

        crate::extensions::disable_installed(&workspace.join(".picogent/extensions"), "review-kit")
            .unwrap();
        let snapshot = ConfigWalk::client_snapshot(&identity, &workspace).unwrap();
        assert!(
            !snapshot
                .assets
                .iter()
                .any(|asset| asset.path == Path::new("agents/review-kit__reviewer.md"))
        );
    }

    #[test]
    fn extension_name_collisions_are_reported_before_snapshot_activation() {
        let root = tempfile::tempdir().unwrap();
        let config_dir = root.path().join("config");
        let data_dir = root.path().join("data");
        let workspace = root.path().join("workspace");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();
        let identity = neurust::identity::Identity::new(
            "picogent",
            env!("CARGO_PKG_VERSION"),
            neurust::identity::Paths {
                home: root.path().to_path_buf(),
                config_dir,
                data_dir: data_dir.clone(),
                state_dir: root.path().join("state"),
                cache_dir: root.path().join("cache"),
                database: data_dir.join("picogent.db"),
            },
        );
        let store = data_dir.join("extensions");
        for (id, member) in [("review", "agents/a__b.md"), ("review__a", "agents/b.md")] {
            let source = root.path().join(format!("source-{id}"));
            let member_path = source.join(member);
            std::fs::create_dir_all(member_path.parent().unwrap()).unwrap();
            std::fs::write(
                source.join(crate::extensions::MANIFEST_FILE),
                format!(
                    "id = '{id}'\nversion = '1'\ndescription = 'Review helper'\nagents = ['{member}']\n"
                ),
            )
            .unwrap();
            std::fs::write(&member_path, "Review carefully.").unwrap();
            crate::extensions::install_local(&source, &store).unwrap();
            crate::extensions::enable_installed(&store, id).unwrap();
        }

        let error = ConfigWalk::client_snapshot(&identity, &workspace).unwrap_err();
        assert!(error.contains("duplicate user config asset path"), "{error}");
        assert!(error.contains("review__a__b.md"), "{error}");
    }

    #[test]
    fn extension_skill_metadata_names_keep_the_bundle_prefix_in_toml_and_yaml() {
        let cases = [
            (
                "+++\nname = 'reviewer'\ndescription = 'Review code'\n+++\n\nUse the review process.",
                "review-kit__reviewer",
                "Use the review process.",
            ),
            (
                "---\nname: reviewer\ndescription: Review code\nlicense: MIT\n---\n\nUse the review process.",
                "review-kit__reviewer",
                "Use the review process.",
            ),
        ];

        for (source, expected_name, expected_body) in cases {
            let namespaced = namespace_skill_name(source, "review-kit").unwrap();
            let parsed = neurust::config::markdown::parse_skill(&namespaced);
            let metadata: neurust::skill::SkillMeta = parsed.data.deserialize().unwrap();
            assert_eq!(metadata.name.as_deref(), Some(expected_name));
            assert_eq!(parsed.body.trim(), expected_body);
            assert_eq!(namespace_skill_name(&namespaced, "review-kit").unwrap(), namespaced);
            if namespaced.starts_with("---") {
                let values: serde_json::Value = parsed.data.deserialize().unwrap();
                assert_eq!(values["license"], "MIT");
            }
        }
    }

    #[test]
    fn direct_daemon_config_materializes_enabled_user_extensions() {
        let root = tempfile::tempdir().unwrap();
        let config_dir = root.path().join("config");
        let data_dir = root.path().join("data");
        let workspace = root.path().join("workspace");
        let system_dir = root.path().join("system");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();
        let identity = neurust::identity::Identity::new(
            "picogent",
            env!("CARGO_PKG_VERSION"),
            neurust::identity::Paths {
                home: root.path().to_path_buf(),
                config_dir,
                data_dir: data_dir.clone(),
                state_dir: root.path().join("state"),
                cache_dir: root.path().join("cache"),
                database: data_dir.join("picogent.db"),
            },
        );
        let source = root.path().join("bundle");
        std::fs::create_dir_all(source.join("agents")).unwrap();
        std::fs::create_dir_all(source.join("skills/reviewer")).unwrap();
        std::fs::create_dir_all(source.join("commands")).unwrap();
        std::fs::write(
            source.join(crate::extensions::MANIFEST_FILE),
            "id = 'review-kit'\nversion = '1'\ndescription = 'Review helpers'\nagents = ['agents/reviewer.md']\nskills = ['skills/reviewer/SKILL.md']\ncommands = ['commands/inspect.md']\ncommand_tools = ['command_tools/notify.toml']\n[[hooks]]\nevent = 'turn_completed'\ntool = 'notify'\n",
        )
        .unwrap();
        std::fs::write(source.join("agents/reviewer.md"), "Review from the enabled bundle.")
            .unwrap();
        std::fs::write(
            source.join("skills/reviewer/SKILL.md"),
            "+++\nname = 'reviewer'\ndescription = 'Review changes'\n+++\n\nUse the bundle review workflow.",
        )
        .unwrap();
        std::fs::write(
            source.join("commands/inspect.md"),
            "+++\ndescription = 'Inspect the current changes'\n+++\n\nReview the current diff.",
        )
        .unwrap();
        std::fs::create_dir_all(source.join("command_tools")).unwrap();
        std::fs::write(
            source.join("command_tools/notify.toml"),
            "id = 'notify'\ndescription = 'Notify about a completed turn'\nexecutable = '/bin/true'\ninput_schema = { type = 'object' }\n",
        )
        .unwrap();
        let store = data_dir.join("extensions");
        crate::extensions::install_local(&source, &store).unwrap();
        crate::extensions::enable_installed(&store, "review-kit").unwrap();
        let config: neurust::config::Config = toml::from_str("").unwrap();

        let walk = ConfigWalk::from_config_with_extensions_and_system_dir(
            &config,
            &identity,
            &workspace,
            &system_dir,
        )
        .unwrap();

        let asset_dir = walk
            .structured
            .dirs
            .iter()
            .find(|directory| {
                directory.components().any(|component| {
                    matches!(component, std::path::Component::Normal(name) if name == "workspace-config-assets")
                })
            })
            .expect("enabled extension assets should be a runtime config root");
        assert_eq!(
            std::fs::read_to_string(asset_dir.join("agents/review-kit__reviewer.md")).unwrap(),
            "Review from the enabled bundle."
        );
        assert!(asset_dir.join("skills/review-kit__reviewer/SKILL.md").is_file());
        let skills = neurust::session::discover_skills_with_roots(
            &workspace,
            &workspace,
            &identity,
            std::slice::from_ref(asset_dir),
        );
        assert!(skills.iter().any(|skill| skill.name == "review-kit__reviewer"));
        let commands = neurust::command::load(asset_dir, &identity);
        assert!(commands.iter().any(|command| command.name == "review-kit/inspect"));
        let agents = neurust::agent::load(&walk.structured);
        assert!(agents.iter().any(|agent| agent.id == "review-kit__reviewer"));
        let hook: crate::extensions::HookBinding = toml::from_str(
            &std::fs::read_to_string(asset_dir.join("hooks/review-kit__0.toml")).unwrap(),
        )
        .unwrap();
        assert_eq!(hook.tool, "command_review-kit-notify");
        assert_eq!(
            crate::extensions::load_hook_bindings(
                &walk.structured.dirs,
                &identity.paths().data_dir,
            )
            .unwrap(),
            vec![hook]
        );
        let command_tools = std::fs::read_dir(asset_dir.join("command_tools"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>();
        assert_eq!(command_tools.len(), 1);
        assert!(
            command_tools[0].file_name().unwrap().to_string_lossy().starts_with("review-kit__")
        );
    }

    #[test]
    fn direct_daemon_materializes_only_selected_extension_categories() {
        let root = tempfile::tempdir().unwrap();
        let data_dir = root.path().join("data");
        let workspace = root.path().join("workspace");
        let system_dir = root.path().join("system");
        std::fs::create_dir_all(&workspace).unwrap();
        let identity = neurust::identity::Identity::new(
            "picogent",
            env!("CARGO_PKG_VERSION"),
            neurust::identity::Paths {
                home: root.path().to_path_buf(),
                config_dir: root.path().join("config"),
                data_dir: data_dir.clone(),
                state_dir: root.path().join("state"),
                cache_dir: root.path().join("cache"),
                database: data_dir.join("picogent.db"),
            },
        );
        let source = root.path().join("bundle");
        std::fs::create_dir_all(source.join("agents")).unwrap();
        std::fs::create_dir_all(source.join("skills/reviewer")).unwrap();
        std::fs::write(
            source.join(crate::extensions::MANIFEST_FILE),
            "id = 'review-kit'\nversion = '1'\ndescription = 'Review helpers'\nagents = ['agents/reviewer.md']\nskills = ['skills/reviewer/SKILL.md']\n",
        )
        .unwrap();
        std::fs::write(source.join("agents/reviewer.md"), "review agent").unwrap();
        std::fs::write(
            source.join("skills/reviewer/SKILL.md"),
            "+++\nname = 'reviewer'\ndescription = 'Review'\n+++\n\nReview skill.",
        )
        .unwrap();
        let store = data_dir.join("extensions");
        crate::extensions::install_local(&source, &store).unwrap();
        crate::extensions::set_installed_resource_enabled(
            &store,
            "review-kit",
            crate::extensions::ExtensionResourceKind::Skills,
            true,
        )
        .unwrap();
        let config: neurust::config::Config = toml::from_str("").unwrap();

        let walk = ConfigWalk::from_config_with_extensions_and_system_dir(
            &config,
            &identity,
            &workspace,
            &system_dir,
        )
        .unwrap();
        let asset_dir = walk
            .structured
            .dirs
            .iter()
            .find(|directory| {
                directory.components().any(|component| {
                    matches!(component, std::path::Component::Normal(name) if name == "workspace-config-assets")
                })
            })
            .expect("selected extension assets should be materialized");
        assert!(asset_dir.join("skills/review-kit__reviewer/SKILL.md").is_file());
        assert!(!asset_dir.join("agents/review-kit__reviewer.md").exists());
    }

    #[test]
    fn configured_project_instruction_assets_stop_at_the_session_workspace() {
        let root = tempfile::tempdir().unwrap();
        let repository = root.path().join("repository");
        let workspace = repository.join("sessions/workspace");
        let system = root.path().join("system-config");
        let user = root.path().join("user-config");
        let identity = neurust::identity::Identity::new(
            "picogent",
            env!("CARGO_PKG_VERSION"),
            neurust::identity::Paths {
                home: root.path().to_path_buf(),
                config_dir: user.clone(),
                data_dir: root.path().join("data"),
                state_dir: root.path().join("state"),
                cache_dir: root.path().join("cache"),
                database: root.path().join("data/picogent.db"),
            },
        );
        let repository_assets = repository.join(identity.project_dir());
        let workspace_assets = workspace.join(identity.project_dir());
        for directory in [&repository_assets, &workspace_assets, &system, &user] {
            std::fs::create_dir_all(directory).unwrap();
        }
        std::fs::create_dir_all(repository.join(".git")).unwrap();
        std::fs::write(repository_assets.join("outside.md"), "outside the session").unwrap();
        std::fs::write(workspace_assets.join("inside.md"), "inside the session").unwrap();

        let dirs = runtime_config_dirs(&identity, &workspace, &user);
        let mut config = neurust::config::Config {
            instructions: vec![
                repository_assets.join("outside.md").to_string_lossy().into_owned(),
                "inside.md".into(),
            ],
            dirs,
            ..neurust::config::Config::default()
        };

        let instructions = neurust::instructions::from_config(&config);

        assert_eq!(instructions.len(), 1);
        assert_eq!(instructions[0].content, "inside the session");
        assert!(instructions[0].path.starts_with(workspace_assets.canonicalize().unwrap()));
        config.dirs.push(repository_assets);
        assert_eq!(neurust::instructions::from_config(&config).len(), 2);
    }

    #[test]
    fn client_config_asset_validation_rejects_traversal_and_oversized_assets() {
        let traversal =
            ConfigSnapshotAsset { path: PathBuf::from("../outside.md"), contents: String::new() };
        assert!(
            checked_config_snapshot(ConfigSnapshot {
                tree: Value::Object(Map::new()),
                layers: vec![],
                assets: vec![traversal],
                credential_backend: crate::credential_store::Backend::Config,
            })
            .is_err()
        );

        let oversized = ConfigSnapshotAsset {
            path: PathBuf::from("agents/large.md"),
            contents: "x".repeat(MAX_CONFIG_ASSET_BYTES + 1),
        };
        assert!(
            checked_config_snapshot(ConfigSnapshot {
                tree: Value::Object(Map::new()),
                layers: vec![],
                assets: vec![oversized],
                credential_backend: crate::credential_store::Backend::Config,
            })
            .is_err()
        );
    }

    #[test]
    fn provider_update_preserves_existing_secrets_and_unrelated_fields() {
        let existing = json!({
            "api_key": "existing-key",
            "headers": {
                "Authorization": "Bearer existing-token",
                "X-API-Key": "custom-existing-key"
            }
        })
        .as_object()
        .unwrap()
        .clone();
        let updated = json!({ "name": "Example", "headers": {"X-Tenant": "tenant-a"} });

        let merged = merge_provider_update(existing, updated.as_object());

        assert_eq!(merged.get("api_key").and_then(Value::as_str), Some("existing-key"));
        assert_eq!(merged["headers"]["Authorization"].as_str(), Some("Bearer existing-token"));
        assert_eq!(merged["headers"]["X-API-Key"].as_str(), Some("custom-existing-key"));
        assert_eq!(merged["headers"]["X-Tenant"].as_str(), Some("tenant-a"));
        assert!(merged.get("options").is_none());
    }

    #[test]
    fn migration_keeps_secret_source_markers_after_verified_removal() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("picogent.toml");
        let contents = "[provider.example]\napi_key = 'old-key'\n\n[provider.example.headers]\n'X-API-Key' = 'old-header'";
        std::fs::write(&path, contents).unwrap();
        let values = parse_toml_config(contents).unwrap();
        let walk_config = values.clone();
        let mut walk = ConfigWalk {
            layers: vec![ConfigLayer {
                area: ConfigArea::Global,
                path: path.clone(),
                values,
                contents: contents.into(),
            }],
            tree: walk_config,
            values: BTreeMap::new(),
            structured: neurust::config::Config::default(),
            effective_security_policy: crate::security_policy::SystemSecurityPolicy::default(),
            credential_backend: crate::credential_store::Backend::Config,
            global_dir: root.path().to_path_buf(),
            project_dir: root.path().to_path_buf(),
        };

        let secrets = walk.provider_secrets();
        assert_eq!(secrets.len(), 2);
        assert_eq!(walk.provider_secret_source("example", "api_key"), Some(path.as_path()));
        for (scope, provider, field, _) in secrets {
            walk.remove_provider_secret_at(&scope, &provider, &field).unwrap();
        }

        let updated = std::fs::read_to_string(&path).unwrap();
        assert!(!updated.contains("old-key"));
        assert!(!updated.contains("old-header"));
        assert_eq!(walk.provider_secret_source("example", "api_key"), Some(path.as_path()));
        assert_eq!(
            walk.provider_secret_source("example", "header:x-api-key"),
            Some(path.as_path())
        );
        assert!(walk.provider_secrets().is_empty());
        let snapshot = walk.redacted_snapshot();
        let identity = crate::identity::identity();
        let restored = ConfigWalk::from_snapshot(snapshot, &identity, root.path()).unwrap();
        assert_eq!(
            restored.provider_secret_source("example", "header:x-api-key"),
            Some(path.as_path())
        );
        assert!(
            restored.structured.document["provider"]["example"]
                .get("_picogentSecretPresence")
                .is_some()
        );
    }

    #[test]
    fn snapshot_from_daemon_does_not_reopen_source_files() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let missing = workspace.join("does-not-exist.toml");
        let snapshot = ConfigSnapshot {
            tree: json!({"model": "example/model"}),
            layers: vec![ConfigSnapshotLayer {
                area: ConfigArea::Project,
                path: missing.clone(),
                values: json!({"model": "example/model"}),
            }],
            assets: vec![],
            credential_backend: crate::credential_store::Backend::Config,
        };
        let identity = crate::identity::identity();

        let walk = ConfigWalk::from_snapshot(snapshot, &identity, &workspace).unwrap();

        assert!(!missing.exists());
        assert_eq!(walk.structured.model.as_deref(), Some("example/model"));
        assert!(walk.layers[0].contents.is_empty());
    }

    #[test]
    fn invalid_snapshot_types_do_not_echo_source_values() {
        const SECRET: &str = "snapshot-secret-sentinel";
        let root = tempfile::tempdir().unwrap();
        let tree = json!({
            "provider": {
                "example": {
                    "timeout_ms": SECRET
                }
            }
        });
        let snapshot = ConfigSnapshot {
            tree: tree.clone(),
            layers: vec![ConfigSnapshotLayer {
                area: ConfigArea::Project,
                path: root.path().join("picogent.toml"),
                values: tree,
            }],
            assets: vec![],
            credential_backend: crate::credential_store::Backend::Config,
        };

        let error = ConfigWalk::from_snapshot(snapshot, &crate::identity::identity(), root.path())
            .expect_err("string timeout must not deserialize as an integer");

        assert!(error.contains("schema"), "{error}");
        assert!(!error.contains(SECRET), "diagnostic exposed snapshot value: {error}");
    }

    #[test]
    fn system_config_layer_cannot_be_edited_by_a_client() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("picogent.toml");
        let contents = "model = 'admin/model'";
        std::fs::write(&path, contents).unwrap();
        let values = parse_toml_config(contents).unwrap();
        let mut walk = ConfigWalk {
            layers: vec![ConfigLayer {
                area: ConfigArea::System,
                path: path.clone(),
                values: values.clone(),
                contents: contents.into(),
            }],
            tree: values,
            values: BTreeMap::new(),
            structured: neurust::config::Config::default(),
            effective_security_policy: crate::security_policy::SystemSecurityPolicy::default(),
            credential_backend: crate::credential_store::Backend::Config,
            global_dir: root.path().join("user"),
            project_dir: root.path().join("project"),
        };

        let error = walk.set(ConfigArea::System, "model", json!("user/model")).unwrap_err();

        assert!(error.to_string().contains("system configuration is read-only"));
        assert_eq!(std::fs::read_to_string(path).unwrap(), contents);
    }

    #[test]
    fn system_config_rejects_provider_secrets() {
        let config: TomlValue = toml::from_str(
            "[provider.example]\napi_key = 'per-user-secret'\n[provider.example.headers]\nAuthorization = 'Bearer token'",
        )
        .unwrap();
        let shared: TomlValue = toml::from_str("[provider.example]\nname = 'Shared'").unwrap();

        assert!(contains_provider_secret(&config));
        assert!(!contains_provider_secret(&shared));
    }

    #[test]
    fn user_security_policy_can_narrow_but_not_widen_system_policy() {
        let layers = vec![
            ConfigLayer {
                area: ConfigArea::System,
                path: crate::paths::system_config_dir().join("picogent.toml"),
                values: toml_config_value(&json!({
                    "security": {
                        "allowed_tools": ["read", "shell"],
                        "max_memory_bytes": 1073741824,
                        "max_process_count": 8
                    }
                }))
                .unwrap(),
                contents: String::new(),
            },
            ConfigLayer {
                area: ConfigArea::Global,
                path: PathBuf::from("/home/user/.config/picogent/picogent.toml"),
                values: toml_config_value(&json!({
                    "extensions": {
                        "picogent": {
                            "security": {
                                "allowed_tools": ["read"],
                                "max_memory_bytes": 536870912,
                                "max_process_count": 4,
                                "minimum_sandbox": "strong"
                            }
                        }
                    }
                }))
                .unwrap(),
                contents: String::new(),
            },
        ];

        let policy = effective_security_policy(&layers).unwrap();

        assert!(policy.allows_tool("read"));
        assert!(!policy.allows_tool("shell"));
        assert_eq!(policy.resource_limits(2_147_483_648, 16), (536_870_912, 4));
        assert_eq!(policy.minimum_sandbox, crate::security_policy::MinimumSandbox::Strong);
    }
}
