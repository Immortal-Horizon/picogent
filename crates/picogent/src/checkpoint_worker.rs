//! Private stdio entry point for the isolated checkpoint worker.

use std::io::{Read, Write};
use std::path::Path;

const MAX_REQUEST_BYTES: u64 = 1024 * 1024;
const WORKSPACE: &str = "/workspace";
const GIT_EXECUTABLE: &str = "/run/agent/executables/0";

/// Run one closed checkpoint operation from the fixed sandbox entry point.
pub fn run_stdio() -> Result<(), String> {
    let mut bytes = Vec::new();
    std::io::stdin()
        .take(MAX_REQUEST_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read checkpoint request: {error}"))?;
    if bytes.is_empty() || bytes.len() as u64 > MAX_REQUEST_BYTES {
        return Err("checkpoint request is empty or exceeds the size limit".to_owned());
    }
    let request: crate::checkpoints::Operation = serde_json::from_slice(&bytes)
        .map_err(|error| format!("invalid checkpoint request: {error}"))?;
    let workspace = Path::new(WORKSPACE);
    let git_entry = workspace.join(".git");
    let result = match std::fs::symlink_metadata(&git_entry) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(
            "checkpointing requires explicit approval for a symbolic-link Git directory".to_owned(),
        ),
        Ok(metadata) if metadata.is_file() => Err(
            "linked worktree checkpointing requires explicit approval for its external Git directory"
                .to_owned(),
        ),
        Ok(metadata) if metadata.is_dir() => {
            crate::checkpoints::execute(workspace, Path::new(GIT_EXECUTABLE), request)
        }
        Ok(_) => Err("workspace `.git` entry is neither a directory nor a linked-worktree file".to_owned()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            crate::checkpoints::execute(workspace, Path::new(GIT_EXECUTABLE), request)
        }
        Err(error) => Err(format!("cannot inspect workspace `.git` entry: {error}")),
    };
    let response = serde_json::to_vec(&result)
        .map_err(|error| format!("cannot encode checkpoint response: {error}"))?;
    std::io::stdout()
        .write_all(&response)
        .map_err(|error| format!("cannot write checkpoint response: {error}"))
}
