//! Administrator-controlled settings and OS account lookup for system mode.

use serde::Deserialize;
#[cfg(unix)]
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SystemDaemonConfig {
    pub allowed_group: String,
    #[serde(default = "default_max_scheduled_runs")]
    pub max_scheduled_runs: usize,
}

const fn default_max_scheduled_runs() -> usize {
    4
}

impl SystemDaemonConfig {
    pub fn parse(contents: &str) -> Result<Self, String> {
        if contents.len() > 16 * 1024 {
            return Err("system daemon config exceeds the 16 KiB limit".to_owned());
        }
        let config: Self = toml::from_str(contents)
            .map_err(|error| format!("invalid system daemon configuration: {error}"))?;
        if config.allowed_group.trim().is_empty()
            || config.allowed_group.chars().any(char::is_control)
        {
            return Err("system daemon allowed_group must be a nonempty OS group name".into());
        }
        if !(1..=256).contains(&config.max_scheduled_runs) {
            return Err("system daemon max_scheduled_runs must be between 1 and 256".into());
        }
        Ok(config)
    }

    #[cfg(unix)]
    pub fn load(config_dir: &Path) -> Result<Self, String> {
        let path = config_dir.join("daemon.toml");
        verify_system_file(config_dir, &path)?;
        let metadata = std::fs::symlink_metadata(&path).map_err(|error| {
            format!("cannot inspect system daemon config {}: {error}", path.display())
        })?;
        if metadata.len() > 16 * 1024 {
            return Err("system daemon config exceeds the 16 KiB limit".to_owned());
        }
        let contents =
            crate::config_model::read_text_bounded(&path, 16 * 1024).map_err(|error| {
                format!("cannot read system daemon config {}: {error}", path.display())
            })?;
        Self::parse(&contents)
    }
}

#[cfg(unix)]
fn verify_system_file(directory: &Path, path: &Path) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;

    let dir = std::fs::symlink_metadata(directory).map_err(|error| {
        format!("cannot inspect system config directory {}: {error}", directory.display())
    })?;
    let file = std::fs::symlink_metadata(path).map_err(|error| {
        format!("cannot inspect system daemon config {}: {error}", path.display())
    })?;
    if !dir.file_type().is_dir()
        || dir.uid() != 0
        || dir.mode() & 0o022 != 0
        || !file.file_type().is_file()
        || file.uid() != 0
        || file.mode() & 0o022 != 0
    {
        return Err(format!("refusing untrusted system daemon config {}", path.display()));
    }
    Ok(())
}

#[cfg(unix)]
// SAFETY: The NSS records are copied synchronously before another lookup can invalidate them.
#[allow(unsafe_code)]
pub fn group_members(name: &str) -> Result<(libc::gid_t, Vec<(u32, PathBuf)>), String> {
    use std::ffi::{CStr, CString};
    use std::os::unix::ffi::OsStrExt;

    let name = CString::new(name).map_err(|_| "OS group name contains a NUL byte".to_owned())?;
    // SAFETY: `name` is a live NUL-terminated string. The returned static
    // account record is copied before another NSS lookup can invalidate it.
    let group = unsafe { libc::getgrnam(name.as_ptr()) };
    if group.is_null() {
        return Err("configured system daemon group does not exist".to_owned());
    }
    // SAFETY: `group` is non-null from getgrnam and remains valid until the
    // next group database call. Copy the fields before querying passwd.
    let (gid, names) = unsafe {
        let gid = (*group).gr_gid;
        let mut names = Vec::new();
        let mut member = (*group).gr_mem;
        while !member.is_null() && !(*member).is_null() {
            names.push(CStr::from_ptr(*member).to_bytes().to_vec());
            member = member.add(1);
        }
        (gid, names)
    };

    let mut users = std::collections::BTreeMap::new();
    for name in names {
        let Ok(name) = CString::new(name) else { continue };
        // SAFETY: `name` is a live NUL-terminated account name. We copy UID and
        // home immediately because NSS may reuse its static result storage.
        let account = unsafe { libc::getpwnam(name.as_ptr()) };
        if !account.is_null() {
            // SAFETY: account and pw_dir are valid in the result returned above.
            let (uid, home) = unsafe {
                let home = if (*account).pw_dir.is_null() {
                    PathBuf::new()
                } else {
                    PathBuf::from(std::ffi::OsStr::from_bytes(
                        CStr::from_ptr((*account).pw_dir).to_bytes(),
                    ))
                };
                ((*account).pw_uid as u32, home)
            };
            if home.is_absolute() {
                users.insert(uid, home);
            }
        }
    }

    // Include accounts whose primary group is the configured group; NSS group
    // member lists usually contain supplementary memberships only.
    // SAFETY: setpwent/getpwent/endpwent operate on process-global NSS state.
    // This scan runs synchronously before daemon tasks or connections start.
    unsafe {
        libc::setpwent();
        loop {
            let account = libc::getpwent();
            if account.is_null() {
                break;
            }
            let uid = (*account).pw_uid as u32;
            let primary_gid = (*account).pw_gid;
            if primary_gid == gid && !(*account).pw_dir.is_null() {
                let home = PathBuf::from(std::ffi::OsStr::from_bytes(
                    CStr::from_ptr((*account).pw_dir).to_bytes(),
                ));
                if home.is_absolute() {
                    users.insert(uid, home);
                }
            }
        }
        libc::endpwent();
    }
    Ok((gid, users.into_iter().collect()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daemon_config_requires_a_nonempty_group_and_rejects_unknown_fields() {
        assert_eq!(
            SystemDaemonConfig::parse("allowed_group = \"picogent\""),
            Ok(SystemDaemonConfig { allowed_group: "picogent".to_owned(), max_scheduled_runs: 4 })
        );
        assert!(SystemDaemonConfig::parse("allowed_group = \" \"").is_err());
        assert!(SystemDaemonConfig::parse("allowed_group = \"picogent\"\nother = true").is_err());
        assert!(
            SystemDaemonConfig::parse("allowed_group = \"picogent\"\nmaxScheduledRuns = 8")
                .is_err(),
            "daemon.toml uses snake_case keys"
        );
        assert!(
            SystemDaemonConfig::parse("allowed_group = \"picogent\"\nmax_scheduled_runs = 0")
                .is_err()
        );
        assert_eq!(
            SystemDaemonConfig::parse("allowed_group = \"picogent\"\nmax_scheduled_runs = 8")
                .expect("valid global cap")
                .max_scheduled_runs,
            8
        );
        assert!(
            SystemDaemonConfig::parse(&format!(
                "allowed_group = \"picogent\"\nunknown = \"{}\"",
                "x".repeat(16 * 1024)
            ))
            .unwrap_err()
            .contains("16 KiB limit")
        );
    }

    #[test]
    fn daemon_config_rejects_legacy_json_and_yaml_syntax() {
        for document in [r#"{"allowed_group":"picogent"}"#, "allowed_group: picogent\n"] {
            assert!(
                SystemDaemonConfig::parse(document).is_err(),
                "system daemon config must accept TOML only: {document:?}"
            );
        }
    }
}
