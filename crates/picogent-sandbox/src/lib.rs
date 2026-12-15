//! Portable Picogent sandbox service contracts and shared workspace policy.
//!
//! Platform launchers live in `picogent-sandbox-linux`,
//! `picogent-sandbox-bsd`, and `picogent-sandbox-windows`. Daemon policy and
//! user/session state stay in `picogent-engine`; platform adapters receive the
//! state paths and admitted grants needed for each worker.

// Worker launch code contains the audited OS calls used by the sandbox backends.
#[doc(hidden)]
pub mod sandbox_fd_manifest;
#[allow(unsafe_code)]
pub mod worker_sandbox;

/// Fixed broker socket path inside Linux worker network namespaces.
pub const WORKER_BROKER_SOCKET: &str = "/run/agent/broker.sock";
