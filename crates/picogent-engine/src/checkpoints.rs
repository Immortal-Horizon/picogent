//! Git-backed workspace checkpoints.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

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

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriteApprovals {
    #[serde(default)]
    pub hardlink_paths: Vec<String>,
    #[serde(default)]
    pub external_git_dir: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub enum Operation {
    Create {
        name: String,
        #[serde(default)]
        approvals: WriteApprovals,
    },
    List {
        #[serde(default)]
        approvals: WriteApprovals,
    },
    Apply {
        checkpoint: Checkpoint,
        #[serde(default)]
        approvals: WriteApprovals,
    },
}

pub const HARDLINK_OVERRIDE_REQUIRED_PREFIX: &str = "checkpoint-hardlink-override-required:";
pub const EXTERNAL_GIT_APPROVAL_REQUIRED_PREFIX: &str =
    "checkpoint-external-git-approval-required:";

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn external_git_common_dir(root: &Path) -> Result<Option<PathBuf>, String> {
    let root = root.canonicalize().map_err(|error| format!("cannot resolve workspace: {error}"))?;
    let dot_git = root.join(".git");
    let metadata = std::fs::symlink_metadata(&dot_git)
        .map_err(|error| format!("cannot inspect workspace Git metadata: {error}"))?;
    if metadata.file_type().is_symlink() {
        return Err("checkpoint operations refuse a symbolic link at `.git`".to_owned());
    }
    let linked_worktree = metadata.is_file();
    let git_dir = if metadata.is_dir() {
        dot_git.canonicalize().map_err(|error| format!("cannot resolve Git directory: {error}"))?
    } else if metadata.is_file() {
        let pointer = std::fs::read_to_string(&dot_git)
            .map_err(|error| format!("cannot read linked-worktree `.git` file: {error}"))?;
        let pointer = pointer.trim_end_matches(['\r', '\n']);
        let target = pointer
            .strip_prefix("gitdir: ")
            .filter(|target| {
                !target.is_empty() && !target.chars().any(|ch| matches!(ch, '\r' | '\n' | '\0'))
            })
            .ok_or_else(|| "linked-worktree `.git` file has an invalid target".to_owned())?;
        let target = PathBuf::from(target);
        let target = if target.is_absolute() { target } else { root.join(target) };
        target
            .canonicalize()
            .map_err(|error| format!("cannot resolve linked-worktree Git directory: {error}"))?
    } else {
        return Err("workspace `.git` entry is not a directory or linked-worktree file".to_owned());
    };
    let common_dir_file = git_dir.join("commondir");
    let common_dir = match std::fs::read_to_string(&common_dir_file) {
        Ok(value) => {
            let value = value.trim_end_matches(['\r', '\n']);
            if value.is_empty() || value.chars().any(|ch| matches!(ch, '\r' | '\n' | '\0')) {
                return Err("Git common-directory file has an invalid path".to_owned());
            }
            let path = PathBuf::from(value);
            let path = if path.is_absolute() { path } else { git_dir.join(path) };
            path.canonicalize()
                .map_err(|error| format!("cannot resolve Git common directory: {error}"))?
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && !linked_worktree => git_dir,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err("linked worktree is missing its Git common-directory file".to_owned());
        }
        Err(error) => return Err(format!("cannot read Git common-directory file: {error}")),
    };
    if !common_dir.is_dir() {
        return Err("Git common directory is not a directory".to_owned());
    }
    Ok((!common_dir.starts_with(&root)).then_some(common_dir))
}

pub(crate) fn execute(
    root: &Path,
    git_executable: &Path,
    operation: Operation,
) -> Result<serde_json::Value, String> {
    match operation {
        Operation::Create { name, .. } => {
            if name.len() > 256 || name.chars().any(char::is_control) {
                return Err(
                    "checkpoint name must be at most 256 bytes and contain no control characters"
                        .to_owned(),
                );
            }
            serde_json::to_value(create(root, &name, git_executable)?)
                .map_err(|error| error.to_string())
        }
        Operation::List { .. } => {
            serde_json::to_value(list(root, git_executable)?).map_err(|error| error.to_string())
        }
        Operation::Apply { checkpoint, .. } => {
            apply(root, &checkpoint, git_executable)?;
            Ok(serde_json::Value::Null)
        }
    }
}

fn create(root: &Path, name: &str, git_executable: &Path) -> Result<Checkpoint, String> {
    let git_dir = git_path(root, git_executable)?;
    let status = git(root, git_executable, &["status", "--porcelain", "--untracked-files=all"])?;
    if status.stdout.is_empty() {
        return Err("there are no workspace changes to checkpoint".into());
    }
    let commit_out = git(root, git_executable, &["stash", "create"])?;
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
        git(
            root,
            git_executable,
            &["update-ref", &format!("refs/picogent/checkpoints/{id}"), commit],
        )?;
    }

    let checkpoint_dir = git_dir.join(&id);
    std::fs::create_dir_all(&checkpoint_dir)
        .map_err(|error| format!("could not create checkpoint storage: {error}"))?;
    let output = git(root, git_executable, &["ls-files", "--others", "--exclude-standard", "-z"])?;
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

fn list(root: &Path, git_executable: &Path) -> Result<Vec<Checkpoint>, String> {
    let git_dir = git_path(root, git_executable)?;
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

fn apply(root: &Path, checkpoint: &Checkpoint, git_executable: &Path) -> Result<(), String> {
    let git_dir = git_path(root, git_executable)?;
    if !checkpoint.id.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-') {
        return Err("checkpoint has an invalid id".into());
    }
    if let Some(commit) = &checkpoint.commit
        && (!matches!(commit.len(), 40 | 64)
            || !commit.bytes().all(|byte| byte.is_ascii_hexdigit()))
    {
        return Err("checkpoint has an invalid Git object ID".to_owned());
    }
    let canonical_root =
        root.canonicalize().map_err(|error| format!("could not resolve workspace: {error}"))?;
    let checkpoint_directory = git_dir.join(&checkpoint.id);
    let canonical_git_dir = git_dir
        .canonicalize()
        .map_err(|error| format!("cannot resolve Git checkpoint storage: {error}"))?;
    let canonical_checkpoint_directory = checkpoint_directory
        .canonicalize()
        .map_err(|error| format!("cannot access checkpoint storage: {error}"))?;
    if !canonical_checkpoint_directory.starts_with(&canonical_git_dir) {
        return Err("checkpoint storage points outside the Git metadata directory".to_owned());
    }
    let mut restore_files = Vec::with_capacity(checkpoint.files.len());
    for file in &checkpoint.files {
        let relative = Path::new(file);
        if !safe_relative_path(relative) {
            return Err(format!("checkpoint contains an unsafe path: `{file}`"));
        }
        let source = checkpoint_directory.join("files").join(relative);
        let canonical_source = source
            .canonicalize()
            .map_err(|error| format!("could not read checkpoint file `{file}`: {error}"))?;
        if !canonical_source.starts_with(&canonical_checkpoint_directory) {
            return Err(format!("checkpoint file `{file}` points outside checkpoint storage"));
        }
        if !canonical_source.is_file() {
            return Err(format!("checkpoint file `{file}` is not a regular file"));
        }
        let target = canonical_root.join(relative);
        validate_restore_target(&canonical_root, &target, file)?;
        restore_files.push((canonical_source, target, file));
    }
    if let Some(commit) = &checkpoint.commit {
        git(root, git_executable, &["stash", "apply", "--index", commit])
            .map_err(|error| format!("tracked changes could not be applied: {error}"))?;
    }
    for (canonical_source, target, file) in restore_files {
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("could not create parent of `{file}`: {error}"))?;
        }
        validate_restore_target(&canonical_root, &target, file)?;
        std::fs::copy(&canonical_source, &target)
            .map_err(|error| format!("could not restore `{file}`: {error}"))?;
    }
    Ok(())
}

