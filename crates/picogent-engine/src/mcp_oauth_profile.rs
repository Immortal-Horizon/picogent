//! Per-user OAuth credentials for remote MCP servers.
//!
//! Profiles are scoped to a configured server and canonical workspace, and
//! are invalidated when the server endpoint changes. The selected credential
//! backend is authoritative: keyring failures never fall back to config files.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fmt;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

const CONFIG_SUBDIR: &str = "mcp-oauth";
const PROFILE_FIELD: &str = "X-Picogent-MCP-OAuth-Profile";
const MAX_PROFILE_BYTES: u64 = 64 * 1024;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpOAuthProfile {
    pub server: String,
    pub workspace: String,
    pub server_url: String,
    pub resource: String,
    pub issuer: String,
    pub token_endpoint: String,
    pub client_id: String,
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    pub token_type: String,
    pub expires_at_unix: u64,
    #[serde(default)]
    pub scopes: Vec<String>,
}

impl fmt::Debug for McpOAuthProfile {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("McpOAuthProfile")
            .field("server", &self.server)
            .field("workspace", &self.workspace)
            .field("server_url", &self.server_url)
            .field("resource", &self.resource)
            .field("issuer", &self.issuer)
            .field("token_endpoint", &self.token_endpoint)
            .field("client_id", &self.client_id)
            .field("access_token", &"[REDACTED]")
            .field("refresh_token", &self.refresh_token.as_ref().map(|_| "[REDACTED]"))
            .field("token_type", &self.token_type)
            .field("expires_at_unix", &self.expires_at_unix)
            .field("scopes", &self.scopes)
            .finish()
    }
}

impl McpOAuthProfile {
    fn validate(&self) -> Result<(), String> {
        for (field, value) in [
            ("server", self.server.as_str()),
            ("workspace", self.workspace.as_str()),
            ("server_url", self.server_url.as_str()),
            ("resource", self.resource.as_str()),
            ("issuer", self.issuer.as_str()),
            ("token_endpoint", self.token_endpoint.as_str()),
            ("client_id", self.client_id.as_str()),
            ("access_token", self.access_token.as_str()),
            ("token_type", self.token_type.as_str()),
        ] {
            if value.trim().is_empty() || value.len() > 8192 || value.chars().any(char::is_control)
            {
                return Err(format!("MCP OAuth profile {field} is invalid"));
            }
        }
        let issuer = url::Url::parse(&self.issuer)
            .map_err(|_| "MCP OAuth profile issuer URL is invalid".to_string())?;
        let local_test_endpoint = cfg!(test)
            && issuer.scheme() == "http"
            && issuer
                .host_str()
                .is_some_and(|host| host == "localhost" || host == "127.0.0.1" || host == "[::1]");
        if (issuer.scheme() != "https" && !local_test_endpoint)
            || issuer.host_str().is_none()
            || !issuer.username().is_empty()
            || issuer.password().is_some()
            || issuer.fragment().is_some()
        {
            return Err("MCP OAuth profile issuer must be an HTTPS URL".into());
        }
        let token_endpoint = url::Url::parse(&self.token_endpoint)
            .map_err(|_| "MCP OAuth profile token endpoint URL is invalid".to_string())?;
        let local_test_endpoint = cfg!(test)
            && token_endpoint.scheme() == "http"
            && token_endpoint
                .host_str()
                .is_some_and(|host| host == "localhost" || host == "127.0.0.1" || host == "[::1]");
        if (token_endpoint.scheme() != "https" && !local_test_endpoint)
            || token_endpoint.host_str().is_none()
            || !token_endpoint.username().is_empty()
            || token_endpoint.password().is_some()
            || token_endpoint.fragment().is_some()
        {
            return Err("MCP OAuth profile token endpoint must be HTTPS".into());
        }
        if self.token_type != "Bearer" {
            return Err("MCP OAuth profile has an unsupported token type".into());
        }
        if self.scopes.len() > 64 || self.scopes.iter().any(|scope| scope.trim().is_empty()) {
            return Err("MCP OAuth profile has invalid scopes".into());
        }
        Ok(())
    }
}

