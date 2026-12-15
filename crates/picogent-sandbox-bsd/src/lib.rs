//! FreeBSD and OpenBSD worker sandbox backends.
//!
//! Engine policy stays in `picogent-engine`; these modules own the native
//! capability-mode worker launch and the Neurust sandbox backend adapters.

#![cfg(any(target_os = "freebsd", target_os = "openbsd"))]

#[cfg(target_os = "freebsd")]
#[allow(unsafe_code)]
pub mod freebsd_worker;
#[cfg(target_os = "openbsd")]
#[allow(unsafe_code)]
pub mod openbsd_worker;

#[cfg(target_os = "openbsd")]
mod openbsd_policy;

const FILESYSTEM_WORKERS: &[&str] = &[
    neurust_tools::worker::READ,
    neurust_tools::worker::GLOB,
    neurust_tools::worker::GREP,
    neurust_tools::worker::WRITE,
    neurust_tools::worker::EDIT,
    neurust_tools::worker::PATCH,
];

/// Whether a tool is supported by the BSD filesystem-only worker profiles.
#[must_use]
pub fn is_bsd_filesystem_tool(name: &str) -> bool {
    FILESYSTEM_WORKERS.contains(&name)
}
