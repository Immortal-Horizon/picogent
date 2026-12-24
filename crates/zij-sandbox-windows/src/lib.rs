//! Windows AppContainer worker plumbing.
//!
//! Zij Agent's engine owns admission policy and tool routing. This crate owns
//! Windows-specific launch controls, inherited-pipe transport, and the
//! brokered `WorkspaceFs` adapter used by admitted workers.

#![cfg(windows)]

#[allow(unsafe_code)]
#[doc(hidden)]
pub mod windows_worker;
pub mod worker_pipe_mux;
mod workspace_broker;

pub use workspace_broker::WindowsWorkerRuntimeHost;
