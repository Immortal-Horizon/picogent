//! Small durable markers for prompts whose daemon acknowledgement was lost.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

fn directory() -> PathBuf {
    picogent_config::paths::state_dir().join("tui").join("pending-prompts")
}

fn key_path(directory: &Path, session_id: &str, fingerprint: &str) -> PathBuf {
    let mut hasher = Sha256::new();
    hasher.update(session_id.as_bytes());
    hasher.update([0]);
    hasher.update(fingerprint.as_bytes());
    let digest = hasher.finalize();
    let name = digest.iter().map(|byte| format!("{byte:02x}")).collect::<String>();
    directory.join(name)
}

/// Returns the saved inbox ID, creating a marker before the prompt is sent.
pub fn id(session_id: &str, fingerprint: &str) -> Result<String, String> {
    id_in(&directory(), session_id, fingerprint)
}

fn id_in(dir: &Path, session_id: &str, fingerprint: &str) -> Result<String, String> {
    fs::create_dir_all(dir).map_err(|error| format!("cannot create {}: {error}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
            .map_err(|error| format!("cannot protect {}: {error}", dir.display()))?;
    }

    let path = key_path(dir, session_id, fingerprint);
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
    clear_in(&directory(), session_id, fingerprint)
}

fn clear_in(dir: &Path, session_id: &str, fingerprint: &str) -> Result<(), String> {
    let path = key_path(dir, session_id, fingerprint);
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

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Barrier};

    use super::{clear_in, id_in};

    #[test]
    fn an_unacknowledged_prompt_reuses_its_durable_id() {
        let directory = tempfile::tempdir().expect("marker directory");

        let first = id_in(directory.path(), "session-a", "prompt-fingerprint")
            .expect("first submission ID");
        let after_restart = id_in(directory.path(), "session-a", "prompt-fingerprint")
            .expect("submission ID after restart");

        assert_eq!(first, after_restart);
    }

    #[test]
    fn different_sessions_and_prompts_have_distinct_ids() {
        let directory = tempfile::tempdir().expect("marker directory");

        let original = id_in(directory.path(), "session-a", "prompt-a").expect("prompt A");
        let other_prompt = id_in(directory.path(), "session-a", "prompt-b").expect("prompt B");
        let other_session = id_in(directory.path(), "session-b", "prompt-a")
            .expect("same prompt in another session");

        assert_ne!(original, other_prompt);
        assert_ne!(original, other_session);
        assert_ne!(other_prompt, other_session);
    }

    #[test]
    fn acknowledged_prompt_marker_can_be_cleared() {
        let directory = tempfile::tempdir().expect("marker directory");

        let first = id_in(directory.path(), "session-a", "prompt-fingerprint")
            .expect("first submission ID");
        clear_in(directory.path(), "session-a", "prompt-fingerprint")
            .expect("clear acknowledged marker");
        let next =
            id_in(directory.path(), "session-a", "prompt-fingerprint").expect("new submission ID");

        assert_ne!(first, next);
        clear_in(directory.path(), "session-a", "prompt-fingerprint")
            .expect("clearing a missing marker is idempotent");
    }

    #[test]
    fn concurrent_first_submissions_converge_on_one_id() {
        let tempdir = tempfile::tempdir().expect("marker directory");
        let directory = Arc::new(tempdir.path().to_path_buf());
        let barrier = Arc::new(Barrier::new(3));
        let handles = (0..2)
            .map(|_| {
                let directory = Arc::clone(&directory);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    id_in(&directory, "session-a", "prompt-fingerprint")
                        .expect("concurrent submission ID")
                })
            })
            .collect::<Vec<_>>();
        barrier.wait();

        let ids = handles
            .into_iter()
            .map(|handle| handle.join().expect("submission thread"))
            .collect::<Vec<_>>();

        assert_eq!(ids[0], ids[1]);
    }
}
