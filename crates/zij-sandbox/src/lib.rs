//! Portable Zij Agent sandbox service contracts and shared workspace policy.
//!
//! Platform launchers live in `zij-sandbox-linux`,
//! `zij-sandbox-bsd`, and `zij-sandbox-windows`. Daemon policy and
//! user/session state stay in `zij-engine`; platform adapters receive the
//! state paths and admitted grants needed for each worker.

// Worker launch code contains the audited OS calls used by the sandbox backends.
#[doc(hidden)]
pub mod sandbox_fd_manifest;
#[allow(unsafe_code)]
pub mod worker_sandbox;
