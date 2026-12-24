//! Picogent's daemon-side runtime and lifecycle engine.
//!
//! The daemon owns authenticated user hosts, workspace runtimes, scheduling,
//! execution admission, and recovery. Clients reach it through
//! `picogent-protocol` and `picogent-client`; CLI parsing and output formatting
//! live in the executable and application-client crates.

mod agent_profiles;
mod browser_tool;
pub use browser_tool::BrowserTool;
pub mod chatgpt_auth;
pub mod chatgpt_oauth;
#[doc(hidden)]
pub mod checkpoint_worker;
mod checkpoints;
mod command_tools;
#[cfg(target_os = "linux")]
mod container_proxy;
#[cfg(any(target_os = "linux", test))]
mod container_sandbox;
pub mod context_bundle;
pub mod credential_broker;
mod credential_broker_resolution;
mod session_state;
mod session_wire;
// Native IPC/process setup is audited here; tests also follow the daemon wire layout.
#[allow(unsafe_code, clippy::items_after_test_module)]
pub mod daemon;
pub mod egress_broker;
pub mod local_models;
pub mod lsp;
pub mod lsp_protocol;
pub mod mcp_oauth;
pub mod mcp_oauth_discovery;
pub mod mcp_oauth_profile;
#[cfg(target_os = "freebsd")]
pub use picogent_sandbox_bsd::freebsd_worker;
#[cfg(target_os = "openbsd")]
pub use picogent_sandbox_bsd::openbsd_worker;
pub mod project_init;
pub mod provider_health;
pub mod run_service;
pub mod runtime;
pub mod scheduled_tasks;
mod shell_policy;
/// Contracts used by the one-shot Servo browser worker.
pub use picogent_browser as browser;
#[cfg(any(unix, test))]
mod system_daemon;
mod todo_tool;
// Worker broker adoption owns the inherited handles provisioned by the Windows launcher.
#[cfg_attr(windows, allow(unsafe_code))]
mod worker_broker;
pub use worker_broker::PicogentWorkerBrokerConnector;

#[cfg(windows)]
mod windows_executor;
#[cfg(windows)]
pub use picogent_sandbox_windows::windows_worker;
#[cfg(windows)]
pub use windows_executor::WindowsSandboxExecutor;
#[cfg(target_os = "linux")]
mod worker_executor;
pub mod worker_sandbox;
#[cfg(any(target_os = "freebsd", target_os = "openbsd"))]
pub use picogent_sandbox_bsd::BsdWorkerRuntimeHost;
#[cfg(target_os = "linux")]
pub use picogent_sandbox_linux::LinuxWorkerRuntimeHost;
#[cfg(windows)]
pub use picogent_sandbox_windows::WindowsWorkerRuntimeHost;
/// Entry point used only by the daemon-owned container proxy mount.
#[cfg(target_os = "linux")]
pub async fn run_container_proxy_stdio() -> Result<i32, String> {
    container_proxy::run_stdio().await
}