/// Loads a profile only when its server, workspace, and endpoint bindings match.
pub fn load(
    config_dir: &Path,
    backend: picogent_config::credential_store::Backend,
    server: &str,
    workspace: &Path,
    server_url: &str,
) -> Result<Option<McpOAuthProfile>, String> {
    let workspace = canonical_workspace(workspace)?;
    let serialized = match backend {
        picogent_config::credential_store::Backend::Config => {
            let path = profile_path(config_dir, server, &workspace);
            read_config(&path)?
        }
        picogent_config::credential_store::Backend::Keyring => {
            picogent_config::credential_store::Keyring::probe()?;
            picogent_config::credential_store::Keyring::get(
                &provider_key(server),
                &workspace,
                &profile_field(),
            )?
        }
    };
    let Some(serialized) = serialized else {
        return Ok(None);
    };
    if serialized.len() as u64 > MAX_PROFILE_BYTES {
        return Err("MCP OAuth profile exceeds the 64 KiB limit".into());
    }
    let profile: McpOAuthProfile =
        toml::from_str(&serialized).map_err(|_| "MCP OAuth profile is invalid".to_string())?;
    profile.validate()?;
    if profile.server != server
        || profile.workspace != workspace.to_string_lossy()
        || profile.server_url != server_url
    {
        return Err("MCP OAuth profile does not match the configured server and workspace".into());
    }
    Ok(Some(profile))
}

/// Saves a profile using the selected user credential backend.
pub fn save(
    config_dir: &Path,
    backend: picogent_config::credential_store::Backend,
    workspace: &Path,
    profile: &McpOAuthProfile,
) -> Result<(), String> {
    profile.validate()?;
    let workspace = canonical_workspace(workspace)?;
    if profile.workspace != workspace.to_string_lossy() {
        return Err("MCP OAuth profile workspace does not match its storage scope".into());
    }
    match backend {
        picogent_config::credential_store::Backend::Config => {
            let directory = config_dir.join(CONFIG_SUBDIR);
            fs::create_dir_all(&directory)
                .map_err(|error| format!("cannot create MCP OAuth profile directory: {error}"))?;
            let serialized = toml::to_string_pretty(profile)
                .map_err(|_| "cannot encode MCP OAuth profile".to_string())?;
            if serialized.len() as u64 > MAX_PROFILE_BYTES {
                return Err("MCP OAuth profile exceeds the 64 KiB limit".into());
            }
            let mut temporary = tempfile::NamedTempFile::new_in(&directory)
                .map_err(|error| format!("cannot stage MCP OAuth profile: {error}"))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                temporary
                    .as_file()
                    .set_permissions(fs::Permissions::from_mode(0o600))
                    .map_err(|error| format!("cannot restrict MCP OAuth profile: {error}"))?;
            }
            temporary
                .write_all(serialized.as_bytes())
                .and_then(|()| temporary.as_file().sync_all())
                .map_err(|error| format!("cannot write MCP OAuth profile: {error}"))?;
            temporary
                .persist(profile_path(config_dir, &profile.server, &workspace))
                .map_err(|_| "cannot activate MCP OAuth profile".to_string())?;
            Ok(())
        }
        picogent_config::credential_store::Backend::Keyring => {
            picogent_config::credential_store::Keyring::probe()?;
            let serialized = toml::to_string(profile)
                .map_err(|_| "cannot encode MCP OAuth profile".to_string())?;
            if serialized.len() as u64 > MAX_PROFILE_BYTES {
                return Err("MCP OAuth profile exceeds the 64 KiB limit".into());
            }
            picogent_config::credential_store::Keyring::set(
                &provider_key(&profile.server),
                &workspace,
                &profile_field(),
                &serialized,
            )
        }
    }
}

/// Deletes the profile from the selected backend; missing profiles are harmless.
pub fn delete(
    config_dir: &Path,
    backend: picogent_config::credential_store::Backend,
    server: &str,
    workspace: &Path,
) -> Result<(), String> {
    let workspace = canonical_workspace(workspace)?;
    match backend {
        picogent_config::credential_store::Backend::Config => {
            let path = profile_path(config_dir, server, &workspace);
            match fs::remove_file(path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(format!("cannot remove MCP OAuth profile: {error}")),
            }
        }
        picogent_config::credential_store::Backend::Keyring => {
            picogent_config::credential_store::Keyring::probe()?;
            picogent_config::credential_store::Keyring::delete(
                &provider_key(server),
                &workspace,
                &profile_field(),
            )
        }
    }
}

