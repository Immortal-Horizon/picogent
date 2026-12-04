//! Picogent: the product.
//!
//! One binary, two front ends. The terminal interface and the headless
//! commands are two views of one runtime, not two programs with two wirings:
//! they differ in what they do with the runtime, never in how it was built.
//!
//! The pieces are:
//!
//! - [`cli`] — the command tree, and the choice of front end.
//! - [`runtime`] — the wiring every front end shares.
//! - [`commands`] — the headless commands.
//! - [`tui`] — the terminal interface.
//! - [`settings`] — interface preferences, resolved from the config file once.
//! - [`theme`] — the product's theme, which the interface renders.

pub mod cli;
pub mod commands;
pub mod config_model;
pub mod credential_store;
pub mod daemon;
pub mod egress_broker;
pub mod identity;
pub mod paths;
pub mod runtime;
pub mod scheduled_tasks;
pub mod settings;
pub mod theme;
pub mod tui;
#[cfg(target_os = "linux")]
mod worker_executor;
mod worker_sandbox;

use cli::Cli;
use runtime::{FrontEnd, Runtime};

/// Builds the runtime, then hands it to the front end the arguments select.
///
/// The one place the two front ends are told apart. Everything else — the
/// configuration, the store, the tools, the skills — is shared, so a setting
/// that reaches one reaches both.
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
    // One async runtime and one product runtime for the whole process. The
    // terminal interface used to build its own and the headless commands built
    // another, which is how the two ended up disagreeing about the tool set.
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
        Some(cli::Commands::DaemonStart {}) => return tokio.block_on(daemon::start()),
        Some(cli::Commands::DaemonStop {}) => return tokio.block_on(daemon::stop()),
        Some(cli::Commands::DaemonStatus {}) => return tokio.block_on(daemon::status()),
        Some(cli::Commands::Schedule { command: cli::ScheduleCommands::Reload {} }) => {
            return tokio.block_on(daemon::schedule_reload());
        }
        Some(cli::Commands::Schedule { command: cli::ScheduleCommands::Status {} }) => {
            return tokio.block_on(daemon::schedule_status());
        }
        Some(cli::Commands::InternalDaemon {}) => return tokio.block_on(daemon::serve()),
        _ => {}
    }

    tokio.block_on(daemon::ensure_running())?;

    let front_end = args.front_end();
    let cwd = args.cwd()?;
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
            updates.push(("defaultAgent".to_string(), serde_json::json!(agent)));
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
            },
            *format,
        ));
    }
    match front_end {
        FrontEnd::Terminal => {
            let runtime =
                tokio.block_on(Runtime::new_ui_client(cwd)).map_err(|err| err.to_string())?;
            tui::run(&runtime, tokio.handle()).map_err(|err| err.to_string())
        }
        FrontEnd::Headless(_) => {
            let runtime =
                tokio.block_on(Runtime::new(cwd, front_end)).map_err(|err| err.to_string())?;
            tokio.block_on(commands::run(&runtime, args))
        }
    }
}
