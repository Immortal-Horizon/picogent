//! Ordered config layers and the live, in-memory key/value view.
//!
//! `neurust::config::Config::load` remains the authority for discovering files
//! and their precedence. This module turns its ordered source list into an
//! explicit walk, retaining each layer and the merged operational document.

use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigArea {
    Global,
    Project,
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
    global_dir: PathBuf,
    project_dir: PathBuf,
}

impl ConfigWalk {
    pub fn from_config(
        config: &neurust::config::Config,
        identity: &neurust::Identity,
        cwd: &Path,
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
            let is_global = path.parent() == Some(global_dir.as_path())
                && identity.config_files().iter().any(|name| {
                    path.file_name().and_then(|file| file.to_str()) == Some(name.as_str())
                });
            let area = if is_global { ConfigArea::Global } else { ConfigArea::Project };
            neurust::config::merge_into(&mut tree, values.clone());
            layers.push(ConfigLayer { area, path: path.clone(), values, contents: text });
        }
        let tree = Value::Object(tree);
        if tree != config.document {
            return Err("config walk does not match the runtime's merged config document".into());
        }
        let mut values = BTreeMap::new();
        flatten("", &tree, &mut values);
        Ok(Self { layers, tree, values, structured: config.clone(), global_dir, project_dir })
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
            .unwrap_or_else(|| {
                let dir = match area {
                    ConfigArea::Global => &self.global_dir,
                    ConfigArea::Project => &self.project_dir,
                };
                dir.join("picogent.json")
            })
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

    /// Remove one key from the selected JSONC layer without serializing the
    /// rest of the document.
    pub fn remove(&mut self, area: ConfigArea, key: &str) -> Result<(), ConfigEditError> {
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
