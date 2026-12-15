//! Picogent: the product.
//!
//! The daemon owns agent sessions and workspace runtimes. The terminal
//! interface and headless commands connect to it through the local IPC API.
//!
//! The pieces are:
//!
//! - [`cli`] — the command tree, and the choice of front end.
//! - [`runtime`] — the wiring every front end shares.
//! - [`commands`] — the headless commands.
//! - [`settings`] — interface preferences, resolved from the config file once.
//! - [`theme`] — the product's theme, which the interface renders.

mod agent_profiles;
#[doc(hidden)]
pub mod checkpoint_worker;
pub mod checkpoints;
pub mod cli;
pub mod commands;
#[cfg(target_os = "linux")]
mod container_proxy;
#[cfg(any(target_os = "linux", test))]
mod container_sandbox;
pub mod credential_broker;
// Windows atomic config replacement uses the documented OS ABI.
#[allow(unsafe_code)]
pub mod config_model;
pub mod credential_store;
// Native IPC/process setup is audited here; tests also follow the daemon wire layout.
#[allow(unsafe_code, clippy::items_after_test_module)]
pub mod daemon;
pub mod egress_broker;
#[cfg(target_os = "freebsd")]
#[allow(unsafe_code)]
#[doc(hidden)]
pub mod freebsd_worker;
pub mod identity;
mod openbsd_policy;
#[cfg(target_os = "openbsd")]
#[allow(unsafe_code)]
#[doc(hidden)]
pub mod openbsd_worker;
pub mod paths;
mod prompt_policy;
pub mod runtime;
#[cfg(any(target_os = "freebsd", target_os = "openbsd", test))]
mod sandbox_fd_manifest;
pub mod scheduled_tasks;
pub mod security_policy;
pub mod settings;
mod shell_policy;
#[cfg(any(unix, test))]
mod system_daemon;
pub mod theme;
// Worker broker adoption owns the inherited handles provisioned by the Windows launcher.
#[cfg_attr(windows, allow(unsafe_code))]
mod worker_broker;
pub use worker_broker::PicogentWorkerBrokerConnector;

#[cfg(windows)]
mod windows_executor;
#[cfg(windows)]
mod worker_pipe_mux;
#[cfg(windows)]
pub use windows_executor::WindowsSandboxExecutor;
#[cfg(windows)]
#[allow(unsafe_code)]
#[doc(hidden)]
pub mod windows_worker;
#[cfg(target_os = "linux")]
mod worker_executor;
#[cfg(windows)]
mod workspace_broker;
#[cfg(windows)]
pub use workspace_broker::WindowsWorkerRuntimeHost;
// Linux namespace setup uses `pre_exec`; keep that FFI inside this boundary.
#[allow(unsafe_code)]
mod worker_sandbox;
#[cfg(any(target_os = "freebsd", target_os = "openbsd"))]
pub use worker_sandbox::BsdWorkerRuntimeHost;
#[cfg(target_os = "linux")]
pub use worker_sandbox::LinuxWorkerRuntimeHost;

/// Entry point used only by the daemon-owned container proxy mount.
#[cfg(target_os = "linux")]
pub async fn run_container_proxy_stdio() -> Result<i32, String> {
    container_proxy::run_stdio().await
}
