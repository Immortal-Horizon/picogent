//! Ordered config layers and the live, in-memory key/value view.
//!
//! `neurust::config::Config::load` remains the authority for discovering files
//! and their precedence. This module turns its ordered source list into an
//! explicit walk, retaining each layer and the merged operational document.

use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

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
    pub values: Value,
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
    MissingFile(PendingConfigEdit),
    Other(String),
}

fn ensure_writable_area(area: ConfigArea) -> Result<(), ConfigEditError> {
    if area == ConfigArea::System {
        Err(ConfigEditError::Other("system configuration is read-only for this client".into()))
    } else {
        Ok(())
    }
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
    pub tree: Value,
    /// Flattened leaf keys for editors and lookup without losing the tree shape.
    pub values: BTreeMap<String, Value>,
    /// Typed projection of `tree` for code that consumes structured settings.
    pub structured: neurust::config::Config,
    /// Administrator policy parsed only from system-owned config layers.
    pub system_security_policy: crate::security_policy::SystemSecurityPolicy,
    /// Credential storage selected by the client for this workspace snapshot.
    pub credential_backend: crate::credential_store::Backend,
    global_dir: PathBuf,
    project_dir: PathBuf,
}

impl ConfigWalk {
    /// Produces a presentation snapshot with provider credentials removed.
    /// The snapshot intentionally omits source text so client processes do not
    /// receive comments or secret-bearing config bytes.
    #[must_use]
    pub fn redacted_snapshot(&self) -> ConfigSnapshot {
        ConfigSnapshot {
            tree: redact_provider_secrets(&self.tree),
            layers: self
                .layers
                .iter()
                .map(|layer| ConfigSnapshotLayer {
                    area: layer.area,
                    path: layer.path.clone(),
                    values: redact_provider_secrets(&layer.values),
                })
                .collect(),
            assets: Vec::new(),
            credential_backend: self.credential_backend,
        }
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
            .map(|layer| ConfigLayer {
                area: layer.area,
                path: layer.path,
                contents: String::new(),
                values: layer.values,
            })
            .collect::<Vec<_>>();
        let mut values = BTreeMap::new();
        flatten("", &snapshot.tree, &mut values);
        let mut structured: neurust::config::Config =
            serde_json::from_value(snapshot.tree.clone()).map_err(|error| error.to_string())?;
        structured.document = snapshot.tree.clone();
        structured.sources = layers.iter().map(|layer| layer.path.clone()).collect();
        let system_security_policy = system_security_policy(&layers)?;
        Ok(Self {
            layers,
            tree: snapshot.tree,
            values,
            structured,
            system_security_policy,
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
            if !expected || contains_provider_secret(&layer.values) {
                return Err("daemon returned an invalid system config layer".into());
            }
        }
        let mut layers = system_layers
            .into_iter()
            .map(|layer| ConfigLayer {
                area: layer.area,
                path: layer.path,
                contents: String::new(),
                values: layer.values,
            })
            .collect::<Vec<_>>();
        layers.extend(self.layers.iter().filter(|layer| layer.area != ConfigArea::System).cloned());
        let mut merged = Map::new();
        for layer in &layers {
            neurust::config::merge_into(&mut merged, layer.values.clone());
        }
        let tree = Value::Object(merged);
        let dirs = self.structured.dirs.clone();
        let mut structured: neurust::config::Config =
            serde_json::from_value(tree.clone()).map_err(|error| error.to_string())?;
        structured.document = tree.clone();
        structured.sources = layers.iter().map(|layer| layer.path.clone()).collect();
        structured.dirs = dirs;
        self.system_security_policy = system_security_policy(&layers)?;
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
        snapshot.assets = collect_client_config_assets(identity, &walk.tree)?;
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
        let snapshot = checked_config_snapshot(snapshot)?;
        if snapshot.layers.iter().any(|layer| layer.area == ConfigArea::System) {
            return Err("client config snapshot must not contain a system layer".into());
        }
        validate_client_snapshot_paths(&snapshot.layers, identity, cwd)?;
        validate_client_snapshot_assets(
            &snapshot.assets,
            &snapshot.tree,
            &identity.paths().config_dir,
        )?;
        let mut merged = Map::new();
        for layer in &snapshot.layers {
            let values = layer.values.as_object().ok_or_else(|| {
                format!("config layer {} must be an object", layer.path.display())
            })?;
            neurust::config::merge_into(&mut merged, Value::Object(values.clone()));
        }
        if Value::Object(merged) != snapshot.tree {
            return Err("client config snapshot tree does not match its ordered layers".into());
        }
        let mut layers = Vec::new();
        if let Some(system) = load_system_config_layer(identity)? {
            layers.push(ConfigSnapshotLayer {
                area: ConfigArea::System,
                path: system.path,
                values: system.values,
            });
        }
        layers.extend(snapshot.layers);
        let mut merged = Map::new();
        for layer in &layers {
            let values = layer.values.as_object().ok_or_else(|| {
                format!("config layer {} must be an object", layer.path.display())
            })?;
            neurust::config::merge_into(&mut merged, Value::Object(values.clone()));
        }
        let asset_dir = materialize_client_config_assets(identity, cwd, &snapshot.assets)?;
        let mut walk = Self::from_snapshot(
            checked_config_snapshot(ConfigSnapshot {
                tree: Value::Object(merged),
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
        let mut tree = Map::new();
        for path in &config.sources {
            let text = fs::read_to_string(path)
                .map_err(|e| format!("cannot read config {}: {e}", path.display()))?;
            let values: Value = neurust::jsonc::from_str(&text)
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
        let tree = Value::Object(tree);
        if tree != config.document {
            return Err("config walk does not match the runtime's merged config document".into());
        }
        let system_security_policy = system_security_policy(&layers)?;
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
            system_security_policy,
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

    pub fn target_for(&self, area: ConfigArea) -> PathBuf {
        self.layers
            .iter()
            .rev()
            .find(|layer| layer.area == area)
            .map(|l| l.path.clone())
            .unwrap_or_else(|| match area {
                ConfigArea::System => crate::paths::system_config_dir().join("picogent.json"),
                ConfigArea::Global => self.global_dir.join("picogent.json"),
                ConfigArea::Project => self.project_dir.join("picogent.json"),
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
            .and_then(Value::as_object)
            .cloned()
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
                provider.insert("apiKey".into(), Value::String(value.into()));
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
                for alias in ["apiKey", "api_key", "key", "token"] {
                    provider.remove(alias);
                }
                if let Some(options) = provider.get_mut("options").and_then(Value::as_object_mut) {
                    for alias in ["apiKey", "api_key", "key", "token"] {
                        options.remove(alias);
                    }
                }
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
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default()
    }

    pub fn provider_secrets(&self) -> Vec<(PathBuf, String, String, String)> {
        let mut secrets = Vec::new();
        for layer in &self.layers {
            let Some(providers) = layer.values.get("provider").and_then(Value::as_object) else {
                continue;
            };
            for (provider_id, provider) in providers {
                let Some(provider) = provider.as_object() else { continue };
                let api_key = ["apiKey", "api_key", "key", "token"]
                    .iter()
                    .find_map(|name| {
                        provider.get(*name).and_then(Value::as_str).filter(|v| !v.is_empty())
                    })
                    .or_else(|| {
                        provider.get("options").and_then(Value::as_object).and_then(|options| {
                            ["apiKey", "api_key", "key", "token"].iter().find_map(|name| {
                                options.get(*name).and_then(Value::as_str).filter(|v| !v.is_empty())
                            })
                        })
                    });
                if let Some(value) = api_key {
                    secrets.push((
                        layer.path.clone(),
                        provider_id.clone(),
                        "api_key".into(),
                        value.into(),
                    ));
                }
                if let Some(headers) = provider.get("headers").and_then(Value::as_object) {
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
            let provider = layer.values.get("provider")?.get(provider_id)?.as_object()?;
            let present = match field {
                "api_key" => {
                    ["apiKey", "api_key", "key", "token"]
                        .iter()
                        .any(|name| provider.contains_key(*name))
                        || provider.get("options").and_then(Value::as_object).is_some_and(
                            |options| {
                                ["apiKey", "api_key", "key", "token"]
                                    .iter()
                                    .any(|name| options.contains_key(*name))
                            },
                        )
                }
                header if header.starts_with("header:") => {
                    provider.get("headers").and_then(Value::as_object).is_some_and(|headers| {
                        headers.keys().any(|name| name.eq_ignore_ascii_case(&header[7..]))
                    }) || provider["_picogentSecretPresence"]["headers"].as_array().is_some_and(
                        |headers| {
                            headers.iter().any(|name| {
                                name.as_str()
                                    .is_some_and(|name| name.eq_ignore_ascii_case(&header[7..]))
                            })
                        },
                    )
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
        let original = fs::read_to_string(path).map_err(|error| {
            ConfigEditError::Other(format!("cannot read {}: {error}", path.display()))
        })?;
        let mut provider = layer
            .values
            .get("provider")
            .and_then(|providers| providers.get(provider_id))
            .and_then(Value::as_object)
            .cloned()
            .ok_or_else(|| {
                ConfigEditError::Other(format!("provider `{provider_id}` disappeared"))
            })?;
        match field {
            "api_key" => {
                provider.insert("apiKey".into(), Value::String(String::new()));
                for alias in ["apiKey", "api_key", "key", "token"] {
                    if alias != "apiKey" {
                        provider.remove(alias);
                    }
                }
                if let Some(options) = provider.get_mut("options").and_then(Value::as_object_mut) {
                    for alias in ["apiKey", "api_key", "key", "token"] {
                        options.remove(alias);
                    }
                }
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

    /// Persist one setting while retaining comments, formatting, and all other
    /// bytes in the selected JSONC document. The live KV tree changes only once
    /// the disk edit succeeds.
    pub fn set(
        &mut self,
        area: ConfigArea,
        key: &str,
        value: Value,
    ) -> Result<(), ConfigEditError> {
        ensure_writable_area(area)?;
        let path = self.target_for(area);
        let cached = self.layers.iter().find(|layer| layer.path == path);
        let original = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && cached.is_some() => {
                return Err(ConfigEditError::MissingFile(PendingConfigEdit {
                    area,
                    path,
                    key: key.into(),
                    value: Some(value),
                }));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => "{}\n".to_string(),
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
        let original = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && cached.is_some() => {
                let (key, value) = &updates[0];
                return Err(ConfigEditError::MissingFile(PendingConfigEdit {
                    area,
                    path,
                    key: key.clone(),
                    value: Some(value.clone()),
                }));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => "{}\n".to_string(),
            Err(error) => {
                return Err(ConfigEditError::Other(format!(
                    "cannot read {}: {error}",
                    path.display()
                )));
            }
        };
        let updated = updates
            .iter()
            .try_fold(original, |contents, (key, value)| patch_jsonc(&contents, key, value))
            .map_err(ConfigEditError::Other)?;
        self.apply_document(area, &path, updated).map_err(ConfigEditError::Other)
    }

    /// Remove one key from the selected JSONC layer without serializing the
    /// rest of the document.
    pub fn remove(&mut self, area: ConfigArea, key: &str) -> Result<(), ConfigEditError> {
        ensure_writable_area(area)?;
        let path = self.target_for(area);
        let cached = self.layers.iter().find(|layer| layer.path == path);
        let original = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && cached.is_some() => {
                return Err(ConfigEditError::MissingFile(PendingConfigEdit {
                    area,
                    path,
                    key: key.into(),
                    value: None,
                }));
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
        let updated = patch_jsonc_remove(&original, key).map_err(ConfigEditError::Other)?;
        self.apply_document(area, &path, updated).map_err(ConfigEditError::Other)
    }

    /// Reapplies an edit after the user approves restoring a vanished layer.
    /// If another process recreated the file while the dialog was open, its
    /// current contents win and receive only the requested key change.
    pub fn restore_and_set(&mut self, edit: &PendingConfigEdit) -> Result<(), String> {
        ensure_writable_area(edit.area).map_err(|error| error.to_string())?;
        let original = match fs::read_to_string(&edit.path) {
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
                let updated = patch_jsonc_remove(&original, &edit.key)?;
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
        let updated = patch_jsonc(original, key, &value)?;
        self.apply_document(area, path, updated)
    }

    fn apply_document(
        &mut self,
        area: ConfigArea,
        path: &Path,
        updated: String,
    ) -> Result<(), String> {
        ensure_writable_area(area).map_err(|error| error.to_string())?;
        let layer_values: Value = neurust::jsonc::from_str(&updated)
            .map_err(|e| format!("config patch is invalid: {e}"))?;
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
        let mut merged = Map::new();
        for layer in &layers {
            neurust::config::merge_into(&mut merged, layer.values.clone());
        }
        let tree = Value::Object(merged);
        let mut structured: neurust::config::Config = serde_json::from_value(tree.clone())
            .map_err(|e| format!("updated config is invalid: {e}"))?;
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
        let contents = fs::read_to_string(&path).map_err(|error| {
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
        || path.extension().is_none_or(|extension| extension != "md")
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
    let version = hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect::<String>();
    let workspace_hash = sha2::Sha256::digest(workspace.to_string_lossy().as_bytes())
        .iter()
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
        if !is_agent_asset && !is_instruction_asset {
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

fn load_system_config_layer(identity: &neurust::Identity) -> Result<Option<ConfigLayer>, String> {
    let directory = crate::paths::system_config_dir();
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
        validate_system_config_source(&path, &directory)?;
        let contents = fs::read_to_string(&path)
            .map_err(|error| format!("cannot read system config {}: {error}", path.display()))?;
        let values: Value = neurust::jsonc::from_str(&contents)
            .map_err(|error| format!("cannot parse system config {}: {error}", path.display()))?;
        if !values.is_object() {
            return Err(format!("system config {} must be a JSON object", path.display()));
        }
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
    let options = provider.get("options").and_then(Value::as_object).cloned();

    if !["apiKey", "api_key", "key", "token"].iter().any(|key| provider.contains_key(*key))
        && let Some(secret) = options.as_ref().and_then(|options| {
            ["apiKey", "api_key", "key", "token"].iter().find_map(|key| options.get(*key).cloned())
        })
    {
        provider.insert("apiKey".into(), secret);
    }
    for alias in ["api_key", "key", "token"] {
        if !provider.contains_key("apiKey")
            && let Some(secret) = provider.get(alias).cloned()
        {
            provider.insert("apiKey".into(), secret);
        }
    }

    let mut headers =
        provider.get("headers").and_then(Value::as_object).cloned().unwrap_or_default();
    if let Some(legacy_headers) =
        options.as_ref().and_then(|options| options.get("headers")).and_then(Value::as_object)
    {
        headers.extend(legacy_headers.clone());
    }
    if let Some(updated_headers) =
        updated.and_then(|fields| fields.get("headers")).and_then(Value::as_object)
    {
        headers.extend(updated_headers.clone());
    }
    if !headers.is_empty() || provider.contains_key("headers") || options.is_some() {
        provider.insert("headers".into(), Value::Object(headers));
    }

    if let Some(updated) = updated {
        for (name, value) in updated {
            if name != "headers" {
                provider.insert(name.clone(), value.clone());
            }
        }
    }

    let remove_options =
        if let Some(options) = provider.get_mut("options").and_then(Value::as_object_mut) {
            for name in [
                "apiKey", "api_key", "key", "token", "baseURL", "base_url", "baseUrl", "endpoint",
                "headers",
            ] {
                options.remove(name);
            }
            options.is_empty()
        } else {
            false
        };
    if remove_options {
        provider.remove("options");
    }
    for alias in ["api_key", "key", "token"] {
        provider.remove(alias);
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

fn redact_provider_secrets(config: &Value) -> Value {
    let mut safe = config.clone();
    let Some(providers) = safe.get_mut("provider").and_then(Value::as_object_mut) else {
        return safe;
    };
    for provider in providers.values_mut() {
        let presence = provider_secret_presence(provider);
        redact_provider_value(provider);
        if let Some(provider) = provider.as_object_mut() {
            provider.insert("_picogentSecretPresence".into(), presence);
        }
    }
    safe
}

fn contains_provider_secret(config: &Value) -> bool {
    config.get("provider").and_then(Value::as_object).is_some_and(|providers| {
        providers.values().any(|provider| {
            provider_secret_presence(provider)
                .as_object()
                .is_some_and(|presence| presence.values().any(|value| value == true))
        })
    })
}

fn system_security_policy(
    layers: &[ConfigLayer],
) -> Result<crate::security_policy::SystemSecurityPolicy, String> {
    let mut system = Map::new();
    for layer in layers.iter().filter(|layer| layer.area == ConfigArea::System) {
        neurust::config::merge_into(&mut system, layer.values.clone());
    }
    crate::security_policy::SystemSecurityPolicy::from_config(&Value::Object(system))
}

fn provider_secret_presence(provider: &Value) -> Value {
    let key_configured =
        ["apiKey", "api_key", "key", "token"].iter().any(|name| {
            provider.get(*name).and_then(Value::as_str).is_some_and(|secret| !secret.is_empty())
        }) || provider.get("options").and_then(Value::as_object).is_some_and(|options| {
            ["apiKey", "api_key", "key", "token"].iter().any(|name| {
                options.get(*name).and_then(Value::as_str).is_some_and(|secret| !secret.is_empty())
            })
        });
    let headers = provider
        .get("headers")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|headers| headers.iter())
        .chain(
            provider
                .get("options")
                .and_then(|options| options.get("headers"))
                .and_then(Value::as_object)
                .into_iter()
                .flat_map(|headers| headers.iter()),
        );
    let mut authorization = false;
    let mut other_headers = false;
    let mut secret_headers = std::collections::BTreeSet::new();
    for (name, value) in headers {
        if is_secret_header(name) {
            secret_headers.insert(name.clone());
            if value.as_str().is_some_and(|secret| !secret.is_empty())
                && name.eq_ignore_ascii_case("authorization")
            {
                authorization = true;
            } else if value.as_str().is_some_and(|secret| !secret.is_empty()) {
                other_headers = true;
            }
        }
    }
    serde_json::json!({
        "apiKey": key_configured,
        "authorization": authorization,
        "otherHeaders": other_headers,
        "headers": secret_headers,
    })
}

fn redact_provider_value(value: &mut Value) {
    match value {
        Value::Object(object) => {
            object.retain(|name, _| !is_secret_field(name));
            for (name, value) in object.iter_mut() {
                if name.eq_ignore_ascii_case("headers")
                    && let Some(headers) = value.as_object_mut()
                {
                    headers.retain(|key, _| !is_secret_header(key));
                }
                redact_provider_value(value);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(redact_provider_value),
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn snapshot_redacts_provider_secrets_from_tree_and_each_layer() {
        let config = json!({
            "provider": {
                "example": {
                    "apiKey": "top-key",
                    "access_token": "access-token",
                    "clientSecret": "client-secret",
                    "password": "password",
                    "headers": {
                        "Authorization": "auth-value",
                        "X-Subscription-Key": "header-key",
                        "X-Tenant": "tenant-a"
                    },
                    "options": {
                        "token": "legacy-token",
                        "headers": {"Proxy-Authorization": "proxy-value"},
                        "model": "model-a"
                    }
                }
            }
        });
        let walk = ConfigWalk {
            layers: vec![ConfigLayer {
                area: ConfigArea::Project,
                path: PathBuf::from("config.json"),
                values: config.clone(),
                contents: "raw secret-bearing source".into(),
            }],
            tree: config.clone(),
            values: BTreeMap::new(),
            structured: neurust::config::Config::default(),
            system_security_policy: crate::security_policy::SystemSecurityPolicy::default(),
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
            "legacy-token",
            "proxy-value",
            "raw secret-bearing source",
        ] {
            assert!(!encoded.contains(secret), "snapshot leaked {secret}");
        }
        assert!(
            snapshot.tree["provider"]["example"]["_picogentSecretPresence"]["apiKey"]
                .as_bool()
                .unwrap()
        );
        assert_eq!(
            snapshot.tree["provider"]["example"]["_picogentSecretPresence"]["headers"],
            serde_json::json!(["Authorization", "Proxy-Authorization", "X-Subscription-Key"])
        );
        assert_eq!(snapshot.tree["provider"]["example"]["headers"]["X-Tenant"], "tenant-a");
        assert_eq!(snapshot.layers[0].values["provider"]["example"]["options"]["model"], "model-a");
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
            config_dir.join("picogent.json"),
            r#"{"model":"provider/global","provider":{"sample":{"apiKey":"user-secret"}}}"#,
        )
        .unwrap();
        crate::credential_store::set_backend(
            &config_dir,
            crate::credential_store::Backend::Keyring,
        )
        .unwrap();
        std::fs::write(
            project_config.join("picogent.json"),
            r#"{"smallModel":"provider/project"}"#,
        )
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

        assert_eq!(snapshot.credential_backend, crate::credential_store::Backend::Keyring);
        assert_eq!(snapshot.tree["model"], "provider/global");
        assert_eq!(snapshot.tree["smallModel"], "provider/project");
        assert!(snapshot.layers.iter().all(|layer| layer.area != ConfigArea::System));
        assert!(!encoded.contains("user-secret"));
        assert!(
            snapshot.tree["provider"]["sample"]["_picogentSecretPresence"]["apiKey"]
                .as_bool()
                .unwrap()
        );
    }

    #[test]
    fn ui_config_merges_daemon_system_values_without_losing_client_sources() {
        let root = tempfile::tempdir().unwrap();
        let config_dir = root.path().join("config");
        let workspace = root.path().join("workspace");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();
        let global_config = config_dir.join("picogent.json");
        let text = "{\"model\":\"provider/user\"}";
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
            tree: json!({"model":"provider/admin","smallModel":"provider/fast"}),
            layers: vec![ConfigSnapshotLayer {
                area: ConfigArea::System,
                path: system_path.clone(),
                values: json!({"model":"provider/admin","smallModel":"provider/fast"}),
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
            config_dir.join("picogent.json"),
            serde_json::to_vec(&serde_json::json!({
                "instructions": ["guidance/guide.md", absolute_instruction]
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            config_dir.join("agents/reviewer.md"),
            "---\nname: Reviewer\n---\nReview code.",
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
        let walk = ConfigWalk::from_client_snapshot(snapshot, &identity, &workspace).unwrap();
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
    fn provider_update_preserves_existing_secrets_and_unrelated_options() {
        let existing = json!({
            "api": "openai-compatible",
            "options": {
                "api_key": "existing-key",
                "headers": {
                    "Authorization": "Bearer existing-token",
                    "X-API-Key": "custom-existing-key"
                },
                "model": "custom-model"
            }
        })
        .as_object()
        .unwrap()
        .clone();
        let updated = json!({ "name": "Example", "headers": {"X-Tenant": "tenant-a"} });

        let merged = merge_provider_update(existing, updated.as_object());

        assert_eq!(merged.get("apiKey").and_then(Value::as_str), Some("existing-key"));
        assert_eq!(merged["headers"]["Authorization"].as_str(), Some("Bearer existing-token"));
        assert_eq!(merged["headers"]["X-API-Key"].as_str(), Some("custom-existing-key"));
        assert_eq!(merged["headers"]["X-Tenant"].as_str(), Some("tenant-a"));
        assert_eq!(merged["options"]["model"].as_str(), Some("custom-model"));
        assert!(merged["options"].get("api_key").is_none());
        assert!(merged["options"].get("headers").is_none());
    }

    #[test]
    fn migration_keeps_secret_source_markers_after_verified_removal() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("picogent.json");
        let contents =
            r#"{"provider":{"example":{"apiKey":"old-key","headers":{"X-API-Key":"old-header"}}}}"#;
        std::fs::write(&path, contents).unwrap();
        let values: Value = serde_json::from_str(contents).unwrap();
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
            system_security_policy: crate::security_policy::SystemSecurityPolicy::default(),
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
    }

    #[test]
    fn snapshot_from_daemon_does_not_reopen_source_files() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let missing = workspace.join("does-not-exist.json");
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
    fn system_config_layer_cannot_be_edited_by_a_client() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("picogent.json");
        let contents = r#"{"model":"admin/model"}"#;
        std::fs::write(&path, contents).unwrap();
        let values: Value = serde_json::from_str(contents).unwrap();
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
            system_security_policy: crate::security_policy::SystemSecurityPolicy::default(),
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
        let config = json!({
            "provider": {
                "example": {
                    "apiKey": "per-user-secret",
                    "headers": {"Authorization": "Bearer token"}
                }
            }
        });

        assert!(contains_provider_secret(&config));
        assert!(!contains_provider_secret(&json!({"provider":{"example":{"name":"Shared"}}})));
    }

    #[test]
    fn security_policy_is_read_from_system_layer_only() {
        let layers = vec![
            ConfigLayer {
                area: ConfigArea::System,
                path: PathBuf::from("/etc/picogent/picogent.json"),
                values: json!({"security":{"allowedTools":["read"]}}),
                contents: String::new(),
            },
            ConfigLayer {
                area: ConfigArea::Global,
                path: PathBuf::from("/home/user/.config/picogent/picogent.json"),
                values: json!({"security":{"allowedTools":["read", "shell"]}}),
                contents: String::new(),
            },
        ];

        let policy = system_security_policy(&layers).unwrap();

        assert!(policy.allows_tool("read"));
        assert!(!policy.allows_tool("shell"));
    }
}

fn flatten(prefix: &str, value: &Value, out: &mut BTreeMap<String, Value>) {
    match value {
        Value::Object(map) if !map.is_empty() => {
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
fn get_path<'a>(root: &'a Value, key: &str) -> Option<&'a Value> {
    key.split('.').try_fold(root, |v, part| v.get(part))
}
// JSONC-aware token ranges let us replace an existing value without parsing
// and serializing the surrounding document (which would erase comments).
#[derive(Clone)]
struct Token {
    kind: u8,
    start: usize,
    end: usize,
    text: String,
}
fn tokens(s: &str) -> Result<Vec<Token>, String> {
    let b = s.as_bytes();
    let mut i = if b.starts_with(&[0xEF, 0xBB, 0xBF]) { 3 } else { 0 };
    let mut out = Vec::new();
    while i < b.len() {
        if b[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b[i] == b'/' && b.get(i + 1) == Some(&b'/') {
            i += 2;
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b[i] == b'/' && b.get(i + 1) == Some(&b'*') {
            i += 2;
            while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(b.len());
            continue;
        }
        let start = i;
        if b[i] == b'"' {
            i += 1;
            let mut escape = false;
            while i < b.len() {
                let c = b[i];
                i += 1;
                if escape {
                    escape = false;
                } else if c == b'\\' {
                    escape = true;
                } else if c == b'"' {
                    break;
                }
            }
            let raw = &s[start..i];
            let text = serde_json::from_str(raw).map_err(|e| e.to_string())?;
            out.push(Token { kind: b's', start, end: i, text });
            continue;
        }
        let kind = match b[i] {
            b'{' => 1,
            b'}' => 2,
            b'[' => 3,
            b']' => 4,
            b':' => 5,
            b',' => 6,
            _ => 7,
        };
        if kind <= 6 {
            i += 1;
            out.push(Token { kind, start, end: i, text: String::new() });
        } else {
            while i < b.len() && !b[i].is_ascii_whitespace() && !b"{}[]:,".contains(&b[i]) {
                i += 1;
            }
            out.push(Token { kind, start, end: i, text: s[start..i].into() });
        }
    }
    Ok(out)
}
fn patch_jsonc(source: &str, key: &str, value: &Value) -> Result<String, String> {
    let toks = tokens(source)?;
    let path: Vec<&str> = key.split('.').collect();
    if let Some((start, end)) = find_value(&toks, 0, toks.len(), &path) {
        let mut out = source.to_string();
        out.replace_range(start..end, &serde_json::to_string(value).map_err(|e| e.to_string())?);
        return Ok(out);
    }
    // Insert into the nearest existing parent object. If intermediate parents
    // are absent, insert that small object as one member of the current parent.
    let (depth, (open, close)) = (0..path.len())
        .rev()
        .find_map(|depth| {
            find_object(&toks, 0, toks.len(), &path[..depth]).map(|object| (depth, object))
        })
        .ok_or("config root must be an object")?;
    if toks.get(open).is_none_or(|t| t.kind != 1) {
        return Err("config root must be an object".into());
    }
    let indent = "  ";
    let prefix = if close > open + 1 && toks.get(close - 1).is_some_and(|token| token.kind != 6) {
        ",\n"
    } else {
        "\n"
    };
    let rendered = serde_json::to_string(value).map_err(|e| e.to_string())?;
    let mut member = rendered;
    for segment in path[depth + 1..].iter().rev() {
        member = format!(
            "{{\n{indent}  {}: {member}\n{indent}}}",
            serde_json::to_string(segment).unwrap()
        );
    }
    let entry =
        format!("{prefix}{indent}{}: {member}\n", serde_json::to_string(path[depth]).unwrap());
    let insertion = toks[close].start;
    let mut out = source.to_string();
    out.insert_str(insertion, &entry);
    Ok(out)
}

fn patch_jsonc_remove(source: &str, key: &str) -> Result<String, String> {
    let toks = tokens(source)?;
    let path: Vec<&str> = key.split('.').collect();
    let Some((open, close)) =
        find_object(&toks, 0, toks.len(), &path[..path.len().saturating_sub(1)])
    else {
        return Err(format!("{key} is not configured"));
    };
    let Some(name) = path.last() else { return Err("config key is empty".into()) };
    let mut index = open + 1;
    while index < close {
        if toks[index].kind != b's' || toks.get(index + 1).is_none_or(|token| token.kind != 5) {
            index += 1;
            continue;
        }
        let value_start = index + 2;
        let value_end_index = value_end(&toks, value_start, close)
            .ok_or_else(|| format!("cannot locate value for {key}"))?;
        if toks[index].text == *name {
            let key_start = toks[index].start;
            let value_end = toks[value_end_index].end;
            let mut removals = vec![(key_start, value_end)];
            if toks.get(value_end_index + 1).is_some_and(|token| token.kind == 6) {
                let comma = &toks[value_end_index + 1];
                removals.push((comma.start, comma.end));
            } else if index > open + 1 && toks[index - 1].kind == 6 {
                let comma = &toks[index - 1];
                removals.push((comma.start, comma.end));
            }
            let mut out = source.to_string();
            removals.sort_unstable_by_key(|removal| std::cmp::Reverse(removal.0));
            for (start, end) in removals {
                out.replace_range(start..end, "");
            }
            return Ok(out);
        }
        index = value_end_index + 1;
    }
    Err(format!("{key} is not configured"))
}

fn find_object(t: &[Token], start: usize, end: usize, path: &[&str]) -> Option<(usize, usize)> {
    if path.is_empty() {
        return Some((start, value_end(t, start, end)?));
    }
    if t.get(start)?.kind != 1 {
        return None;
    }
    let mut i = start + 1;
    while i < end && t[i].kind != 2 {
        if t[i].kind != b's' {
            i += 1;
            continue;
        }
        let name = t[i].text.as_str();
        let value = i + 2;
        if t.get(i + 1)?.kind != 5 {
            i += 1;
            continue;
        }
        if name == path[0] {
            if path.len() == 1 {
                let close = value_end(t, value, end)?;
                return Some((value, close));
            }
            return find_object(t, value, end, &path[1..]);
        }
        i = value_end(t, value, end)? + 1;
    }
    None
}
fn find_value(t: &[Token], start: usize, end: usize, path: &[&str]) -> Option<(usize, usize)> {
    if path.is_empty() || t.get(start)?.kind != 1 {
        return None;
    }
    let mut i = start + 1;
    while i < end && t[i].kind != 2 {
        if t[i].kind != b's' {
            i += 1;
            continue;
        }
        let name = t[i].text.as_str();
        let colon = i + 1;
        if t.get(colon)?.kind != 5 {
            i += 1;
            continue;
        }
        let value = colon + 1;
        if value >= end {
            return None;
        }
        if name == path[0] {
            if path.len() == 1 {
                let finish = value_end(t, value, end)?;
                return Some((t[value].start, t[finish].end));
            }
            return find_value(t, value, end, &path[1..]);
        }
        i = value_end(t, value, end)? + 1;
    }
    None
}
fn value_end(t: &[Token], at: usize, end: usize) -> Option<usize> {
    let kind = t.get(at)?.kind;
    if kind != 1 && kind != 3 {
        return Some(at);
    }
    let close = if kind == 1 { 2 } else { 4 };
    let mut depth = 0;
    for (i, token) in t.iter().enumerate().take(end).skip(at) {
        if token.kind == kind {
            depth += 1;
        } else if token.kind == close {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        }
    }
    None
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
