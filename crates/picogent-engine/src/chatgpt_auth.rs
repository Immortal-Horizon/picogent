//! User-local storage for the single active ChatGPT Plan OAuth registration.
//!
//! The shared multi-user system daemon deliberately does not use this profile.
//! Per-user daemons load it through the credential backend selected by the user.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs;
use std::io::{Read, Write};
use std::path::Path;

const PROFILE_FILE: &str = "chatgpt-plan-auth.toml";
const PROFILE_PROVIDER: &str = "openai-chatgpt-plan";
const PROFILE_SCOPE: &str = "user";
const PROFILE_FIELD: &str = "X-Picogent-ChatGPT-Plan-Profile";
const MAX_PROFILE_BYTES: u64 = 64 * 1024;

/// OAuth material for the user's one active ChatGPT Plan registration.
///
/// Its custom debug implementation intentionally never prints token contents.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatGptPlanProfile {
    pub client_id: String,
    pub subject: String,
    #[serde(default)]
    pub email: Option<String>,
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub id_token: Option<String>,
    pub expires_at_unix: u64,
    #[serde(default)]
    pub scopes: Vec<String>,
}

impl fmt::Debug for ChatGptPlanProfile {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ChatGptPlanProfile")
            .field("client_id", &self.client_id)
            .field("subject", &self.subject)
            .field("email", &self.email)
            .field("access_token", &"[REDACTED]")
            .field("refresh_token", &self.refresh_token.as_ref().map(|_| "[REDACTED]"))
            .field("id_token", &self.id_token.as_ref().map(|_| "[REDACTED]"))
            .field("expires_at_unix", &self.expires_at_unix)
            .field("scopes", &self.scopes)
            .finish()
    }
}

impl ChatGptPlanProfile {
    fn validate(&self) -> Result<(), String> {
        for (name, value) in [
            ("client_id", self.client_id.as_str()),
            ("subject", self.subject.as_str()),
            ("access_token", self.access_token.as_str()),
        ] {
            if value.trim().is_empty() {
                return Err(format!("ChatGPT Plan profile {name} must not be empty"));
            }
        }
        if self.scopes.len() > 32 || self.scopes.iter().any(|scope| scope.trim().is_empty()) {
            return Err("ChatGPT Plan profile has invalid scopes".into());
        }
        Ok(())
    }
}

/// Loads the active profile. Keyring failures are returned without falling
/// back to the config file, matching the selected backend's fail-closed rule.
pub fn load(
    config_dir: &Path,
    backend: crate::credential_store::Backend,
) -> Result<Option<ChatGptPlanProfile>, String> {
    match backend {
        crate::credential_store::Backend::Config => load_config(config_dir),
        crate::credential_store::Backend::Keyring => {
            crate::credential_store::Keyring::probe()?;
            let Some(serialized) = crate::credential_store::Keyring::get(
                PROFILE_PROVIDER,
                Path::new(PROFILE_SCOPE),
                &profile_field(),
            )?
            else {
                return Ok(None);
            };
            if serialized.len() as u64 > MAX_PROFILE_BYTES {
                return Err("ChatGPT Plan profile exceeds the 64 KiB limit".into());
            }
            parse_profile(&serialized).map(Some)
        }
    }
}

/// Saves the active profile using only the selected credential backend.
pub fn save(
    config_dir: &Path,
    backend: crate::credential_store::Backend,
    profile: &ChatGptPlanProfile,
) -> Result<(), String> {
    profile.validate()?;
    match backend {
        crate::credential_store::Backend::Config => save_config(config_dir, profile),
        crate::credential_store::Backend::Keyring => {
            crate::credential_store::Keyring::probe()?;
            let serialized = toml::to_string(profile)
                .map_err(|error| format!("cannot encode ChatGPT Plan profile: {error}"))?;
            if serialized.len() as u64 > MAX_PROFILE_BYTES {
                return Err("ChatGPT Plan profile exceeds the 64 KiB limit".into());
            }
            crate::credential_store::Keyring::set(
                PROFILE_PROVIDER,
                Path::new(PROFILE_SCOPE),
                &profile_field(),
                &serialized,
            )
        }
    }
}

/// Removes the active profile from the selected backend.
pub fn delete(config_dir: &Path, backend: crate::credential_store::Backend) -> Result<(), String> {
    match backend {
        crate::credential_store::Backend::Config => {
            let path = config_dir.join(PROFILE_FILE);
            match fs::remove_file(&path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(format!("cannot remove ChatGPT Plan profile: {error}")),
            }
        }
        crate::credential_store::Backend::Keyring => {
            crate::credential_store::Keyring::probe()?;
            crate::credential_store::Keyring::delete(
                PROFILE_PROVIDER,
                Path::new(PROFILE_SCOPE),
                &profile_field(),
            )
        }
    }
}

