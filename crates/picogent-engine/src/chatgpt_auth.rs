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
const HOST_ID_FILE: &str = "chatgpt-plan-host.toml";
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
    pub issuer: String,
    pub ext_agent_host_id: String,
    pub client_id: String,
    pub subject: String,
    #[serde(default)]
    pub email: Option<String>,
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub id_token: Option<String>,
    pub token_type: String,
    pub expires_at_unix: u64,
    pub saved_at_unix: u64,
    pub scopes: Vec<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HostIdentity {
    ext_agent_host_id: String,
}

impl fmt::Debug for ChatGptPlanProfile {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ChatGptPlanProfile")
            .field("issuer", &self.issuer)
            .field("ext_agent_host_id", &self.ext_agent_host_id)
            .field("client_id", &self.client_id)
            .field("subject", &self.subject)
            .field("email", &self.email)
            .field("access_token", &"[REDACTED]")
            .field("refresh_token", &self.refresh_token.as_ref().map(|_| "[REDACTED]"))
            .field("id_token", &self.id_token.as_ref().map(|_| "[REDACTED]"))
            .field("token_type", &self.token_type)
            .field("expires_at_unix", &self.expires_at_unix)
            .field("saved_at_unix", &self.saved_at_unix)
            .field("scopes", &self.scopes)
            .finish()
    }
}

impl ChatGptPlanProfile {
    fn validate(&self) -> Result<(), String> {
        for (name, value) in [
            ("issuer", self.issuer.as_str()),
            ("ext_agent_host_id", self.ext_agent_host_id.as_str()),
            ("client_id", self.client_id.as_str()),
            ("subject", self.subject.as_str()),
            ("access_token", self.access_token.as_str()),
            ("token_type", self.token_type.as_str()),
        ] {
            if value.trim().is_empty() {
                return Err(format!("ChatGPT Plan profile {name} must not be empty"));
            }
        }
        if self.issuer != "https://auth.openai.com" {
            return Err("ChatGPT Plan profile has an unsupported issuer".into());
        }
        let host_uuid = self
            .ext_agent_host_id
            .strip_prefix("urn:uuid:")
            .ok_or_else(|| "ChatGPT Plan profile has an invalid host identity".to_string())?;
        uuid::Uuid::parse_str(host_uuid)
            .map_err(|_| "ChatGPT Plan profile has an invalid host identity".to_string())?;
        if self.client_id == "dynamic_agent_client" {
            return Err("ChatGPT Plan profile must store the issued client_id".into());
        }
        if self.token_type != "Bearer" {
            return Err("ChatGPT Plan profile has an unsupported token type".into());
        }
        if self.scopes.len() > 32 || self.scopes.iter().any(|scope| scope.trim().is_empty()) {
            return Err("ChatGPT Plan profile has invalid scopes".into());
        }
        Ok(())
    }

    /// Whether OpenAI granted this registration direct ChatGPT-plan use.
    /// A valid identity-only sign-in remains stored when plan use was declined.
    #[must_use]
    pub fn can_use_chatgpt_plan(&self) -> bool {
        self.scopes.iter().any(|scope| scope == "chatgpt.tokens.use.direct")
            && self.scopes.iter().any(|scope| scope == "resource.invoke")
    }
}

/// Returns the persistent user-local OAuth host identifier, creating one on
/// first use. It is stored separately from credentials so reconnecting does
/// not register this installation as a new OAuth client host.
pub fn host_id(config_dir: &Path) -> Result<String, String> {
    let path = config_dir.join(HOST_ID_FILE);
    match fs::symlink_metadata(&path) {
        Ok(metadata) if !metadata.file_type().is_file() => {
            return Err("ChatGPT Plan host identity must be a regular file".into());
        }
        Ok(_) => return read_host_id(&path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("cannot inspect ChatGPT Plan host identity: {error}")),
    }

    fs::create_dir_all(config_dir)
        .map_err(|error| format!("cannot create user config directory: {error}"))?;
    let value = HostIdentity { ext_agent_host_id: format!("urn:uuid:{}", uuid::Uuid::new_v4()) };
    let serialized = toml::to_string_pretty(&value)
        .map_err(|error| format!("cannot encode ChatGPT Plan host identity: {error}"))?;
    let mut temporary = private_temp_file(config_dir, "ChatGPT Plan host identity")?;
    temporary
        .write_all(serialized.as_bytes())
        .and_then(|()| temporary.as_file().sync_all())
        .map_err(|error| format!("cannot write ChatGPT Plan host identity: {error}"))?;
    match temporary.persist_noclobber(&path) {
        Ok(_) => Ok(value.ext_agent_host_id),
        Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
            read_host_id(&path)
        }
        Err(error) => Err(format!("cannot activate ChatGPT Plan host identity: {}", error.error)),
    }
}

