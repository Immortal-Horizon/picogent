//! Private stdio entry point for the isolated checkpoint worker.

#[cfg(target_os = "linux")]
use std::io::{Read, Write};
#[cfg(target_os = "linux")]
use std::path::Path;

#[cfg(target_os = "linux")]
const MAX_REQUEST_BYTES: u64 = 1024 * 1024;
#[cfg(target_os = "linux")]
const WORKSPACE: &str = "/workspace";

/// Run one closed checkpoint operation from the fixed sandbox entry point.
pub fn run_stdio() -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        run_linux_stdio()
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err("checkpoint worker entry point is available only on Linux".to_owned())
    }
}

#[cfg(target_os = "linux")]
fn run_linux_stdio() -> Result<(), String> {
    let git_executable = Path::new(picogent_sandbox_linux::EXECUTABLES_DIRECTORY).join("0");
    let mut bytes = Vec::new();
    std::io::stdin()
        .take(MAX_REQUEST_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read checkpoint request: {error}"))?;
    if bytes.is_empty() || bytes.len() as u64 > MAX_REQUEST_BYTES {
        return Err("checkpoint request is empty or exceeds the size limit".to_owned());
    }
    let request: picogent_protocol::checkpoints::Operation = serde_json::from_slice(&bytes)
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
            crate::checkpoints::execute(workspace, &git_executable, request)
        }
        Ok(_) => Err("workspace `.git` entry is neither a directory nor a linked-worktree file".to_owned()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            crate::checkpoints::execute(workspace, &git_executable, request)
        }
        Err(error) => Err(format!("cannot inspect workspace `.git` entry: {error}")),
    };
    let response = serde_json::to_vec(&result)
        .map_err(|error| format!("cannot encode checkpoint response: {error}"))?;
    std::io::stdout()
        .write_all(&response)
        .map_err(|error| format!("cannot write checkpoint response: {error}"))
}
