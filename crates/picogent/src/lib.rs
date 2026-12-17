//! User-facing Picogent facade and command dispatcher.

pub use picogent_engine::*;
pub mod runtime {
    pub use picogent_client::runtime::UiRuntime;
    pub use picogent_engine::runtime::*;
}
pub use picogent_tui::tui;

#[cfg(any(target_os = "linux", windows))]
pub mod browser_worker;

use picogent_engine::cli::Cli;
use picogent_engine::runtime::FrontEnd;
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
        Some(cli::Commands::Acp {}) => {
            tokio.block_on(daemon::ensure_running())?;
            return tokio.block_on(picogent_acp::serve());
        }
        Some(cli::Commands::DaemonStart {}) => return tokio.block_on(daemon::start()),
        Some(cli::Commands::DaemonStop {}) => return tokio.block_on(daemon::stop()),
        Some(cli::Commands::DaemonStatus {}) => return tokio.block_on(daemon::status()),
        Some(cli::Commands::Extensions { command: cli::ExtensionCommands::Validate { path } }) => {
            let workspace = args.cwd()?;
            let source = if path.is_absolute() { path.clone() } else { workspace.join(path) };
            let bundle = extensions::validate_local_source(&source)?;
            let member_label =
                if bundle.member_count == 1 { "member file" } else { "member files" };
            println!(
                "valid extension {} v{} ({} {member_label}, {} bytes including manifest)",
                bundle.manifest.id,
                bundle.manifest.version,
                bundle.member_count,
                bundle.total_bytes
            );
            return Ok(());
        }
        Some(cli::Commands::Extensions {
            command: cli::ExtensionCommands::Install { path, local },
        }) => {
            let workspace = args.cwd()?;
            let source = if path.is_absolute() { path.clone() } else { workspace.join(path) };
            let installed =
                extensions::install_local(&source, &extension_store(&workspace, *local)?)?;
            println!(
                "installed extension {} v{} at {} (not activated)",
                installed.id,
                installed.version,
                installed.path.display()
            );
            return Ok(());
        }
        Some(cli::Commands::Extensions { command: cli::ExtensionCommands::List { local } }) => {
            let installed = extensions::list_installed(&extension_store(&args.cwd()?, *local)?)?;
            if installed.is_empty() {
                println!("no extensions installed");
            } else {
                for item in installed {
                    let state = if item.enabled { "enabled" } else { "disabled" };
                    println!("{}\tv{}\t{state}\t{}", item.id, item.version, item.path.display());
                }
            }
            return Ok(());
        }
        Some(cli::Commands::Extensions {
            command: cli::ExtensionCommands::Remove { id, local },
        }) => {
            extensions::remove_installed(&extension_store(&args.cwd()?, *local)?, id)?;
            println!("removed extension {id}");
            return Ok(());
        }
        Some(cli::Commands::Extensions {
            command: cli::ExtensionCommands::Enable { id, local },
        }) => {
            extensions::enable_installed(&extension_store(&args.cwd()?, *local)?, id)?;
            println!("enabled extension {id}; run `picogent config --reload` to activate it");
            return Ok(());
        }
        Some(cli::Commands::Extensions {
            command: cli::ExtensionCommands::Disable { id, local },
        }) => {
            extensions::disable_installed(&extension_store(&args.cwd()?, *local)?, id)?;
            println!("disabled extension {id}; run `picogent config --reload` to deactivate it");
            return Ok(());
        }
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
    if let Some(cli::Commands::Config { reload, agent, model, show }) = &args.command {
        if *reload {
            let response = tokio.block_on(daemon::workspace_config_reload(&cwd))?;
            println!(
                "workspace configuration reloaded ({} tools; {} MCP servers connected; {} removed)",
                response["tools"].as_array().map_or(0, Vec::len),
                response["reconnected"].as_array().map_or(0, Vec::len),
                response["removed"].as_array().map_or(0, Vec::len),
            );
            if let Some(failures) = response["failed"].as_array() {
                for failure in failures {
                    let server = failure.get(0).and_then(serde_json::Value::as_str);
                    let reason = failure.get(1).and_then(serde_json::Value::as_str);
                    if let (Some(server), Some(reason)) = (server, reason) {
                        eprintln!("MCP server `{server}` failed to connect: {reason}");
                    }
                }
            }
            return Ok(());
        }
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

fn extension_store(workspace: &std::path::Path, local: bool) -> Result<std::path::PathBuf, String> {
    if !local {
        return Ok(paths::data_dir().join("extensions"));
    }
    let root = workspace
        .canonicalize()
        .map_err(|error| format!("cannot resolve workspace {}: {error}", workspace.display()))?;
    let store = root.join(".picogent").join("extensions");
    for path in [root.join(".picogent"), store.clone()] {
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_dir() => {}
            Ok(_) => {
                return Err(format!(
                    "workspace extension store component must be a real directory: {}",
                    path.display()
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "cannot inspect workspace extension store {}: {error}",
                    path.display()
                ));
            }
        }
    }
    Ok(store)
}
