//! Picogent's product tool set and sandbox worker runtime.
//!
//! This crate owns workspace and shell tools, web fetch/search, container
//! requests, and the worker protocols and broker transports used by Picogent's
//! sandbox backends. The implementations depend on Neurust's host-neutral tool
//! and worker contracts; Neurust does not depend on this crate.
//!
//! ## Example
//!
//! ```
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! use neurust_core::config::Config;
//! use neurust_core::identity::Identity;
//! use picogent_tools::toolbox;
//!
//! let config = Config::default();
//! let identity = Identity::anonymous();
//!
//! let tools = toolbox::from_config(&config, &identity);
//! let names = tools.scope().names();
//!
//! assert!(names.contains(&"read"));
//! assert!(names.contains(&"edit"));
//! assert!(names.contains(&"shell"));
//! # Ok(())
//! # }
//! ```

pub mod command_tools;
pub mod lsp_protocol;
pub mod project_manifest;
pub mod search;
pub mod tool;
pub mod toolbox;
pub mod util;
pub mod worker;
#[cfg(any(unix, windows))]
pub mod worker_http;
#[cfg(any(unix, windows))]
pub mod worker_runtime;

pub use toolbox::{
    builtin, builtin_with_consent, builtin_with_search, from_config, from_config_with_consent,
};