fn validate_restore_target(root: &Path, target: &Path, file: &str) -> Result<(), String> {
    let mut parent = target.parent();
    while let Some(path) = parent {
        match std::fs::symlink_metadata(path) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(format!("refusing to restore `{file}` through a symbolic link"));
            }
            Ok(metadata) if metadata.is_dir() => {
                let canonical_parent = path
                    .canonicalize()
                    .map_err(|error| format!("could not resolve parent of `{file}`: {error}"))?;
                if !canonical_parent.starts_with(root) {
                    return Err(format!("refusing to restore `{file}` outside the workspace"));
                }
                break;
            }
            Ok(_) => return Err(format!("restore parent of `{file}` is not a directory")),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                parent = path.parent();
            }
            Err(error) => {
                return Err(format!("cannot inspect restore parent of `{file}`: {error}"));
            }
        }
    }
    match std::fs::symlink_metadata(target) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            Err(format!("refusing to restore `{file}` through a symbolic link"))
        }
        Ok(_) => {
            let canonical_target = target
                .canonicalize()
                .map_err(|error| format!("cannot resolve restore target `{file}`: {error}"))?;
            if !canonical_target.starts_with(root) {
                return Err(format!("refusing to restore `{file}` outside the workspace"));
            }
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("cannot inspect restore target `{file}`: {error}")),
    }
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

