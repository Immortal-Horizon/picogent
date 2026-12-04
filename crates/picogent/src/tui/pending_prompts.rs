//! Small durable markers for prompts whose daemon acknowledgement was lost.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

fn directory() -> PathBuf {
    crate::paths::state_dir().join("tui").join("pending-prompts")
}

fn key_path(session_id: &str, fingerprint: &str) -> PathBuf {
    let mut hasher = Sha256::new();
    hasher.update(session_id.as_bytes());
    hasher.update([0]);
    hasher.update(fingerprint.as_bytes());
    let digest = hasher.finalize();
    let name = digest.iter().map(|byte| format!("{byte:02x}")).collect::<String>();
    directory().join(name)
}

/// Returns the saved inbox ID, creating a marker before the prompt is sent.
pub fn id(session_id: &str, fingerprint: &str) -> Result<String, String> {
    let dir = directory();
    fs::create_dir_all(&dir)
        .map_err(|error| format!("cannot create {}: {error}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
            .map_err(|error| format!("cannot protect {}: {error}", dir.display()))?;
    }

    let path = key_path(session_id, fingerprint);
    if path.exists() {
        return read_id(&path);
    }

    let id = neurust::id::inbox();
    let temporary = dir.join(format!("{}.tmp", id));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .map_err(|error| format!("cannot create pending prompt marker: {error}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(error) = file.set_permissions(fs::Permissions::from_mode(0o600)) {
            drop(file);
            let _ = fs::remove_file(&temporary);
            return Err(format!("cannot protect pending prompt marker: {error}"));
        }
    }
    if let Err(error) = file.write_all(id.as_bytes()).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(&temporary);
        return Err(format!("cannot persist pending prompt marker: {error}"));
    }
    drop(file);

    match fs::hard_link(&temporary, &path) {
        Ok(()) => {
            let _ = fs::remove_file(&temporary);
            Ok(id)
        }
        Err(_error) if path.exists() => {
            let _ = fs::remove_file(&temporary);
            read_id(&path)
        }
        Err(error) => {
            let _ = fs::remove_file(&temporary);
            Err(format!("cannot persist pending prompt marker: {error}"))
        }
    }
}

/// Removes the marker after the daemon confirms prompt admission.
pub fn clear(session_id: &str, fingerprint: &str) -> Result<(), String> {
    let path = key_path(session_id, fingerprint);
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("cannot clear pending prompt marker: {error}")),
    }
}

fn read_id(path: &Path) -> Result<String, String> {
    let id = fs::read_to_string(path)
        .map_err(|error| format!("cannot read pending prompt marker: {error}"))?;
    if id.is_empty() || id.len() > 128 || id.contains(char::is_whitespace) {
        return Err("pending prompt marker has an invalid inbox ID".to_string());
    }
    Ok(id)
}
