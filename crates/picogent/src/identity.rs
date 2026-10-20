//! Picogent's identity.
//!
//! The engine does not know its own name. This is where the name, the version
//! and the file layout are put together, and it is the one place in the
//! project that says "picogent" on purpose.
//!
//! Two Picogents in one process would get two identities and share nothing:
//! two user agents, two sets of paths, two temporary directories. Picogent
//! itself is one product, so it builds one.

use picogent_engine::identity::{Identity, Paths};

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
    Identity::new(
        "picogent",
        env!("CARGO_PKG_VERSION"),
        Paths {
            home: crate::paths::home(),
            config_dir: crate::paths::config_dir(),
            data_dir: crate::paths::data_dir(),
            state_dir: crate::paths::state_dir(),
            cache_dir: crate::paths::cache_dir(),
            database: crate::paths::database(),
        },
    )
    // `opencode.json` is read as well, so a configuration written for the
    // reference keeps working. The names live here rather than in the engine
    // because they are this product's choice to make.
    .with_config_files(["opencode.json", "opencode.jsonc"])
    .with_config_dirs([".opencode"])
}