fn read_host_id(path: &Path) -> Result<String, String> {
    let file = fs::File::open(path)
        .map_err(|error| format!("cannot read ChatGPT Plan host identity: {error}"))?;
    let mut contents = String::new();
    file.take(4097)
        .read_to_string(&mut contents)
        .map_err(|error| format!("cannot read ChatGPT Plan host identity: {error}"))?;
    if contents.len() > 4096 {
        return Err("ChatGPT Plan host identity exceeds the size limit".into());
    }
    let identity: HostIdentity = toml::from_str(&contents)
        .map_err(|_| "ChatGPT Plan host identity is invalid".to_string())?;
    let uuid_text = identity
        .ext_agent_host_id
        .strip_prefix("urn:uuid:")
        .ok_or_else(|| "ChatGPT Plan host identity is invalid".to_string())?;
    uuid::Uuid::parse_str(uuid_text)
        .map_err(|_| "ChatGPT Plan host identity is invalid".to_string())?;
    Ok(identity.ext_agent_host_id)
}

/// Loads the active profile. Keyring failures are returned without falling
/// back to the config file, matching the selected backend's fail-closed rule.
pub fn load(
    config_dir: &Path,
    backend: picogent_config::credential_store::Backend,
) -> Result<Option<ChatGptPlanProfile>, String> {
    match backend {
        picogent_config::credential_store::Backend::Config => load_config(config_dir),
        picogent_config::credential_store::Backend::Keyring => {
            picogent_config::credential_store::Keyring::probe()?;
            let Some(serialized) = picogent_config::credential_store::Keyring::get(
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
            let profile = parse_profile(&serialized)?;
            verify_host_binding(config_dir, &profile)?;
            Ok(Some(profile))
        }
    }
}

/// Saves the active profile using only the selected credential backend.
pub fn save(
    config_dir: &Path,
    backend: picogent_config::credential_store::Backend,
    profile: &ChatGptPlanProfile,
) -> Result<(), String> {
    profile.validate()?;
    verify_host_binding(config_dir, profile)?;
    match backend {
        picogent_config::credential_store::Backend::Config => save_config(config_dir, profile),
        picogent_config::credential_store::Backend::Keyring => {
            picogent_config::credential_store::Keyring::probe()?;
            let serialized = toml::to_string(profile)
                .map_err(|error| format!("cannot encode ChatGPT Plan profile: {error}"))?;
            if serialized.len() as u64 > MAX_PROFILE_BYTES {
                return Err("ChatGPT Plan profile exceeds the 64 KiB limit".into());
            }
            picogent_config::credential_store::Keyring::set(
                PROFILE_PROVIDER,
                Path::new(PROFILE_SCOPE),
                &profile_field(),
                &serialized,
            )
        }
    }
}

/// Removes the active profile from the selected backend.
pub fn delete(
    config_dir: &Path,
    backend: picogent_config::credential_store::Backend,
) -> Result<(), String> {
    match backend {
        picogent_config::credential_store::Backend::Config => {
            let path = config_dir.join(PROFILE_FILE);
            match fs::remove_file(&path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(format!("cannot remove ChatGPT Plan profile: {error}")),
            }
        }
        picogent_config::credential_store::Backend::Keyring => {
            picogent_config::credential_store::Keyring::probe()?;
            picogent_config::credential_store::Keyring::delete(
                PROFILE_PROVIDER,
                Path::new(PROFILE_SCOPE),
                &profile_field(),
            )
        }
    }
}

fn profile_field() -> picogent_config::credential_store::SecretField {
    picogent_config::credential_store::SecretField::Header(PROFILE_FIELD.into())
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
    let profile = parse_profile(serialized)?;
    verify_host_binding(config_dir, &profile)?;
    Ok(Some(profile))
}

fn parse_profile(serialized: &str) -> Result<ChatGptPlanProfile, String> {
    let profile: ChatGptPlanProfile =
        toml::from_str(serialized).map_err(|_| "ChatGPT Plan profile is invalid".to_string())?;
    profile.validate()?;
    Ok(profile)
}

fn verify_host_binding(config_dir: &Path, profile: &ChatGptPlanProfile) -> Result<(), String> {
    if host_id(config_dir)? != profile.ext_agent_host_id {
        return Err("ChatGPT Plan profile belongs to a different host identity".into());
    }
    Ok(())
}

fn save_config(config_dir: &Path, profile: &ChatGptPlanProfile) -> Result<(), String> {
    fs::create_dir_all(config_dir)
        .map_err(|error| format!("cannot create user config directory: {error}"))?;
    let serialized = toml::to_string_pretty(profile)
        .map_err(|error| format!("cannot encode ChatGPT Plan profile: {error}"))?;
    if serialized.len() as u64 > MAX_PROFILE_BYTES {
        return Err("ChatGPT Plan profile exceeds the 64 KiB limit".into());
    }
    let mut temporary = private_temp_file(config_dir, "ChatGPT Plan profile")?;
    temporary
        .write_all(serialized.as_bytes())
        .and_then(|()| temporary.as_file().sync_all())
        .map_err(|error| format!("cannot write ChatGPT Plan profile: {error}"))?;
    temporary
        .persist(config_dir.join(PROFILE_FILE))
        .map_err(|error| format!("cannot activate ChatGPT Plan profile: {error}"))?;
    Ok(())
}

fn private_temp_file(
    config_dir: &Path,
    description: &str,
) -> Result<tempfile::NamedTempFile, String> {
    let temporary = tempfile::NamedTempFile::new_in(config_dir)
        .map_err(|error| format!("cannot stage {description}: {error}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temporary
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|error| format!("cannot restrict {description} permissions: {error}"))?;
    }
    Ok(temporary)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_profile() -> ChatGptPlanProfile {
        ChatGptPlanProfile {
            issuer: "https://auth.openai.com".into(),
            ext_agent_host_id: "urn:uuid:123e4567-e89b-42d3-a456-426614174000".into(),
            client_id: "registered-client".into(),
            subject: "account-subject".into(),
            email: Some("person@example.test".into()),
            access_token: "access-secret-value".into(),
            refresh_token: Some("refresh-secret-value".into()),
            id_token: Some("id-secret-value".into()),
            token_type: "Bearer".into(),
            expires_at_unix: 1_900_000_000,
            saved_at_unix: 1_800_000_000,
            scopes: vec![
                "openid".into(),
                "profile".into(),
                "resource.invoke".into(),
                "chatgpt.tokens.use.direct".into(),
            ],
        }
    }

    #[test]
    fn config_backend_round_trips_private_profile_and_delete() {
        let dir = tempfile::tempdir().unwrap();
        let mut profile = sample_profile();
        profile.ext_agent_host_id = host_id(dir.path()).unwrap();
        save(dir.path(), picogent_config::credential_store::Backend::Config, &profile).unwrap();
        let loaded =
            load(dir.path(), picogent_config::credential_store::Backend::Config).unwrap().unwrap();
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
        delete(dir.path(), picogent_config::credential_store::Backend::Config).unwrap();
        assert!(
            load(dir.path(), picogent_config::credential_store::Backend::Config).unwrap().is_none()
        );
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
    fn identity_only_sign_in_is_valid_but_cannot_use_the_plan() {
        let mut profile = sample_profile();
        profile.scopes = vec!["openid".into(), "profile".into(), "email".into()];
        profile.validate().unwrap();
        assert!(!profile.can_use_chatgpt_plan());
        profile.scopes.push("chatgpt.tokens.use.direct".into());
        assert!(!profile.can_use_chatgpt_plan());
        profile.scopes.push("resource.invoke".into());
        assert!(profile.can_use_chatgpt_plan());
    }

    #[test]
    fn host_id_is_stable_and_separate_from_profile() {
        let dir = tempfile::tempdir().unwrap();
        let first = host_id(dir.path()).unwrap();
        let second = host_id(dir.path()).unwrap();
        assert_eq!(first, second);
        assert!(first.starts_with("urn:uuid:"));
        assert!(!dir.path().join(PROFILE_FILE).exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(dir.path().join(HOST_ID_FILE)).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn profile_must_match_the_persisted_host_identity() {
        let dir = tempfile::tempdir().unwrap();
        let _ = host_id(dir.path()).unwrap();
        let profile = sample_profile();
        assert!(
            save(dir.path(), picogent_config::credential_store::Backend::Config, &profile)
                .unwrap_err()
                .contains("different host identity")
        );
    }

    #[test]
    fn config_profile_rejects_symlinks_and_invalid_required_fields() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(PROFILE_FILE), "client_id = ''\n").unwrap();
        assert!(load(dir.path(), picogent_config::credential_store::Backend::Config).is_err());

        #[cfg(unix)]
        {
            let target = dir.path().join("target.toml");
            fs::write(&target, toml::to_string(&sample_profile()).unwrap()).unwrap();
            let link = dir.path().join(PROFILE_FILE);
            fs::remove_file(&link).unwrap();
            std::os::unix::fs::symlink(target, &link).unwrap();
            assert!(
                load(dir.path(), picogent_config::credential_store::Backend::Config)
                    .unwrap_err()
                    .contains("regular file")
            );
        }
    }
}