fn profile_field() -> crate::credential_store::SecretField {
    crate::credential_store::SecretField::Header(PROFILE_FIELD.into())
}

fn load_config(config_dir: &Path) -> Result<Option<ChatGptPlanProfile>, String> {
    let path = config_dir.join(PROFILE_FILE);
    match fs::symlink_metadata(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("cannot inspect ChatGPT Plan profile: {error}")),
        Ok(metadata) if !metadata.file_type().is_file() => {
            return Err("ChatGPT Plan profile must be a regular file".into());
        }
        Ok(_) => {}
    }
    let file = fs::File::open(&path)
        .map_err(|error| format!("cannot read ChatGPT Plan profile: {error}"))?;
    let mut bytes = Vec::new();
    file.take(MAX_PROFILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read ChatGPT Plan profile: {error}"))?;
    if bytes.len() as u64 > MAX_PROFILE_BYTES {
        return Err("ChatGPT Plan profile exceeds the 64 KiB limit".into());
    }
    let serialized =
        std::str::from_utf8(&bytes).map_err(|_| "ChatGPT Plan profile must be UTF-8")?;
    parse_profile(serialized).map(Some)
}

fn parse_profile(serialized: &str) -> Result<ChatGptPlanProfile, String> {
    let profile: ChatGptPlanProfile =
        toml::from_str(serialized).map_err(|_| "ChatGPT Plan profile is invalid".to_string())?;
    profile.validate()?;
    Ok(profile)
}

fn save_config(config_dir: &Path, profile: &ChatGptPlanProfile) -> Result<(), String> {
    fs::create_dir_all(config_dir)
        .map_err(|error| format!("cannot create user config directory: {error}"))?;
    let serialized = toml::to_string_pretty(profile)
        .map_err(|error| format!("cannot encode ChatGPT Plan profile: {error}"))?;
    if serialized.len() as u64 > MAX_PROFILE_BYTES {
        return Err("ChatGPT Plan profile exceeds the 64 KiB limit".into());
    }
    let mut temporary = tempfile::NamedTempFile::new_in(config_dir)
        .map_err(|error| format!("cannot stage ChatGPT Plan profile: {error}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temporary.as_file().set_permissions(fs::Permissions::from_mode(0o600)).map_err(
            |error| format!("cannot restrict ChatGPT Plan profile permissions: {error}"),
        )?;
    }
    temporary
        .write_all(serialized.as_bytes())
        .and_then(|()| temporary.as_file().sync_all())
        .map_err(|error| format!("cannot write ChatGPT Plan profile: {error}"))?;
    temporary
        .persist(config_dir.join(PROFILE_FILE))
        .map_err(|error| format!("cannot activate ChatGPT Plan profile: {error}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_profile() -> ChatGptPlanProfile {
        ChatGptPlanProfile {
            client_id: "registered-client".into(),
            subject: "account-subject".into(),
            email: Some("person@example.test".into()),
            access_token: "access-secret-value".into(),
            refresh_token: Some("refresh-secret-value".into()),
            id_token: Some("id-secret-value".into()),
            expires_at_unix: 1_900_000_000,
            scopes: vec!["openid".into(), "profile".into()],
        }
    }

    #[test]
    fn config_backend_round_trips_private_profile_and_delete() {
        let dir = tempfile::tempdir().unwrap();
        save(dir.path(), crate::credential_store::Backend::Config, &sample_profile()).unwrap();
        let loaded = load(dir.path(), crate::credential_store::Backend::Config).unwrap().unwrap();
        assert_eq!(loaded.subject, "account-subject");
        assert_eq!(loaded.access_token, "access-secret-value");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(dir.path().join(PROFILE_FILE)).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        delete(dir.path(), crate::credential_store::Backend::Config).unwrap();
        assert!(load(dir.path(), crate::credential_store::Backend::Config).unwrap().is_none());
    }

    #[test]
    fn profile_debug_redacts_all_tokens() {
        let debug = format!("{:?}", sample_profile());
        for secret in ["access-secret-value", "refresh-secret-value", "id-secret-value"] {
            assert!(!debug.contains(secret));
        }
        assert!(debug.contains("[REDACTED]"));
    }

    #[test]
    fn config_profile_rejects_symlinks_and_invalid_required_fields() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(PROFILE_FILE), "client_id = ''\n").unwrap();
        assert!(load(dir.path(), crate::credential_store::Backend::Config).is_err());

        #[cfg(unix)]
        {
            let target = dir.path().join("target.toml");
            fs::write(&target, toml::to_string(&sample_profile()).unwrap()).unwrap();
            let link = dir.path().join(PROFILE_FILE);
            fs::remove_file(&link).unwrap();
            std::os::unix::fs::symlink(target, &link).unwrap();
            assert!(
                load(dir.path(), crate::credential_store::Backend::Config)
                    .unwrap_err()
                    .contains("regular file")
            );
        }
    }
}
