//! Local bundle manifest validation.
//!
//! Bundles are data files consumed by Picogent's existing agent, skill, command,
//! and tool loaders. This module validates the filesystem boundary before an
//! installer or runtime is allowed to read bundle members.

use serde::Deserialize;
use std::collections::HashSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

pub const MANIFEST_FILE: &str = "picogent-extension.toml";
const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
const MAX_MEMBERS: usize = 256;
const MAX_MEMBER_BYTES: u64 = 512 * 1024;
const MAX_TOTAL_BYTES: u64 = 8 * 1024 * 1024;
const RESOURCE_KINDS: [&str; 4] = ["agents", "skills", "commands", "command_tools"];

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ExtensionManifest {
    pub id: String,
    pub version: String,
    pub description: String,
    #[serde(default)]
    pub agents: Vec<PathBuf>,
    #[serde(default)]
    pub skills: Vec<PathBuf>,
    #[serde(default)]
    pub commands: Vec<PathBuf>,
    #[serde(default)]
    pub command_tools: Vec<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidatedBundle {
    pub root: PathBuf,
    pub manifest: ExtensionManifest,
    pub member_count: usize,
    pub total_bytes: u64,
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
    validate_id(&manifest.id)?;
    if manifest.version.is_empty() || manifest.version.len() > 64 || manifest.version.contains('\0')
    {
        return Err("extension version must contain 1–64 non-NUL bytes".to_owned());
    }
    if manifest.description.trim().is_empty() || manifest.description.len() > 2048 {
        return Err("extension description must contain 1–2048 bytes".to_owned());
    }

    let mut members = HashSet::new();
    let mut resolved_members = HashSet::new();
    let mut total_bytes = manifest_metadata.len();
    let mut member_count = 0;
    for (kind, paths) in [
        (RESOURCE_KINDS[0], &manifest.agents),
        (RESOURCE_KINDS[1], &manifest.skills),
        (RESOURCE_KINDS[2], &manifest.commands),
        (RESOURCE_KINDS[3], &manifest.command_tools),
    ] {
        for member in paths {
            validate_member_path(kind, member)?;
            if !members.insert(member.clone()) {
                return Err(format!(
                    "extension member is listed more than once: {}",
                    member.display()
                ));
            }
            member_count += 1;
            if member_count > MAX_MEMBERS {
                return Err(format!("extension contains more than {MAX_MEMBERS} members"));
            }
            let file = resolve_member(&root, member)?;
            if !resolved_members.insert(file.clone()) {
                return Err(format!(
                    "extension members resolve to the same file: {}",
                    member.display()
                ));
            }
            let metadata = fs::symlink_metadata(&file).map_err(|error| {
                format!("cannot inspect extension member {}: {error}", member.display())
            })?;
            if !metadata.file_type().is_file() {
                return Err(format!(
                    "extension member is not a regular file: {}",
                    member.display()
                ));
            }
            if metadata.len() > MAX_MEMBER_BYTES {
                return Err(format!(
                    "extension member {} exceeds the {MAX_MEMBER_BYTES} byte limit",
                    member.display()
                ));
            }
            total_bytes = total_bytes.saturating_add(metadata.len());
            if total_bytes > MAX_TOTAL_BYTES {
                return Err(format!("extension contents exceed the {MAX_TOTAL_BYTES} byte limit"));
            }
            if kind == "command_tools"
                && file.extension().is_none_or(|extension| extension != "toml")
            {
                return Err(format!("command tool member must be TOML: {}", member.display()));
            }
            if kind != "command_tools" && file.extension().is_none_or(|extension| extension != "md")
            {
                return Err(format!("{kind} member must be Markdown: {}", member.display()));
            }
            if kind == "command_tools" {
                let text = fs::read_to_string(&file).map_err(|error| {
                    format!("cannot read command tool member {}: {error}", member.display())
                })?;
                toml::from_str::<toml::Value>(&text).map_err(|error| {
                    format!("invalid command tool TOML {}: {error}", member.display())
                })?;
            } else {
                fs::read_to_string(&file).map_err(|error| {
                    format!("extension member is not UTF-8 text {}: {error}", member.display())
                })?;
            }
        }
    }
    if member_count == 0 {
        return Err("extension manifest must declare at least one member".to_owned());
    }

    Ok(ValidatedBundle { root, manifest, member_count, total_bytes })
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

fn validate_member_path(kind: &str, path: &Path) -> Result<(), String> {
    if path.as_os_str().is_empty()
        || path.is_absolute()
        || path.components().any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(format!("invalid {kind} member path: {}", path.display()));
    }
    Ok(())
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
    use std::fs;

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
        assert_eq!(result.member_count, 1);
        assert!(result.total_bytes > 0);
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
            "id = 'review-kit'\nversion = '1'\ndescription = 'Review helpers'\nagents = ['agents/reviewer.md']\nskills = ['agents/reviewer.md']\n",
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
