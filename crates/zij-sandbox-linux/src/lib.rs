//! Linux worker runtime support for Zij Agent’s portable sandbox service.
//!
//! Bubblewrap namespace setup, cgroup v2 worker leases, and the Linux runtime
//! host for Zij Agent's portable sandbox service.

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
pub mod backend;
#[cfg(target_os = "linux")]
pub use backend::*;

#[allow(unsafe_code)]
#[cfg(target_os = "linux")]
mod runtime;

#[cfg(target_os = "linux")]
pub use runtime::LinuxWorkerRuntimeHost;

/// Fixed broker socket path inside Linux worker network namespaces.
pub const WORKER_BROKER_SOCKET: &str = "/run/agent/broker.sock";

/// Directory where Linux workers receive approved executable descriptors.
pub const EXECUTABLES_DIRECTORY: &str = "/run/agent/executables";
