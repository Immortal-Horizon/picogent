//! Git-backed workspace checkpoints.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const MAX_UNTRACKED_CHECKPOINT_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checkpoint {
    pub id: String,
    pub name: String,
    pub commit: Option<String>,
    pub files: Vec<String>,
}

pub fn create(root: &Path, name: &str) -> Result<Checkpoint, String> {
    let git_dir = git_path(root)?;
    let status = git(root, &["status", "--porcelain", "--untracked-files=all"])?;
    if status.stdout.is_empty() {
        return Err("there are no workspace changes to checkpoint".into());
    }
    let commit_out = git(root, &["stash", "create"])?;
    let commit = String::from_utf8_lossy(&commit_out.stdout).trim().to_string();
    let commit = (!commit.is_empty()).then_some(commit);

    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|error| error.to_string())?
        .as_millis();
    let id = format!("{timestamp}-{}", slug(name));
    let label = if name.trim().is_empty() {
        format!("Checkpoint {timestamp}")
    } else {
        name.trim().to_string()
    };
    if let Some(commit) = &commit {
        git(root, &["update-ref", &format!("refs/picogent/checkpoints/{id}"), commit])?;
    }

    let checkpoint_dir = git_dir.join(&id);
    std::fs::create_dir_all(&checkpoint_dir)
        .map_err(|error| format!("could not create checkpoint storage: {error}"))?;
    let output = git(root, &["ls-files", "--others", "--exclude-standard", "-z"])?;
    let files = String::from_utf8_lossy(&output.stdout)
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(str::to_string)
        .collect::<Vec<_>>();
    let canonical_root =
        root.canonicalize().map_err(|error| format!("could not resolve workspace: {error}"))?;
    let mut copied = Vec::new();
    let mut total_bytes = 0_u64;
    for file in files {
        let relative = Path::new(&file);
        if !safe_relative_path(relative) {
            continue;
        }
        let source = root.join(&file);
        let canonical_source = source
            .canonicalize()
            .map_err(|error| format!("could not snapshot `{file}`: {error}"))?;
        if !canonical_source.starts_with(&canonical_root) || !canonical_source.is_file() {
            continue;
        }
        let size = std::fs::metadata(&canonical_source)
            .map_err(|error| format!("could not inspect `{file}`: {error}"))?
            .len();
        total_bytes = total_bytes.saturating_add(size);
        if total_bytes > MAX_UNTRACKED_CHECKPOINT_BYTES {
            return Err("untracked files exceed the 64 MiB checkpoint limit".into());
        }
        let destination = checkpoint_dir.join("files").join(&file);
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("could not create checkpoint folder: {error}"))?;
        }
        std::fs::copy(&canonical_source, &destination)
            .map_err(|error| format!("could not snapshot `{file}`: {error}"))?;
        copied.push(file);
    }
    let checkpoint = Checkpoint { id, name: label, commit, files: copied };
    save_record(&git_dir, &checkpoint)?;
    Ok(checkpoint)
}

pub fn list(root: &Path) -> Result<Vec<Checkpoint>, String> {
    let git_dir = git_path(root)?;
    let path = git_dir.join("index.json");
    let mut entries = if path.exists() {
        let bytes = std::fs::read(&path).map_err(|error| error.to_string())?;
        serde_json::from_slice::<Vec<Checkpoint>>(&bytes)
            .map_err(|error| format!("checkpoint index is unreadable: {error}"))?
    } else {
        Vec::new()
    };
    entries.sort_by(|left, right| right.id.cmp(&left.id));
    Ok(entries)
}

pub fn apply(root: &Path, checkpoint: &Checkpoint) -> Result<(), String> {
    let git_dir = git_path(root)?;
    if !checkpoint.id.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-') {
        return Err("checkpoint has an invalid id".into());
    }
    if let Some(commit) = &checkpoint.commit {
        git(root, &["stash", "apply", "--index", commit])
            .map_err(|error| format!("tracked changes could not be applied: {error}"))?;
    }
    let canonical_root =
        root.canonicalize().map_err(|error| format!("could not resolve workspace: {error}"))?;
    for file in &checkpoint.files {
        let relative = Path::new(file);
        if !safe_relative_path(relative) {
            return Err(format!("checkpoint contains an unsafe path: `{file}`"));
        }
        let source_root = git_dir.join(&checkpoint.id).join("files");
        let source = source_root.join(relative);
        let canonical_source = source
            .canonicalize()
            .map_err(|error| format!("could not read checkpoint file `{file}`: {error}"))?;
        if !canonical_source
            .starts_with(&source_root.canonicalize().map_err(|error| error.to_string())?)
        {
            return Err(format!("checkpoint file `{file}` points outside checkpoint storage"));
        }
        let target = root.join(file);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("could not create parent of `{file}`: {error}"))?;
            let canonical_parent = parent
                .canonicalize()
                .map_err(|error| format!("could not resolve parent of `{file}`: {error}"))?;
            if !canonical_parent.starts_with(&canonical_root) {
                return Err(format!("refusing to restore `{file}` outside the workspace"));
            }
        }
        if let Ok(canonical_target) = target.canonicalize()
            && !canonical_target.starts_with(&canonical_root)
        {
            return Err(format!("refusing to restore `{file}` outside the workspace"));
        }
        std::fs::copy(&canonical_source, &target)
            .map_err(|error| format!("could not restore `{file}`: {error}"))?;
    }
    Ok(())
}

fn save_record(git_dir: &Path, checkpoint: &Checkpoint) -> Result<(), String> {
    let path = git_dir.join("index.json");
    let mut entries = if path.exists() {
        let bytes = std::fs::read(&path).map_err(|error| error.to_string())?;
        serde_json::from_slice::<Vec<Checkpoint>>(&bytes)
            .map_err(|error| format!("checkpoint index is unreadable: {error}"))?
    } else {
        Vec::new()
    };
    entries.push(checkpoint.clone());
    let temporary = git_dir.join("index.json.tmp");
    std::fs::write(
        &temporary,
        serde_json::to_vec_pretty(&entries).map_err(|error| error.to_string())?,
    )
    .map_err(|error| format!("could not write checkpoint index: {error}"))?;
    std::fs::rename(&temporary, path)
        .map_err(|error| format!("could not install checkpoint index: {error}"))
}

fn git_path(root: &Path) -> Result<PathBuf, String> {
    let output = git(root, &["rev-parse", "--git-path", "picogent/checkpoints"])?;
    let path = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
    let path = if path.is_absolute() { path } else { root.join(path) };
    std::fs::create_dir_all(&path)
        .map_err(|error| format!("could not access Git checkpoint storage: {error}"))?;
    Ok(path)
}

fn git(root: &Path, args: &[&str]) -> Result<Output, String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .map_err(|error| format!("could not start git: {error}"))?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if detail.is_empty() {
            format!("git {} failed", args.join(" "))
        } else {
            detail
        });
    }
    Ok(output)
}

fn slug(name: &str) -> String {
    let slug = name
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch.to_ascii_lowercase() } else { '-' })
        .collect::<String>()
        .split('-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    if slug.is_empty() { "workspace".to_string() } else { slug.chars().take(36).collect() }
}

fn safe_relative_path(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path.components().all(|component| matches!(component, std::path::Component::Normal(_)))
}
