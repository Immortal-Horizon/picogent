//! Picogent's identity.
//!
//! The engine does not know its own name. This is where the name, the version
//! and the file layout are put together, and it is the one place in the
//! project that says "picogent" on purpose.
//!
//! Two Picogents in one process would get two identities and share nothing:
//! two user agents, two sets of paths, two temporary directories. Picogent
//! itself is one product, so it builds one.

use neurust::identity::{Identity, Paths};

/// The identity every part of Picogent runs under.
///
/// The one place in the project that says "picogent" on purpose. The engine
/// asks the host who it is, and this is the answer.
///
/// # Examples
///
/// ```
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let identity = picogent::identity::identity();
///
/// assert_eq!(identity.name(), "picogent");
/// assert_eq!(identity.project_dir(), ".picogent");
/// assert!(identity.user_agent().starts_with("picogent/"));
/// # Ok(())
/// # }
/// ```
#[must_use]
pub fn identity() -> Identity {
    identity_with_paths(Paths {
        home: crate::paths::home(),
        config_dir: crate::paths::config_dir(),
        data_dir: crate::paths::data_dir(),
        state_dir: crate::paths::state_dir(),
        cache_dir: crate::paths::cache_dir(),
        database: crate::paths::database(),
    })
}

/// Build an identity for a peer authenticated by the system daemon.
///
/// `home` must come from the operating system account database after IPC peer
/// authentication; it must never come from an RPC request.
#[must_use]
pub fn system_user_identity(uid: u32, home: std::path::PathBuf) -> Identity {
    system_user_identity_at(home, crate::paths::system_user_data_dir(uid))
}

/// Build a system-user identity with an injected storage root.
///
/// This seam is used by isolated tests and by service managers that provide a
/// non-default state directory.
#[must_use]
pub fn system_user_identity_at(home: std::path::PathBuf, data_dir: std::path::PathBuf) -> Identity {
    let config_dir = crate::paths::config_dir_for_home(&home);
    identity_with_paths(Paths {
        home,
        config_dir,
        data_dir: data_dir.clone(),
        state_dir: data_dir.join("state"),
        cache_dir: data_dir.join("cache"),
        database: data_dir.join("picogent.db"),
    })
}

fn identity_with_paths(paths: Paths) -> Identity {
    Identity::new("picogent", env!("CARGO_PKG_VERSION"), paths)
        // `opencode.json` is read as well, so a configuration written for the
        // reference keeps working. The names live here rather than in the engine
        // because they are this product's choice to make.
        .with_config_files(["opencode.json", "opencode.jsonc"])
        .with_config_dirs([".opencode"])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_user_identity_separates_storage_and_uses_peer_home_config() {
        let home = std::path::PathBuf::from("/home/alice");
        let identity = system_user_identity(1001, home.clone());
        assert_eq!(identity.paths().home, home);
        assert_eq!(
            identity.paths().config_dir,
            std::path::PathBuf::from("/home/alice/.config/picogent")
        );
        assert_eq!(
            identity.paths().database,
            crate::paths::system_user_data_dir(1001).join("picogent.db")
        );
    }
}
