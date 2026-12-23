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
mod browser_tool;
pub use browser_tool::BrowserTool;
pub mod chatgpt_auth;
pub mod chatgpt_oauth;
#[doc(hidden)]
pub mod checkpoint_worker;
pub mod checkpoints;
pub mod cli;
pub mod coding_plan;
pub mod coding_tasks;
mod command_tools;
pub mod commands;
#[cfg(target_os = "linux")]
mod container_proxy;
#[cfg(any(target_os = "linux", test))]
mod container_sandbox;
pub mod credential_broker;
// Windows atomic config replacement uses the documented OS ABI.
#[allow(unsafe_code)]
pub mod config_model;
pub mod context_bundle;
pub mod credential_store;
pub mod extensions;
// Native IPC/process setup is audited here; tests also follow the daemon wire layout.
#[allow(unsafe_code, clippy::items_after_test_module)]
pub mod daemon;
pub mod egress_broker;
pub mod identity;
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
pub mod paths;
pub mod project_init;
pub mod prompt_layers;
mod prompt_policy;
pub mod provider_health;
pub mod run_service;
pub mod runtime;
pub mod scheduled_tasks;
pub mod security_policy;
pub mod settings;
mod shell_policy;
/// Contracts used by the one-shot Servo browser worker.
pub use picogent_browser as browser;
#[cfg(any(unix, test))]
mod system_daemon;
pub mod theme;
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