fn git_path(root: &Path, git_executable: &Path) -> Result<PathBuf, String> {
    let output = git(root, git_executable, &["rev-parse", "--git-path", "picogent/checkpoints"])?;
    let path = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
    Ok(if path.is_absolute() { path } else { root.join(path) })
}

fn git(root: &Path, executable: &Path, args: &[&str]) -> Result<Output, String> {
    let output = Command::new(executable)
        .env_clear()
        .env("PATH", "/usr/bin")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_protocol_is_a_closed_checkpoint_operation_enum() {
        let operation = Operation::Apply {
            checkpoint: Checkpoint {
                id: "123-workspace".to_owned(),
                name: "before update".to_owned(),
                commit: Some("a".repeat(40)),
                files: vec!["notes.txt".to_owned()],
            },
            approvals: WriteApprovals::default(),
        };
        let encoded = serde_json::to_vec(&operation).expect("encode operation");
        let decoded: Operation = serde_json::from_slice(&encoded).expect("decode operation");
        assert_eq!(decoded, operation);
        assert!(
            serde_json::from_str::<Operation>(r#"{"operation":"run_git","args":["status"]}"#)
                .is_err()
        );
    }

    #[test]
    fn old_checkpoint_requests_default_to_no_hardlink_override() {
        let operation: Operation =
            serde_json::from_str(r#"{"operation":"create","name":"before edit"}"#)
                .expect("decode old create request");
        assert_eq!(
            operation,
            Operation::Create {
                name: "before edit".to_owned(),
                approvals: WriteApprovals::default()
            }
        );
    }

    #[test]
    fn ordinary_repository_keeps_git_metadata_inside_workspace() {
        let directory = tempfile::tempdir().expect("temporary root");
        let workspace = directory.path().join("workspace");
        std::fs::create_dir_all(workspace.join(".git")).expect("ordinary Git directory");
        assert_eq!(external_git_common_dir(&workspace).expect("inspect Git metadata"), None);
    }

    #[test]
    fn linked_worktree_resolves_external_common_directory() {
        let directory = tempfile::tempdir().expect("temporary root");
        let workspace = directory.path().join("worktree");
        let common = directory.path().join("main").join(".git");
        let linked_git_dir = common.join("worktrees").join("linked");
        std::fs::create_dir_all(&linked_git_dir).expect("linked Git directory");
        std::fs::create_dir(&workspace).expect("worktree directory");
        std::fs::write(workspace.join(".git"), format!("gitdir: {}\n", linked_git_dir.display()))
            .expect("worktree pointer");
        std::fs::write(linked_git_dir.join("commondir"), "../..\n")
            .expect("common directory pointer");

        assert_eq!(
            external_git_common_dir(&workspace).expect("resolve common directory"),
            Some(common.canonicalize().expect("canonical common directory"))
        );
    }

    #[test]
    fn checkpoint_paths_reject_parent_components_and_absolute_paths() {
        assert!(safe_relative_path(Path::new("src/main.rs")));
        assert!(!safe_relative_path(Path::new("../outside")));
        assert!(!safe_relative_path(Path::new("/etc/passwd")));
    }

    #[cfg(unix)]
    #[test]
    fn restore_target_rejects_dangling_symlink_escape() {
        let directory = tempfile::tempdir().expect("temporary root");
        let workspace = directory.path().join("workspace");
        std::fs::create_dir(&workspace).expect("workspace directory");
        let target = workspace.join("escape");
        std::os::unix::fs::symlink(directory.path().join("outside"), &target)
            .expect("dangling external symlink");

        let error = validate_restore_target(&workspace, &target, "escape")
            .expect_err("restore through an external symlink must be denied");
        assert!(error.contains("symbolic link"));
    }
}
