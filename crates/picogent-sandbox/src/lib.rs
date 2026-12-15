//! Picogent's verified sandbox primitives shared by its platform backends.
//!
//! Daemon policy and user/session state stay in `picogent-engine`; this crate
//! receives the state paths it needs and owns the platform launch mechanisms.

// Worker launch code contains the audited OS calls used by the sandbox backends.
#[doc(hidden)]
pub mod sandbox_fd_manifest;
#[allow(unsafe_code)]
pub mod worker_sandbox;

/// Fixed broker socket path inside Linux worker network namespaces.
pub const WORKER_BROKER_SOCKET: &str = "/run/agent/broker.sock";
