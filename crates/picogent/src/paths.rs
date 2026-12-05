//! Where Picogent's files go.
//!
//! Everything lives under one directory tree so an uninstall is a single
//! folder deletion. The engine knows none of this: it is told, through the
//! identity it is given.

use std::path::PathBuf;

#[must_use]
pub fn home() -> PathBuf {
    std::env::var_os("PICOGENT_HOME")
        .or_else(|| std::env::var_os("HOME"))
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

#[must_use]
pub fn env_dir(key: &str, default: impl FnOnce() -> PathBuf) -> PathBuf {
    std::env::var_os(key)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(default)
}

/// `~/.config/picogent` (`%APPDATA%\picogent` on Windows).
#[must_use]
pub fn config_dir() -> PathBuf {
    env_dir("PICOGENT_CONFIG", || {
        #[cfg(windows)]
        {
            std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(home).join("picogent")
        }
        #[cfg(not(windows))]
        {
            config_dir_for_home(&home())
        }
    })
}

/// Per-user configuration path derived from an OS account home directory.
#[must_use]
pub fn config_dir_for_home(home: &std::path::Path) -> PathBuf {
    home.join(".config").join("picogent")
}

/// The administrator-owned configuration directory shared by Picogent users.
#[must_use]
pub fn system_config_dir() -> PathBuf {
    #[cfg(target_os = "freebsd")]
    {
        PathBuf::from("/usr/local/etc/picogent")
    }
    #[cfg(target_os = "macos")]
    {
        PathBuf::from("/Library/Application Support/picogent")
    }
    #[cfg(windows)]
    {
        std::env::var_os("PROGRAMDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"))
            .join("picogent")
    }
    #[cfg(all(unix, not(any(target_os = "freebsd", target_os = "macos"))))]
    {
        PathBuf::from("/etc/picogent")
    }
}

/// Administrator-owned storage root for a multi-user system daemon.
#[must_use]
pub fn system_data_dir() -> PathBuf {
    #[cfg(target_os = "freebsd")]
    {
        PathBuf::from("/var/db/picogent")
    }
    #[cfg(target_os = "macos")]
    {
        PathBuf::from("/Library/Application Support/picogent")
    }
    #[cfg(windows)]
    {
        std::env::var_os("PROGRAMDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"))
            .join("picogent")
    }
    #[cfg(all(unix, not(any(target_os = "freebsd", target_os = "macos"))))]
    {
        PathBuf::from("/var/lib/picogent")
    }
}

/// Local IPC endpoint shared by users admitted to the system daemon group.
#[cfg(unix)]
#[must_use]
pub fn system_socket_path() -> PathBuf {
    #[cfg(any(target_os = "freebsd", target_os = "macos"))]
    {
        PathBuf::from("/var/run/picogent/daemon.sock")
    }
    #[cfg(all(unix, not(any(target_os = "freebsd", target_os = "macos"))))]
    {
        PathBuf::from("/run/picogent/daemon.sock")
    }
}

/// Storage namespace for one authenticated OS user of the system daemon.
/// The numeric OS identity is the key; callers must never supply it over RPC.
#[must_use]
pub fn system_user_data_dir(uid: u32) -> PathBuf {
    system_data_dir().join("users").join(uid.to_string())
}

/// `~/.local/share/picogent` (`%LOCALAPPDATA%\picogent` on Windows).
#[must_use]
pub fn data_dir() -> PathBuf {
    env_dir("PICOGENT_DATA", || {
        #[cfg(windows)]
        {
            std::env::var_os("LOCALAPPDATA")
                .map(PathBuf::from)
                .unwrap_or_else(home)
                .join("picogent")
        }
        #[cfg(not(windows))]
        {
            home().join(".local").join("share").join("picogent")
        }
    })
}

/// `~/.local/state/picogent` on Unix; falls back to the data dir on Windows.
#[must_use]
pub fn state_dir() -> PathBuf {
    env_dir("PICOGENT_STATE", || {
        #[cfg(windows)]
        {
            data_dir()
        }
        #[cfg(not(windows))]
        {
            home().join(".local").join("state").join("picogent")
        }
    })
}

#[must_use]
pub fn cache_dir() -> PathBuf {
    env_dir("PICOGENT_CACHE", || {
        #[cfg(windows)]
        {
            data_dir().join("cache")
        }
        #[cfg(not(windows))]
        {
            home().join(".cache").join("picogent")
        }
    })
}

#[must_use]
pub fn global_log_dir() -> PathBuf {
    data_dir().join("log")
}

#[must_use]
pub fn database() -> PathBuf {
    env_dir("PICOGENT_DB", || data_dir().join("picogent.db"))
}

/// Where command, agent, skill and theme markdown/json files are discovered.
#[must_use]
pub fn global_config_root() -> PathBuf {
    config_dir()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn database_lives_under_the_data_dir() {
        assert!(database().ends_with("picogent.db"));
    }

    #[test]
    fn dirs_are_non_empty() {
        for dir in [config_dir(), data_dir(), state_dir(), cache_dir()] {
            assert!(!dir.as_os_str().is_empty());
        }
        assert!(!system_config_dir().as_os_str().is_empty());
        assert!(!system_data_dir().as_os_str().is_empty());
        #[cfg(unix)]
        assert!(system_socket_path().ends_with(PathBuf::from("picogent").join("daemon.sock")));
    }

    #[cfg(target_os = "freebsd")]
    #[test]
    fn freebsd_system_config_uses_local_etc() {
        assert_eq!(system_config_dir(), PathBuf::from("/usr/local/etc/picogent"));
    }

    #[test]
    fn system_user_data_paths_use_numeric_identity_components() {
        let first = system_user_data_dir(1001);
        let second = system_user_data_dir(1002);
        assert_ne!(first, second);
        assert!(first.ends_with(PathBuf::from("users").join("1001")));
        assert!(!first.to_string_lossy().contains(".."));
    }
}
