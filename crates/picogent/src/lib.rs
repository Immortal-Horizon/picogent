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
//! - [`tui`] — the terminal interface.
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
pub mod tui;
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
mod windows_worker;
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

use cli::Cli;
use runtime::FrontEnd;

/// Entry point used only by the daemon-owned container proxy mount.
#[cfg(target_os = "linux")]
pub async fn run_container_proxy_stdio() -> Result<i32, String> {
    container_proxy::run_stdio().await
}

/// Routes CLI requests to the per-user daemon or starts a UI client.
///
/// # Examples
///
/// The dispatch opens the database Picogent uses, so this example is compiled
/// but not run: a test must not touch the reader's own sessions.
///
/// ```no_run
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// use clap::Parser;
/// use picogent::cli::Cli;
///
/// // No arguments opens the terminal interface.
/// let args = Cli::parse_from(["picogent"]);
/// assert!(matches!(args.front_end(), picogent::runtime::FrontEnd::Terminal));
/// # Ok(())
/// # }
/// ```
pub fn dispatch(args: Cli) -> Result<(), String> {
    // The UI has a local Tokio runtime for IPC and rendering. Agent execution
    // and workspace state remain owned by the per-user daemon.
    let tokio = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|err| format!("cannot start the async runtime: {err}"))?;

    match &args.command {
        Some(cli::Commands::Version {}) => {
            println!("picogent {} (rust, edition 2024)", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Some(cli::Commands::Serve {}) => return tokio.block_on(daemon::serve()),
        Some(cli::Commands::SystemServe {}) => return tokio.block_on(daemon::serve_system()),
        Some(cli::Commands::CredentialBroker {}) => {
            return tokio.block_on(daemon::serve_credential_broker());
        }
        Some(cli::Commands::DaemonStart {}) => return tokio.block_on(daemon::start()),
        Some(cli::Commands::DaemonStop {}) => return tokio.block_on(daemon::stop()),
        Some(cli::Commands::DaemonStatus {}) => return tokio.block_on(daemon::status()),
        #[cfg(windows)]
        Some(cli::Commands::WorkerSid { verify_launch }) => {
            let workspace = args.cwd()?;
            let sid = windows_worker::workspace_sid(&workspace).map_err(|e| e.to_string())?;
            if *verify_launch {
                windows_worker::verify_launch(&sid, &workspace)
                    .map_err(|error| format!("Windows worker launch probe: {error}"))?;
            }
            println!("{sid}");
            return Ok(());
        }
        #[cfg(windows)]
        Some(cli::Commands::WorkerRegister {}) => {
            let sid = windows_worker::register_profile(&args.cwd()?).map_err(|e| e.to_string())?;
            println!("registered AppContainer profile for this workspace; SID: {sid}");
            println!(
                "grant this SID only the workspace access the worker needs; no ACLs were changed"
            );
            return Ok(());
        }
        Some(cli::Commands::Schedule { command: cli::ScheduleCommands::Reload {} }) => {
            return tokio.block_on(daemon::schedule_reload());
        }
        Some(cli::Commands::Schedule { command: cli::ScheduleCommands::Status {} }) => {
            return tokio.block_on(daemon::schedule_status());
        }
        Some(cli::Commands::InternalDaemon { exit_on_stdin_close }) => {
            return tokio.block_on(daemon::serve_owned(*exit_on_stdin_close));
        }
        _ => {}
    }

    tokio.block_on(daemon::ensure_running())?;

    let front_end = args.front_end();
    let cwd = args.cwd()?;
    if let Some(cli::Commands::Workspace { command }) = &args.command {
        let response = match command {
            cli::WorkspaceCommands::Revoke {} => tokio.block_on(daemon::workspace_revoke(&cwd))?,
            cli::WorkspaceCommands::Restore {} => {
                tokio.block_on(daemon::workspace_restore(&cwd))?
            }
        };
        if let Some(path) = response["workspace"].as_str() {
            match command {
                cli::WorkspaceCommands::Revoke {} => {
                    println!(
                        "stopped workspace workers for {path}; remove the service ACL, then run `picogent workspace restore` after granting access again"
                    )
                }
                cli::WorkspaceCommands::Restore {} => {
                    println!("workspace access restored for {path}")
                }
            }
        }
        return Ok(());
    }
    if let Some(cli::Commands::Sessions { limit, format }) = &args.command {
        let sessions = tokio.block_on(daemon::sessions(&cwd, *limit))?;
        return commands::sessions::list_rows(&sessions, *format);
    }
    if let Some(cli::Commands::Session { id, format }) = &args.command {
        let session = tokio.block_on(daemon::session(&cwd, id))?;
        return commands::sessions::show_data(&session, *format);
    }
    if let Some(cli::Commands::Replay { id, after, format }) = &args.command {
        let page = tokio.block_on(daemon::replay(&cwd, id, *after))?;
        return commands::sessions::replay_data(id, *after, &page, *format);
    }
    if let Some(cli::Commands::Fork { id, at }) = &args.command {
        return tokio.block_on(commands::ops::fork_through_daemon(&cwd, id, at.as_deref()));
    }
    if let Some(cli::Commands::Revert { id, from }) = &args.command {
        return tokio.block_on(commands::ops::revert_through_daemon(&cwd, id, from.as_deref()));
    }
    if let Some(cli::Commands::Undo { id }) = &args.command {
        return tokio.block_on(commands::ops::undo_through_daemon(&cwd, id));
    }
    if let Some(cli::Commands::Rename { id, title }) = &args.command {
        return tokio.block_on(commands::ops::rename_through_daemon(&cwd, id, title));
    }
    if let Some(cli::Commands::Stats { days, all, format }) = &args.command {
        let report = tokio.block_on(daemon::usage_report(&cwd, *days as usize, *all))?;
        let report: commands::ops::UsageReport = serde_json::from_value(report)
            .map_err(|error| format!("invalid usage report from daemon: {error}"))?;
        return commands::ops::print_stats_report(&report, *days, *format);
    }
    if let Some(cli::Commands::Tasks { id }) = &args.command {
        let children = tokio.block_on(daemon::session_children(&cwd, id))?;
        return commands::ops::print_tasks(id, &children);
    }
    if let Some(cli::Commands::Agent { id, list }) = &args.command {
        let agents = tokio.block_on(daemon::configured_agents(&cwd))?;
        return commands::print_agents(&agents, id.clone(), *list);
    }
    if let Some(cli::Commands::Config { agent, model, show }) = &args.command {
        let mut updates = Vec::new();
        if let Some(agent) = agent {
            updates.push(("default_agent".to_string(), serde_json::json!(agent)));
        }
        if let Some(model) = model {
            updates.push(("model".to_string(), serde_json::json!(model)));
        }
        let tree = if updates.is_empty() {
            tokio.block_on(daemon::workspace_config_snapshot(&cwd))?.tree
        } else {
            let response = tokio.block_on(daemon::workspace_config_set_many(
                &cwd,
                config_model::ConfigArea::Global,
                updates,
            ))?;
            response["snapshot"]["tree"].clone()
        };
        if *show {
            println!("{}", serde_json::to_string_pretty(&tree).map_err(|error| error.to_string())?);
        }
        return Ok(());
    }
    if let Some(cli::Commands::Credentials { command }) = &args.command {
        return match command {
            cli::CredentialCommands::Status {} => {
                tokio.block_on(daemon::credential_backend_status())
            }
            cli::CredentialCommands::Backend { backend } => {
                let backend = match backend {
                    cli::CredentialBackend::Config => credential_store::Backend::Config,
                    cli::CredentialBackend::Keyring => credential_store::Backend::Keyring,
                };
                tokio.block_on(daemon::credential_backend_set(backend))
            }
            cli::CredentialCommands::Migrate {} => tokio.block_on(daemon::credential_migrate(&cwd)),
        };
    }
    if let Some(cli::Commands::Run { message, session, r#continue, model, agent, format, .. }) =
        &args.command
    {
        let mode = match front_end {
            FrontEnd::Headless(neurust::permission::Mode::DenyAll) => "deny",
            FrontEnd::Headless(neurust::permission::Mode::AutoAccept) => "auto",
            FrontEnd::Headless(neurust::permission::Mode::Bypass) => "bypass",
            FrontEnd::Headless(_) => unreachable!("run selects a known headless permission mode"),
            FrontEnd::Terminal => unreachable!("run always selects a headless front end"),
        };
        return tokio.block_on(daemon::run(
            &cwd,
            mode,
            daemon::RunRequest {
                text: message.join(" "),
                session: session.clone(),
                continue_last: *r#continue,
                model: model.clone(),
                agent: agent.clone(),
                new_session_id: None,
                submission_id: None,
            },
            *format,
        ));
    }
    match front_end {
        FrontEnd::Terminal => {
            let runtime =
                tokio.block_on(runtime::UiRuntime::new(cwd)).map_err(|err| err.to_string())?;
            tui::run(&runtime, tokio.handle()).map_err(|err| err.to_string())
        }
        FrontEnd::Headless(_) => Err("headless command was not routed through the daemon".into()),
    }
}