fn profile_path(config_dir: &Path, server: &str, workspace: &Path) -> PathBuf {
    config_dir
        .join(CONFIG_SUBDIR)
        .join(format!("{}.toml", digest(format!("{server}\0{}", workspace.display()).as_bytes())))
}

fn read_config(path: &Path) -> Result<Option<String>, String> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("cannot inspect MCP OAuth profile: {error}")),
        Ok(metadata) if !metadata.file_type().is_file() => {
            return Err("MCP OAuth profile must be a regular file".into());
        }
        Ok(_) => {}
    }
    let file =
        fs::File::open(path).map_err(|error| format!("cannot read MCP OAuth profile: {error}"))?;
    let mut contents = Vec::new();
    file.take(MAX_PROFILE_BYTES + 1)
        .read_to_end(&mut contents)
        .map_err(|error| format!("cannot read MCP OAuth profile: {error}"))?;
    if contents.len() as u64 > MAX_PROFILE_BYTES {
        return Err("MCP OAuth profile exceeds the 64 KiB limit".into());
    }
    String::from_utf8(contents).map(Some).map_err(|_| "MCP OAuth profile must be UTF-8".into())
}

fn canonical_workspace(workspace: &Path) -> Result<PathBuf, String> {
    workspace.canonicalize().map_err(|error| format!("cannot resolve MCP OAuth workspace: {error}"))
}

fn provider_key(server: &str) -> String {
    format!("mcp-oauth-{}", digest(server.as_bytes()))
}

fn profile_field() -> picogent_config::credential_store::SecretField {
    picogent_config::credential_store::SecretField::Header(PROFILE_FIELD.into())
}

fn digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(workspace: &Path) -> McpOAuthProfile {
        McpOAuthProfile {
            server: "docs".into(),
            workspace: workspace.canonicalize().unwrap().to_string_lossy().into_owned(),
            server_url: "https://mcp.example.test/mcp".into(),
            resource: "https://mcp.example.test".into(),
            issuer: "https://auth.example.test".into(),
            token_endpoint: "https://auth.example.test/token".into(),
            client_id: "https://client.example.test/metadata".into(),
            access_token: "access-secret-value".into(),
            refresh_token: Some("refresh-secret-value".into()),
            token_type: "Bearer".into(),
            expires_at_unix: 1_800_000_000,
            scopes: vec!["mcp:read".into()],
        }
    }

    #[test]
    fn profile_round_trips_only_for_its_server_workspace_and_endpoint() {
        let config = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let saved = profile(workspace.path());
        save(
            config.path(),
            picogent_config::credential_store::Backend::Config,
            workspace.path(),
            &saved,
        )
        .unwrap();
        let loaded = load(
            config.path(),
            picogent_config::credential_store::Backend::Config,
            "docs",
            workspace.path(),
            "https://mcp.example.test/mcp",
        )
        .unwrap()
        .unwrap();
        assert_eq!(loaded.access_token, "access-secret-value");
        assert!(
            load(
                config.path(),
                picogent_config::credential_store::Backend::Config,
                "docs",
                workspace.path(),
                "https://mcp.example.test/changed",
            )
            .unwrap_err()
            .contains("does not match")
        );
        assert!(
            load(
                config.path(),
                picogent_config::credential_store::Backend::Config,
                "other",
                workspace.path(),
                "https://mcp.example.test/mcp",
            )
            .unwrap()
            .is_none()
        );
    }

    #[test]
    fn debug_output_redacts_tokens_and_invalid_issuer_is_rejected() {
        let workspace = tempfile::tempdir().unwrap();
        let profile = profile(workspace.path());
        let debug = format!("{profile:?}");
        assert!(!debug.contains("access-secret-value"));
        assert!(!debug.contains("refresh-secret-value"));
        assert!(debug.contains("[REDACTED]"));

        let mut invalid = profile;
        invalid.issuer = "http://auth.example.test".into();
        assert!(invalid.validate().is_err());
    }
}
