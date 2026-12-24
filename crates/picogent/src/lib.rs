//! User-facing Picogent facade and command dispatcher.

use picogent_config::{config_model, credential_store, extensions, identity, paths};
use picogent_engine::*;

#[cfg(any(target_os = "linux", windows))]
pub mod browser_worker;
mod daemon_control;
mod run_client;
mod voice_models;

use clap::CommandFactory;
pub mod cli;
pub mod commands;

use crate::cli::Cli;
use picogent_engine::runtime::FrontEnd;

fn print_revert_report(report: &neurust::session::RevertReport) {
    match &report.at {
        Some(from) => println!(
            "reverted {} from {from}: {} message(s) and {} part(s) removed",
            report.session, report.removed_messages, report.removed_parts
        ),
        None => println!(
            "emptied {}: {} message(s) and {} part(s) removed",
            report.session, report.removed_messages, report.removed_parts
        ),
    }
    if report.pending_prompts > 0 {
        println!(
            "{} prompt(s) still waiting were composed for the removed transcript; \
             they will run as written",
            report.pending_prompts
        );
    }
    if report.undoable {
        println!(
            "this can be taken back with `picogent undo {}` until something else is sent",
            report.session
        );
    } else {
        println!(
            "warning: once you send anything else, this cannot be taken back — \
             right now you can still run `picogent undo {}`",
            report.session
        );
    }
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
/// assert!(matches!(args.front_end(), picogent_engine::runtime::FrontEnd::Terminal));
/// # Ok(())
/// # }
/// ```
pub fn dispatch(args: Cli) -> Result<(), String> {
    if let Some(cli::Commands::Completion { shell }) = &args.command {
        let shell = match shell {
            cli::CompletionShell::Bash => clap_complete::Shell::Bash,
            cli::CompletionShell::Elvish => clap_complete::Shell::Elvish,
            cli::CompletionShell::Fish => clap_complete::Shell::Fish,
            cli::CompletionShell::PowerShell => clap_complete::Shell::PowerShell,
            cli::CompletionShell::Zsh => clap_complete::Shell::Zsh,
        };
        std::thread::Builder::new()
            .name("picogent-completion".into())
            .stack_size(8 * 1024 * 1024)
            .spawn(move || {
                let mut command = Cli::command();
                let mut output = Vec::new();
                clap_complete::generate(shell, &mut command, "picogent", &mut output);
                use std::io::Write;
                match std::io::stdout().write_all(&output) {
                    Ok(()) => Ok(()),
                    Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
                    Err(error) => Err(format!("cannot write completion script: {error}")),
                }
            })
            .map_err(|error| format!("cannot start completion generator: {error}"))?
            .join()
            .map_err(|_| "completion generation failed".to_string())??;
        return Ok(());
    }
    // The UI has a local Tokio runtime for IPC and rendering. Agent execution
    // and workspace state remain owned by the per-user daemon.
    let mut runtime_builder = tokio::runtime::Builder::new_multi_thread();
    runtime_builder.enable_all();
    if matches!(args.command, Some(cli::Commands::InternalDaemon { .. })) {
        // Workspace runtime construction and tool registration run on daemon
        // Tokio workers. Their initialization stack exceeds Tokio's small
        // Windows default, so give daemon workers a bounded, larger stack.
        runtime_builder.thread_stack_size(8 * 1024 * 1024);
    }
    let tokio =
        runtime_builder.build().map_err(|err| format!("cannot start the async runtime: {err}"))?;

    match &args.command {
        Some(cli::Commands::Version {}) => {
            println!("picogent {} (rust, edition 2024)", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Some(cli::Commands::Init { manifest, dry_run, json }) => {
            let policy = tokio.block_on(daemon_control::ensure_running_endpoint_policy())?;
            return run_project_init(&args, &tokio, policy, *manifest, *dry_run, *json);
        }
        Some(cli::Commands::Context { command }) => {
            let policy = tokio.block_on(daemon_control::ensure_running_endpoint_policy())?;
            return run_context_command(&args, &tokio, policy, command);
        }
        Some(cli::Commands::Worktree { reference, path, detach }) => {
            return create_worktree(&args.cwd()?, reference, path.as_deref(), *detach);
        }
        Some(cli::Commands::Serve {}) => return tokio.block_on(daemon::serve()),
        Some(cli::Commands::SystemServe {}) => return tokio.block_on(daemon::serve_system()),
        Some(cli::Commands::CredentialBroker {}) => {
            return tokio.block_on(daemon::serve_credential_broker());
        }
        Some(cli::Commands::Acp {}) => {
            let policy = tokio.block_on(daemon_control::ensure_running_endpoint_policy())?;
            let snapshots: picogent_acp::ConfigSnapshotProvider =
                std::sync::Arc::new(|workspace| {
                    let identity = picogent_config::identity::identity();
                    let snapshot = picogent_config::config_model::ConfigWalk::client_snapshot(
                        &identity, workspace,
                    )?;
                    serde_json::to_value(snapshot).map(Some).map_err(|error| error.to_string())
                });
            return tokio.block_on(picogent_acp::serve_with_ipc_and_config(
                std::sync::Arc::new(daemon_ipc(policy)),
                snapshots,
            ));
        }
        Some(cli::Commands::DaemonStart {}) => return tokio.block_on(daemon_control::start()),
        Some(cli::Commands::DaemonStop {}) => {
            let policy = daemon_endpoint_policy_from_env()?;
            return tokio.block_on(daemon_control::stop(daemon_ipc(policy)));
        }
        Some(cli::Commands::DaemonStatus {}) => {
            let policy = daemon_endpoint_policy_from_env()?;
            return tokio.block_on(daemon_control::status(daemon_ipc(policy)));
        }
        Some(cli::Commands::Doctor { format }) => {
            let workspace = args.cwd()?;
            let client =
                workspace_client(&workspace, picogent_client::DaemonEndpointPolicy::Automatic);
            let report = tokio.block_on(doctor_report(&workspace, &client));
            match format {
                cli::DoctorFormat::Json => println!(
                    "{}",
                    serde_json::to_string_pretty(&report)
                        .map_err(|error| format!("cannot encode doctor report: {error}"))?
                ),
                cli::DoctorFormat::Table => {
                    for check in report["checks"].as_array().into_iter().flatten() {
                        println!(
                            "[{}] {}: {}",
                            check["status"].as_str().unwrap_or("unknown"),
                            check["name"].as_str().unwrap_or("check"),
                            check["detail"].as_str().unwrap_or("no details")
                        );
                    }
                }
            }
            if report["ok"].as_bool() != Some(true) {
                return Err("doctor found one or more errors".into());
            }
            return Ok(());
        }
        Some(cli::Commands::Voice { command: cli::VoiceCommands::Setup(setup) }) => {
            let workspace = args.cwd()?;
            let mut updates = Vec::new();
            if setup.download.contains(&cli::VoiceDownloadModelArg::WhisperTinyEn)
                && (setup.stt_encoder.is_some()
                    || setup.stt_decoder.is_some()
                    || setup.stt_tokens.is_some())
            {
                return Err("choose either a curated Whisper download or manual STT paths".into());
            }
            if setup.download.contains(&cli::VoiceDownloadModelArg::SileroVad)
                && setup.vad_model.is_some()
            {
                return Err("choose either a curated Silero VAD download or --vad-model".into());
            }
            if !setup.download.is_empty() {
                updates.extend(tokio.block_on(voice_models::install(&setup.download, setup.yes))?);
            }
            let stt_paths =
                [setup.stt_encoder.as_ref(), setup.stt_decoder.as_ref(), setup.stt_tokens.as_ref()];
            if stt_paths.iter().any(Option::is_some) {
                for (key, path) in [
                    ("extensions.picogent.voice.stt.encoder", setup.stt_encoder.as_ref()),
                    ("extensions.picogent.voice.stt.decoder", setup.stt_decoder.as_ref()),
                    ("extensions.picogent.voice.stt.tokens", setup.stt_tokens.as_ref()),
                ] {
                    if let Some(path) = path {
                        let canonical = canonical_model_file(path)?;
                        let bytes = std::fs::metadata(&canonical)
                            .map_err(|error| {
                                format!("cannot inspect {}: {error}", canonical.display())
                            })?
                            .len();
                        println!("STT {key}: {} ({bytes} bytes)", canonical.display());
                        updates.push((
                            key.to_string(),
                            serde_json::Value::String(canonical.display().to_string()),
                        ));
                    }
                }
                updates.push((
                    "extensions.picogent.voice.stt.language".into(),
                    serde_json::Value::String(setup.language.clone()),
                ));
            }
            for (key, path) in [
                ("extensions.picogent.voice.tts.model", setup.tts_model.as_ref()),
                ("extensions.picogent.voice.tts.tokens", setup.tts_tokens.as_ref()),
                ("extensions.picogent.voice.tts.lexicon", setup.tts_lexicon.as_ref()),
            ] {
                if let Some(path) = path {
                    let canonical = canonical_model_file(path)?;
                    let bytes = std::fs::metadata(&canonical)
                        .map_err(|error| {
                            format!("cannot inspect {}: {error}", canonical.display())
                        })?
                        .len();
                    println!("TTS {key}: {} ({bytes} bytes)", canonical.display());
                    updates.push((
                        key.to_string(),
                        serde_json::Value::String(canonical.display().to_string()),
                    ));
                }
            }
            if let Some(path) = &setup.tts_dict_dir {
                let canonical = canonical_model_dir(path)?;
                println!("TTS phoneme dictionary: {}", canonical.display());
                updates.push((
                    "extensions.picogent.voice.tts.dict_dir".into(),
                    serde_json::Value::String(canonical.display().to_string()),
                ));
            }
            if let Some(speaker_id) = setup.tts_speaker_id {
                updates.push((
                    "extensions.picogent.voice.tts.speaker_id".into(),
                    serde_json::Value::Number(speaker_id.into()),
                ));
            }
            if let Some(path) = &setup.vad_model {
                let canonical = canonical_model_file(path)?;
                let bytes = std::fs::metadata(&canonical)
                    .map_err(|error| format!("cannot inspect {}: {error}", canonical.display()))?
                    .len();
                println!("VAD model: {} ({bytes} bytes)", canonical.display());
                updates.push((
                    "extensions.picogent.voice.vad.model".into(),
                    serde_json::Value::String(canonical.display().to_string()),
                ));
            }
            if updates.is_empty() {
                println!(
                    "No model paths supplied. Pass --stt-encoder, --stt-decoder, and --stt-tokens; optional VITS paths use --tts-model and --tts-tokens, and Silero VAD uses --vad-model."
                );
                println!(
                    "No model downloads are performed by this command. Review each model's license before using it."
                );
                return Ok(());
            }
            let policy = tokio.block_on(daemon_control::ensure_running_endpoint_policy())?;
            let client = workspace_client(&workspace, policy);
            let result = tokio
                .block_on(client.set_config_many(config_model::ConfigArea::Global, updates))?;
            println!("local voice model paths saved to user config and reloaded");
            println!("build Picogent with `--features voice-sherpa` to enable local inference");
            if let Some(warnings) = result.get("warnings").and_then(serde_json::Value::as_array) {
                for warning in warnings {
                    eprintln!("warning: {warning}");
                }
            }
            return Ok(());
        }
        Some(cli::Commands::Voice { command: cli::VoiceCommands::Models {} }) => {
            println!("{}", voice_models::catalog_text());
            return Ok(());
        }
        Some(cli::Commands::Voice { command: cli::VoiceCommands::Status { format, verify } }) => {
            let workspace = args.cwd()?;
            let policy = tokio.block_on(daemon_control::ensure_running_endpoint_policy())?;
            let client = workspace_client(&workspace, policy);
            let snapshot = tokio.block_on(client.config_snapshot())?;
            let voice = snapshot
                .get("tree")
                .and_then(|tree| tree.pointer("/extensions/picogent/voice"))
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            let mut report = voice_models::status_report(&voice, cfg!(feature = "voice-sherpa"));
            voice_models::add_audio_device_probe(
                &mut report,
                &picogent_audio::probe_default_devices(),
            );
            if *verify {
                report["verification"] = picogent_tui::verify_voice_models(&voice);
                report["audio_verification"] = voice_models::verify_audio_devices();
            }
            match format {
                cli::VoiceStatusFormat::Json => println!(
                    "{}",
                    serde_json::to_string_pretty(&report).map_err(|error| error.to_string())?
                ),
                cli::VoiceStatusFormat::Table => print!("{}", voice_models::status_text(&report)),
            }
            return Ok(());
        }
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
            command: cli::ExtensionCommands::TrustKey { key_id, public_key, local },
        }) => {
            let store = extension_store(&args.cwd()?, *local)?;
            extensions::trust_key(&store, key_id, public_key)?;
            println!(
                "trusted extension publisher key `{key_id}` in {} scope",
                if *local { "workspace" } else { "user" }
            );
            return Ok(());
        }
        Some(cli::Commands::Extensions {
            command: cli::ExtensionCommands::Install { source, commit, local },
        }) => {
            let workspace = args.cwd()?;
            let store = extension_store(&workspace, *local)?;
            let installed = if let Some(commit) = commit {
                extensions::install_git(source, commit, &store)?
            } else {
                let path = std::path::PathBuf::from(source);
                let path = if path.is_absolute() { path } else { workspace.join(path) };
                extensions::install_local(&path, &store)?
            };
            println!(
                "installed extension {} v{} at {}{} (not activated)",
                installed.id,
                installed.version,
                installed.path.display(),
                installed.source.as_ref().map_or_else(String::new, |source| {
                    format!(" from {} @ {}", source.url, source.commit)
                })
            );
            return Ok(());
        }
        Some(cli::Commands::Extensions {
            command: cli::ExtensionCommands::Check { id, commit, local },
        }) => {
            let store = extension_store(&args.cwd()?, *local)?;
            let check = extensions::check_git_update(&store, id, commit)?;
            let state = if check.changed { "update available" } else { "already current" };
            println!(
                "{}: {state} ({} v{} -> {} v{}, source {})",
                check.id,
                check.current_commit,
                check.current_version,
                check.candidate_commit,
                check.candidate_version,
                check.source
            );
            return Ok(());
        }
        Some(cli::Commands::Extensions {
            command: cli::ExtensionCommands::Update { id, commit, local },
        }) => {
            let store = extension_store(&args.cwd()?, *local)?;
            let updated = extensions::update_git(&store, id, commit)?;
            println!(
                "updated extension {} to v{} at {}{} (activation state preserved)",
                updated.id,
                updated.version,
                updated.path.display(),
                updated.source.as_ref().map_or_else(String::new, |source| {
                    format!(" from {} @ {}", source.url, source.commit)
                })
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
                    let resources = if item.enabled_resources.is_empty() {
                        "none".to_owned()
                    } else {
                        item.enabled_resources
                            .iter()
                            .map(|kind| kind.as_str())
                            .collect::<Vec<_>>()
                            .join(",")
                    };
                    println!(
                        "{}\tv{}\t{state} [{resources}]\t{}{}",
                        item.id,
                        item.version,
                        item.path.display(),
                        item.source.as_ref().map_or_else(String::new, |source| {
                            format!("\tgit {} @ {}", source.url, source.commit)
                        })
                    );
                }
            }
            return Ok(());
        }
        Some(cli::Commands::Extensions { command: cli::ExtensionCommands::Show { id, local } }) => {
            let store = extension_store(&args.cwd()?, *local)?;
            println!("{}", extensions::inspect_installed(&store, id)?);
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
            command: cli::ExtensionCommands::Enable { id, local, resource },
        }) => {
            let store = extension_store(&args.cwd()?, *local)?;
            if let Some(resource) = resource {
                extensions::set_installed_resource_enabled(
                    &store,
                    id,
                    resource.engine_kind(),
                    true,
                )?;
                println!(
                    "enabled `{}` resources for {id}; run `picogent config --reload` to activate them",
                    resource.engine_kind().as_str()
                );
            } else {
                extensions::enable_installed(&store, id)?;
                println!("enabled extension {id}; run `picogent config --reload` to activate it");
            }
            return Ok(());
        }
        Some(cli::Commands::Extensions {
            command: cli::ExtensionCommands::Disable { id, local, resource },
        }) => {
            let store = extension_store(&args.cwd()?, *local)?;
            if let Some(resource) = resource {
                extensions::set_installed_resource_enabled(
                    &store,
                    id,
                    resource.engine_kind(),
                    false,
                )?;
                println!(
                    "disabled `{}` resources for {id}; run `picogent config --reload` to apply the change",
                    resource.engine_kind().as_str()
                );
            } else {
                extensions::disable_installed(&store, id)?;
                println!(
                    "disabled extension {id}; run `picogent config --reload` to deactivate it"
                );
            }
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
            let policy = tokio.block_on(daemon_control::ensure_running_endpoint_policy())?;
            let client = scheduler_client(policy);
            let source = read_task_source()?;
            let result = tokio.block_on(client.reload_schedules(&source))?;
            println!(
                "activated task configuration generation {} ({} enabled tasks)",
                result.generation, result.enabled_tasks
            );
            warn_hardlink_override_tasks(&result.hardlink_override_tasks);
            return Ok(());
        }
        Some(cli::Commands::Schedule { command: cli::ScheduleCommands::Status {} }) => {
            let policy = tokio.block_on(daemon_control::ensure_running_endpoint_policy())?;
            let client = scheduler_client(policy);
            let source = read_task_source()?;
            let status = tokio.block_on(client.schedule_status(&source))?;
            print_schedule_status(status)?;
            return Ok(());
        }
        Some(cli::Commands::InternalDaemon { exit_on_stdin_close }) => {
            return tokio.block_on(daemon::serve_owned(*exit_on_stdin_close));
        }
        _ => {}
    }

    let endpoint_policy = tokio.block_on(daemon_control::ensure_running_endpoint_policy())?;

    let front_end = args.front_end();
    let cwd = args.cwd()?;
    if let Some(cli::Commands::Models { query, refresh, source, provider, format }) = &args.command
    {
        let client = workspace_client(&cwd, endpoint_policy);
        return run_model_discovery(
            &tokio,
            &client,
            &query.join(" "),
            *refresh,
            *source,
            provider.as_deref(),
            *format,
        );
    }
    if let Some(cli::Commands::Provider { command }) = &args.command {
        return run_provider_command(&tokio, &cwd, endpoint_policy, command);
    }
    if let Some(cli::Commands::Extensions { command }) = &args.command {
        let Some((id, tool, local, grant)) = (match command {
            cli::ExtensionCommands::Grant { id, tool, local } => Some((id, tool, *local, true)),
            cli::ExtensionCommands::Revoke { id, tool, local } => Some((id, tool, *local, false)),
            _ => None,
        }) else {
            return Ok(());
        };
        let store = extension_store(&cwd, local)?;
        let tool_name = extensions::installed_command_tool_name(&store, id, tool)?;
        let client = workspace_client(&cwd, endpoint_policy);
        let result = tokio.block_on(client.set_command_tool_permission(&tool_name, grant))?;
        let changed = result["changed"].as_bool().unwrap_or(false);
        let resource = result["resource"].as_str().unwrap_or("unknown executable");
        match (grant, changed) {
            (true, true) => println!(
                "saved exact permission for `{tool_name}` to execute `{resource}`; network access still requires its own permission"
            ),
            (true, false) => println!("exact permission for `{tool_name}` is already saved"),
            (false, true) => println!(
                "revoked saved permission for `{tool_name}` at `{resource}`; configured rules may still allow it"
            ),
            (false, false) => println!(
                "no saved permission for `{tool_name}` at `{resource}`; configured rules may still allow it"
            ),
        }
        return Ok(());
    }
    if let Some(cli::Commands::Review { target, session, model, format }) = &args.command {
        let scope = target.join(" ").trim().to_owned();
        let text = if scope.is_empty() {
            "Review the current workspace changes for correctness, security, and regressions. Inspect relevant files and report severity-ordered findings with precise paths and line numbers. Do not modify files."
                .to_owned()
        } else {
            format!(
                "Review the requested scope `{scope}` for correctness, security, and regressions. Inspect relevant files and report severity-ordered findings with precise paths and line numbers. Do not modify files."
            )
        };
        return tokio.block_on(run_client::run(
            &cwd,
            "auto",
            std::sync::Arc::new(daemon_ipc(endpoint_policy)),
            picogent_client::protocol::RunRequest {
                text,
                session: session.clone(),
                continue_last: false,
                model: model.clone(),
                agent: Some("review".to_owned()),
                new_session_id: None,
                submission_id: None,
            },
            *format,
        ));
    }
    if let Some(cli::Commands::Mcp { command }) = &args.command {
        let client = workspace_client(&cwd, endpoint_policy);
        match command {
            cli::McpCommands::Auth { command } => {
                return run_mcp_oauth_command(command, &cwd, endpoint_policy, &tokio);
            }
            cli::McpCommands::Status { format } => {
                let status = tokio.block_on(client.mcp_status(None))?;
                match format {
                    cli::DoctorFormat::Json => println!(
                        "{}",
                        serde_json::to_string_pretty(&status)
                            .map_err(|error| format!("cannot encode MCP status: {error}"))?
                    ),
                    _ => print_mcp_status(&status),
                }
            }
            cli::McpCommands::Reconnect { server, format } => {
                let result = tokio.block_on(client.reconnect_mcp(server))?;
                match format {
                    cli::DoctorFormat::Json => println!(
                        "{}",
                        serde_json::to_string_pretty(&result).map_err(|error| format!(
                            "cannot encode MCP reconnect result: {error}"
                        ))?
                    ),
                    _ => {
                        let name = mcp_text(result["server"].as_str().unwrap_or(server), 96);
                        let state = result["status"].as_str().unwrap_or("unknown");
                        let tools = result["tools"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(serde_json::Value::as_str)
                            .map(|tool| mcp_text(tool, 96))
                            .collect::<Vec<_>>();
                        println!("{name}: {state}");
                        if !tools.is_empty() {
                            println!("  tools: {}", tools.join(", "));
                        }
                        if let Some(failure) = result["failure"].as_str() {
                            println!("  error: {}", mcp_text(failure, 240));
                        }
                    }
                }
            }
            cli::McpCommands::AddStdio { name, command, cwd: working_directory, args, local } => {
                let area = if *local {
                    config_model::ConfigArea::Project
                } else {
                    config_model::ConfigArea::Global
                };
                let mut argv = Vec::with_capacity(args.len() + 1);
                argv.push(command.clone());
                argv.extend(args.iter().cloned());
                tokio.block_on(client.add_mcp_stdio(
                    name,
                    &argv,
                    working_directory.as_deref(),
                    area,
                ))?;
                println!(
                    "added MCP server `{name}` as disabled; run `picogent mcp enable {name}` to review and start it"
                );
            }
            cli::McpCommands::AddHttp { name, url, client_metadata_url, local } => {
                let area = if *local {
                    config_model::ConfigArea::Project
                } else {
                    config_model::ConfigArea::Global
                };
                tokio.block_on(client.add_mcp_http(
                    name,
                    url,
                    client_metadata_url.as_deref(),
                    area,
                ))?;
                println!(
                    "added remote MCP server `{name}` as disabled; configure per-tool egress, then run `picogent mcp enable {name}` to connect"
                );
            }
            cli::McpCommands::Remove { server, local } => {
                let area = if *local {
                    config_model::ConfigArea::Project
                } else {
                    config_model::ConfigArea::Global
                };
                tokio.block_on(client.remove_mcp(server, area))?;
                println!("removed MCP server `{server}` and reloaded workspace config");
            }
            cli::McpCommands::Egress { command } => match command {
                cli::McpEgressCommands::Set { server, tool, destinations, local } => {
                    let destinations = destinations
                        .iter()
                        .map(|destination| config_model::parse_mcp_destination(destination))
                        .collect::<Result<Vec<_>, _>>()?;
                    let area = if *local {
                        config_model::ConfigArea::Project
                    } else {
                        config_model::ConfigArea::Global
                    };
                    tokio.block_on(client.set_mcp_tool_egress(
                        server,
                        tool,
                        Some(&destinations),
                        area,
                    ))?;
                    println!(
                        "updated egress destinations for MCP tool `{server}/{tool}`; each call still requires permission"
                    );
                }
                cli::McpEgressCommands::Clear { server, tool, local } => {
                    let area = if *local {
                        config_model::ConfigArea::Project
                    } else {
                        config_model::ConfigArea::Global
                    };
                    tokio.block_on(client.set_mcp_tool_egress(server, tool, None, area))?;
                    println!(
                        "cleared egress destinations for MCP tool `{server}/{tool}` and reloaded config"
                    );
                }
            },
            cli::McpCommands::Enable { server, local }
            | cli::McpCommands::Disable { server, local } => {
                let enabled = matches!(command, cli::McpCommands::Enable { .. });
                let area = if *local {
                    config_model::ConfigArea::Project
                } else {
                    config_model::ConfigArea::Global
                };
                let result = tokio.block_on(client.set_mcp_enabled(server, area, enabled))?;
                let failed = result["activation"]["failed"].as_array();
                if enabled {
                    if let Some(reason) = failed
                        .and_then(|entries| {
                            entries.iter().find(|entry| entry[0].as_str() == Some(server))
                        })
                        .and_then(|entry| entry[1].as_str())
                    {
                        println!(
                            "enabled MCP server `{server}`, but it failed to connect: {reason}"
                        );
                    } else {
                        println!("enabled MCP server `{server}` and reloaded workspace config");
                    }
                } else {
                    println!("disabled MCP server `{server}` and stopped it on config reload");
                }
            }
        }
        return Ok(());
    }
    if let Some(cli::Commands::Workspace { command }) = &args.command {
        let client = workspace_client(&cwd, endpoint_policy);
        let response = match command {
            cli::WorkspaceCommands::Revoke {} => tokio.block_on(client.revoke_workspace())?,
            cli::WorkspaceCommands::Restore {} => tokio.block_on(client.restore_workspace())?,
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
    if let Some(cli::Commands::Sessions { limit, pinned, format }) = &args.command {
        let client = workspace_client(&cwd, endpoint_policy);
        let mut sessions = tokio.block_on(client.sessions(*limit))?;
        if *pinned {
            sessions.retain(|session| session.pinned);
        }
        return commands::sessions::list_rows(&sessions, *format);
    }
    if let Some(cli::Commands::Session { id, format }) = &args.command {
        let client = workspace_client(&cwd, endpoint_policy).attach_session(id.clone());
        let session = tokio.block_on(client.read())?;
        return commands::sessions::show_data(&session, *format);
    }
    if let Some(cli::Commands::Export { id, format, output }) = &args.command {
        let client = workspace_client(&cwd, endpoint_policy).attach_session(id.clone());
        let transcript = tokio.block_on(client.read())?;
        let format = match format {
            cli::ExportFormat::Json => picogent_app_client::session_artifacts::ExportFormat::Json,
            cli::ExportFormat::Markdown => {
                picogent_app_client::session_artifacts::ExportFormat::Markdown
            }
        };
        let content = picogent_app_client::session_artifacts::render_export(&transcript, format)?;
        if let Some(path) = output {
            let path = if path.is_absolute() { path.clone() } else { cwd.join(path) };
            std::fs::write(&path, content).map_err(|error| {
                format!("could not write session export to {}: {error}", path.display())
            })?;
            println!("session export written to {}", path.display());
        } else {
            print!("{content}");
        }
        return Ok(());
    }
    if let Some(cli::Commands::Share { id, format, output, no_redact }) = &args.command {
        let (format_name, client_format) = match format {
            cli::ShareFormat::Html => {
                ("html", picogent_app_client::session_artifacts::ShareFormat::Html)
            }
            cli::ShareFormat::Json => {
                ("json", picogent_app_client::session_artifacts::ShareFormat::Json)
            }
        };
        let client = workspace_client(&cwd, endpoint_policy).attach_session(id.clone());
        let transcript = tokio.block_on(client.read())?;
        let content = picogent_app_client::session_artifacts::render_share(
            &transcript,
            client_format,
            !no_redact,
        )?;
        let output =
            output.clone().unwrap_or_else(|| cwd.join(format!("session-{id}-share.{format_name}")));
        let output = if output.is_absolute() { output } else { cwd.join(output) };
        std::fs::write(&output, content).map_err(|error| {
            format!("could not write session share to {}: {error}", output.display())
        })?;
        println!("session share written to {}", output.display());
        if *no_redact {
            eprintln!(
                "warning: secret redaction was disabled; inspect the artifact carefully before sharing"
            );
        } else {
            eprintln!(
                "warning: secret detection is best effort; inspect the artifact before sharing"
            );
        }
        return Ok(());
    }
    if let Some(cli::Commands::Replay { id, after, format }) = &args.command {
        let session = workspace_client(&cwd, endpoint_policy).attach_session(id.clone());
        let page = tokio.block_on(session.replay(*after))?;
        return commands::sessions::replay_data(id, *after, &page, *format);
    }
    if let Some(cli::Commands::Fork { id, at }) = &args.command {
        let session = workspace_client(&cwd, endpoint_policy).attach_session(id.clone());
        let fork = tokio.block_on(session.fork(at.as_deref()))?;
        println!("{}", fork.id());
        return Ok(());
    }
    if let Some(cli::Commands::Revert { id, from }) = &args.command {
        let session = workspace_client(&cwd, endpoint_policy).attach_session(id.clone());
        let report: neurust::session::RevertReport = serde_json::from_value(
            tokio.block_on(session.mutate("revert", serde_json::json!({"from": from})))?,
        )
        .map_err(|error| format!("invalid revert response: {error}"))?;
        print_revert_report(&report);
        return Ok(());
    }
    if let Some(cli::Commands::Undo { id }) = &args.command {
        let session = workspace_client(&cwd, endpoint_policy).attach_session(id.clone());
        let report: neurust::session::UndoReport = serde_json::from_value(
            tokio.block_on(session.mutate("undo_revert", serde_json::Value::Null))?,
        )
        .map_err(|error| format!("invalid undo response: {error}"))?;
        println!(
            "restored {} message(s) and {} part(s) back in {}",
            report.restored_messages, report.restored_parts, report.session
        );
        return Ok(());
    }
    if let Some(cli::Commands::Rename { id, title }) = &args.command {
        let session = workspace_client(&cwd, endpoint_policy).attach_session(id.clone());
        let renamed = tokio.block_on(session.rename(title))?;
        println!("{} · {}", renamed.id, renamed.title.as_deref().unwrap_or("(untitled)"));
        return Ok(());
    }
    if let Some(cli::Commands::Pin { id, unpin }) = &args.command {
        let pinned = !unpin;
        let session = workspace_client(&cwd, endpoint_policy).attach_session(id.clone());
        tokio.block_on(session.set_pinned(pinned))?;
        println!("{} session {id}", if pinned { "pinned" } else { "unpinned" });
        return Ok(());
    }
    if let Some(cli::Commands::Stats { days, all, format }) = &args.command {
        let client = workspace_client(&cwd, endpoint_policy);
        let report = tokio.block_on(client.usage_report_scope(*days as usize, *all))?;
        let report: commands::ops::UsageReport = serde_json::from_value(report)
            .map_err(|error| format!("invalid usage report from daemon: {error}"))?;
        return commands::ops::print_stats_report(&report, *days, *format);
    }
    if let Some(cli::Commands::Tasks { id }) = &args.command {
        let session = workspace_client(&cwd, endpoint_policy).attach_session(id.clone());
        let children = tokio.block_on(session.delegations())?;
        return commands::ops::print_delegations(id, &children);
    }
    if let Some(cli::Commands::Agent {
        command:
            Some(cli::AgentCommands::Create {
                id,
                system_prompt,
                description,
                model,
                subagent,
                local,
                disabled_tools,
            }),
        ..
    }) = &args.command
    {
        let client = workspace_client(&cwd, endpoint_policy);
        let agent = agent_profile_value(
            id,
            system_prompt,
            description.as_deref(),
            model.as_deref(),
            *subagent,
            disabled_tools,
        )?;
        let existing = tokio.block_on(client.configured_agents())?;
        if existing
            .iter()
            .any(|agent| agent.get("id").and_then(serde_json::Value::as_str) == Some(id))
        {
            return Err(format!("agent `{id}` already exists; choose a new id"));
        }
        tokio.block_on(
            client.set_config_many(agent_config_area(*local), vec![(format!("agent.{id}"), agent)]),
        )?;
        if *local {
            println!("created workspace agent `{id}` and activated it for future turns");
        } else {
            println!("created user agent `{id}` and activated it for future turns");
        }
        return Ok(());
    }
    if let Some(cli::Commands::Agent {
        command:
            Some(cli::AgentCommands::Update {
                id,
                system_prompt,
                description,
                model,
                mode,
                disabled_tools,
                enabled_tools,
                local,
            }),
        ..
    }) = &args.command
    {
        validate_agent_profile_id(id)?;
        let client = workspace_client(&cwd, endpoint_policy);
        let existing = tokio.block_on(client.configured_agents())?;
        require_configured_agent(&existing, id)?;
        let updates = agent_profile_updates(
            id,
            system_prompt.as_deref(),
            description.as_deref(),
            model.as_deref(),
            *mode,
            disabled_tools,
            enabled_tools,
        )?;
        let area = agent_config_area(*local);
        tokio.block_on(client.set_config_many(area, updates))?;
        println!("updated agent `{id}` and activated it for future turns");
        return Ok(());
    }
    if let Some(cli::Commands::Agent {
        command: Some(cli::AgentCommands::Delete { id, local }),
        ..
    }) = &args.command
    {
        validate_agent_profile_id(id)?;
        let client = workspace_client(&cwd, endpoint_policy);
        let existing = tokio.block_on(client.configured_agents())?;
        require_configured_agent(&existing, id)?;
        let area = agent_config_area(*local);
        tokio.block_on(client.remove_config(area, &format!("agent.{id}")))?;
        println!(
            "removed agent profile `{id}` from {} config",
            if *local { "workspace" } else { "user" }
        );
        return Ok(());
    }
    if let Some(cli::Commands::Agent { command: None, id, list, format }) = &args.command {
        let client = workspace_client(&cwd, endpoint_policy);
        let agents = tokio.block_on(client.configured_agents())?;
        return commands::print_agents(&agents, id.clone(), *list, *format);
    }
    if let Some(cli::Commands::Config { reload, agent, model, show }) = &args.command {
        let client = workspace_client(&cwd, endpoint_policy);
        if *reload {
            let response = tokio.block_on(client.reload_report())?;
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
            let snapshot = tokio.block_on(client.config_snapshot())?;
            snapshot.get("tree").cloned().ok_or("daemon omitted configuration tree")?
        } else {
            let response = tokio
                .block_on(client.set_config_many(config_model::ConfigArea::Global, updates))?;
            response["snapshot"]["tree"].clone()
        };
        if *show {
            println!("{}", serde_json::to_string_pretty(&tree).map_err(|error| error.to_string())?);
        }
        return Ok(());
    }
    if let Some(cli::Commands::Credentials { command }) = &args.command {
        let client = workspace_client(&cwd, endpoint_policy);
        return match command {
            cli::CredentialCommands::Status {} => {
                let status = tokio.block_on(client.credential_backend_status())?;
                println!(
                    "provider credential backend: {}",
                    status["backend"].as_str().unwrap_or("unknown")
                );
                Ok(())
            }
            cli::CredentialCommands::Backend { backend } => {
                let backend = match backend {
                    cli::CredentialBackend::Config => credential_store::Backend::Config,
                    cli::CredentialBackend::Keyring => credential_store::Backend::Keyring,
                };
                let status = tokio.block_on(client.set_credential_backend(backend))?;
                println!(
                    "provider credential backend: {}",
                    status["backend"].as_str().unwrap_or("unknown")
                );
                Ok(())
            }
            cli::CredentialCommands::Migrate {} => {
                let migrated = tokio.block_on(client.migrate_credentials())?;
                println!("migrated {migrated} provider credential(s) to the OS keyring");
                Ok(())
            }
            cli::CredentialCommands::Chatgpt { command } => {
                run_chatgpt_auth_command(command, &cwd, endpoint_policy, &tokio)
            }
            cli::CredentialCommands::ChatgptBackgroundUsage { action } => {
                let allow = matches!(action, cli::ChatgptBackgroundUsageAction::Allow);
                if allow && !confirm_chatgpt_background_usage()? {
                    println!("scheduled ChatGPT plan use remains disabled");
                    return Ok(());
                }
                let key = "extensions.picogent.security.allow_chatgpt_plan_background_usage";
                let client = workspace_client(&cwd, endpoint_policy);
                tokio.block_on(client.set_config_many(
                    config_model::ConfigArea::Global,
                    vec![(key.to_owned(), serde_json::json!(allow))],
                ))?;
                println!(
                    "scheduled ChatGPT plan use {}",
                    if allow { "allowed by user policy" } else { "disabled" }
                );
                Ok(())
            }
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
        return tokio.block_on(run_client::run(
            &cwd,
            mode,
            std::sync::Arc::new(daemon_ipc(endpoint_policy)),
            picogent_client::protocol::RunRequest {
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
            let endpoint_policy = tokio
                .block_on(daemon_control::ensure_running_endpoint_policy())
                .map_err(|error| format!("cannot start or select the Picogent daemon: {error}"))?;
            let runtime = tokio
                .block_on(picogent_tui::runtime::UiRuntime::with_ipc(
                    cwd,
                    std::sync::Arc::new(daemon_ipc(endpoint_policy)),
                ))
                .map_err(|err| err.to_string())?;
            picogent_tui::tui::run(&runtime, tokio.handle()).map_err(|err| err.to_string())
        }
        FrontEnd::Headless(_) => Err("headless command was not routed through the daemon".into()),
    }
}

async fn doctor_report(
    workspace: &std::path::Path,
    client: &picogent_app_client::WorkspaceClient,
) -> serde_json::Value {
    let mut checks = Vec::new();
    let canonical_workspace = match std::fs::canonicalize(workspace) {
        Ok(path) if path.is_dir() => {
            checks.push(serde_json::json!({
                "name": "workspace",
                "status": "ok",
                "detail": path.display().to_string(),
            }));
            Some(path)
        }
        Ok(path) => {
            checks.push(serde_json::json!({
                "name": "workspace",
                "status": "error",
                "detail": format!("{} is not a directory", path.display()),
            }));
            None
        }
        Err(error) => {
            checks.push(serde_json::json!({
                "name": "workspace",
                "status": "error",
                "detail": format!("cannot resolve workspace: {error}"),
            }));
            None
        }
    };

    if let Some(workspace) = canonical_workspace.as_deref() {
        match config_model::ConfigWalk::load_client(&identity::identity(), workspace) {
            Ok(config) => checks.push(serde_json::json!({
                "name": "config",
                "status": "ok",
                "detail": format!(
                    "{} config layers; credential backend: {:?}",
                    config.layers.len(), config.credential_backend
                ),
            })),
            Err(error) => checks.push(serde_json::json!({
                "name": "config",
                "status": "error",
                "detail": error,
            })),
        }
    }

    match client.health().await {
        Ok(health) => {
            let kind = if health.data["system_service"].as_bool() == Some(true) {
                "system"
            } else {
                "per-user"
            };
            checks.push(serde_json::json!({
                "name": "daemon",
                "status": "ok",
                "detail": format!("{kind} daemon reachable (pid {})", health.pid),
            }));
            if health.data["worker_sandbox_available"].as_bool() == Some(true) {
                checks.push(serde_json::json!({
                    "name": "worker_sandbox",
                    "status": "ok",
                    "detail": "verified worker sandbox is available",
                }));
            } else {
                checks.push(serde_json::json!({
                    "name": "worker_sandbox",
                    "status": "warning",
                    "detail": health.data["worker_sandbox_warning"]
                        .as_str()
                        .unwrap_or("verified worker sandbox is unavailable"),
                }));
            }
        }
        Err(error) => checks.push(serde_json::json!({
            "name": "daemon",
            "status": "error",
            "detail": error,
        })),
    }

    let ok = checks.iter().all(|check| check["status"] != "error");
    serde_json::json!({ "ok": ok, "checks": checks })
}

fn run_model_discovery(
    tokio: &tokio::runtime::Runtime,
    client: &picogent_app_client::WorkspaceClient,
    query: &str,
    refresh: bool,
    source: cli::ModelSource,
    provider: Option<&str>,
    format: cli::DoctorFormat,
) -> Result<(), String> {
    if refresh && !matches!(source, cli::ModelSource::Catalog) {
        return Err("--refresh is only supported for the public catalog source".into());
    }
    let terms = query_terms(query);
    let (records, heading) = match source {
        cli::ModelSource::Catalog => {
            let catalog = if refresh {
                let response = tokio.block_on(client.refresh_catalog())?;
                serde_json::from_value::<neurust::catalog::Catalog>(response["catalog"].clone())
                    .map_err(|error| format!("daemon returned an invalid model catalog: {error}"))?
            } else {
                let cache_dir = picogent_config::identity::identity().paths().cache_dir.clone();
                neurust::catalog::Catalog::load_cached(&cache_dir, 86_400)
            };
            let records = catalog
                .all_models()
                .into_iter()
                .filter(|(entry, _)| provider.is_none_or(|id| entry.id == id))
                .filter_map(|(entry, model)| {
                    let mut fields =
                        vec![entry.id.as_str(), entry.name.as_str(), model.id.as_str()];
                    fields.push(model.name.as_str());
                    if model.tools {
                        fields.push("tools");
                    }
                    if model.reasoning {
                        fields.push("reasoning");
                    }
                    if model.attachment {
                        fields.push("images");
                    }
                    if !matches_terms(&fields, &terms) {
                        return None;
                    }
                    Some(serde_json::json!({
                        "id": format!("{}/{}", entry.id, model.id),
                        "provider": entry.id,
                        "model": model.id,
                        "name": model.name,
                        "tools": model.tools,
                        "reasoning": model.reasoning,
                        "images": model.attachment,
                        "context": model.limit.and_then(|limit| limit.ctx),
                    }))
                })
                .collect::<Vec<_>>();
            (records, format!("public catalog {}", catalog.generated))
        }
        cli::ModelSource::Local => {
            let result = tokio.block_on(client.local_models(provider))?;
            let records = result
                .get("providers")
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
                .flat_map(|entry| {
                    let provider_id =
                        entry.get("id").and_then(serde_json::Value::as_str).unwrap_or("unknown");
                    if let Some(error) = entry.get("error").and_then(serde_json::Value::as_str) {
                        return if matches_terms(&[provider_id, error], &terms) {
                            vec![serde_json::json!({"provider": provider_id, "error": error})]
                        } else {
                            Vec::new()
                        };
                    }
                    entry
                        .get("models")
                        .and_then(serde_json::Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(|model| model.as_str())
                        .filter(|model| matches_terms(&[provider_id, model], &terms))
                        .map(|model| {
                            serde_json::json!({
                                "id": format!("{provider_id}/{model}"),
                                "provider": provider_id,
                                "model": model,
                            })
                        })
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>();
            (records, "configured local providers".to_string())
        }
        cli::ModelSource::Chatgpt => {
            let models = tokio.block_on(client.chatgpt_models())?;
            let records = models
                .into_iter()
                .filter(|model| matches_terms(&[model.slug.as_str(), model.name.as_str()], &terms))
                .map(|model| {
                    serde_json::json!({
                        "id": format!("openai/{}", model.slug),
                        "provider": "openai",
                        "model": model.slug,
                        "name": model.name,
                    })
                })
                .collect::<Vec<_>>();
            (records, "ChatGPT account models".to_string())
        }
    };

    if matches!(format, cli::DoctorFormat::Json) {
        println!(
            "{}",
            serde_json::to_string_pretty(&records)
                .map_err(|error| format!("cannot encode model list: {error}"))?
        );
        return Ok(());
    }
    println!("{} model(s) · {heading}", records.len());
    for record in records.iter().take(50) {
        let id = record.get("id").and_then(serde_json::Value::as_str).unwrap_or("?");
        if let Some(error) = record.get("error").and_then(serde_json::Value::as_str) {
            println!("{id}: {error}");
            continue;
        }
        let mut details = Vec::new();
        if record.get("tools").and_then(serde_json::Value::as_bool) == Some(true) {
            details.push("tools");
        }
        if record.get("reasoning").and_then(serde_json::Value::as_bool) == Some(true) {
            details.push("reasoning");
        }
        if record.get("images").and_then(serde_json::Value::as_bool) == Some(true) {
            details.push("images");
        }
        let name = record.get("name").and_then(serde_json::Value::as_str).unwrap_or("");
        let context = record
            .get("context")
            .and_then(serde_json::Value::as_u64)
            .map(|value| format!("{}K context", value / 1024));
        if !name.is_empty() && name != id.rsplit('/').next().unwrap_or(id) {
            details.push(name);
        }
        if let Some(context) = context.as_deref() {
            details.push(context);
        }
        if details.is_empty() {
            println!("{id}");
        } else {
            println!("{id} · {}", details.join(", "));
        }
    }
    if records.len() > 50 {
        println!("… and {} more; refine the query", records.len() - 50);
    }
    Ok(())
}

fn query_terms(query: &str) -> Vec<String> {
    query.split_whitespace().map(|term| term.to_lowercase()).collect()
}

fn matches_terms(fields: &[&str], terms: &[String]) -> bool {
    terms.iter().all(|term| fields.iter().any(|field| field.to_lowercase().contains(term)))
}

fn scheduler_client(policy: picogent_client::DaemonEndpointPolicy) -> picogent_client::UserClient {
    picogent_client::UserClient::new(daemon_ipc(policy))
}

fn daemon_ipc(policy: picogent_client::DaemonEndpointPolicy) -> picogent_client::IpcClient {
    #[cfg(unix)]
    let ipc = picogent_client::IpcClient::new(
        picogent_config::paths::state_dir().join("runtime").join("daemon.sock"),
        Some(picogent_config::paths::system_socket_path()),
        policy,
    );
    #[cfg(windows)]
    let ipc = {
        use std::hash::{Hash, Hasher};

        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        picogent_config::paths::state_dir().hash(&mut hasher);
        let pipe = format!(r"\\.\pipe\picogent-{:016x}", hasher.finish());
        picogent_client::IpcClient::new(pipe, None, policy)
    };
    #[cfg(not(any(unix, windows)))]
    let ipc = picogent_client::IpcClient::new(
        "daemon.sock",
        None,
        picogent_client::DaemonEndpointPolicy::PerUser,
    );
    ipc
}

fn daemon_endpoint_policy_from_env() -> Result<picogent_client::DaemonEndpointPolicy, String> {
    let value = std::env::var("PICOGENT_DAEMON_ENDPOINT");
    match value.as_deref() {
        Ok(value) => daemon_endpoint_policy(value),
        Err(std::env::VarError::NotPresent) => Ok(picogent_client::DaemonEndpointPolicy::Automatic),
        Err(error) => Err(format!("cannot read PICOGENT_DAEMON_ENDPOINT: {error}")),
    }
}

fn daemon_endpoint_policy(value: &str) -> Result<picogent_client::DaemonEndpointPolicy, String> {
    match value {
        "auto" => Ok(picogent_client::DaemonEndpointPolicy::Automatic),
        "user" => Ok(picogent_client::DaemonEndpointPolicy::PerUser),
        "system" => {
            #[cfg(windows)]
            return Err("system daemon endpoint selection is not supported on Windows".into());
            #[cfg(not(windows))]
            return Ok(picogent_client::DaemonEndpointPolicy::System);
        }
        value => Err(format!(
            "invalid PICOGENT_DAEMON_ENDPOINT `{value}` (expected auto, user, or system)"
        )),
    }
}

fn workspace_client(
    workspace: impl Into<std::path::PathBuf>,
    policy: picogent_client::DaemonEndpointPolicy,
) -> picogent_app_client::WorkspaceClient {
    picogent_app_client::WorkspaceClient::with_ipc(
        workspace,
        std::sync::Arc::new(daemon_ipc(policy)),
    )
}

fn read_task_source() -> Result<String, String> {
    use std::io::Read;

    const MAX_TASK_SOURCE_BYTES: u64 = 1024 * 1024;
    let path = picogent_config::identity::identity().paths().config_dir.join("tasks.toml");
    let entry = match std::fs::symlink_metadata(&path) {
        Ok(entry) => entry,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(String::new()),
        Err(error) => return Err(format!("cannot inspect {}: {error}", path.display())),
    };
    let target = if entry.file_type().is_symlink() {
        std::fs::metadata(&path)
            .map_err(|error| format!("cannot resolve {}: {error}", path.display()))?
    } else {
        entry
    };
    if !target.is_file() {
        return Err(format!("{} must be a regular file", path.display()));
    }
    let file = std::fs::File::open(&path)
        .map_err(|error| format!("cannot open {}: {error}", path.display()))?;
    let mut source = String::new();
    file.take(MAX_TASK_SOURCE_BYTES + 1)
        .read_to_string(&mut source)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    if source.len() as u64 > MAX_TASK_SOURCE_BYTES {
        return Err(format!("{} exceeds the 1 MiB limit", path.display()));
    }
    Ok(source)
}

fn print_schedule_status(status: picogent_client::ScheduleStatus) -> Result<(), String> {
    println!(
        "task configuration generation {} ({} enabled tasks)",
        status.generation, status.enabled_tasks
    );
    if !status.verified_worker_backend_available {
        let reason = status
            .worker_backend_error
            .as_deref()
            .unwrap_or("required sandbox controls are unavailable");
        println!("warning: scheduled AI execution is unavailable; runs fail closed ({reason})");
    }
    if status.reload_required {
        println!(
            "tasks.toml has unapplied changes; run `picogent schedule reload` to activate them"
        );
    }
    for task in status.tasks {
        let enabled = if task.enabled { "enabled" } else { "disabled" };
        let next = task
            .next_fire_utc_ms
            .and_then(chrono::DateTime::<chrono::Utc>::from_timestamp_millis)
            .map(|time| time.to_rfc3339())
            .unwrap_or_else(|| "none".to_owned());
        println!("  {}: {enabled}; {} ({}); next {next}", task.id, task.cron, task.timezone);
        for warning in
            [task.platform_profile_warning, task.openbsd_profile_warning].into_iter().flatten()
        {
            println!("    warning: {warning}");
        }
    }
    for run in status.recent_runs {
        let occurrence =
            chrono::DateTime::<chrono::Utc>::from_timestamp_millis(run.occurrence_utc_ms)
                .map(|time| time.to_rfc3339())
                .unwrap_or_else(|| "unknown time".to_owned());
        println!("  run {}: {} at {occurrence}", run.task_id, run.state);
        if let Some(error) = run.error {
            println!("    {error}");
        }
    }
    warn_hardlink_override_tasks(&status.hardlink_override_tasks);
    if let Some(error) = status.candidate_error {
        return Err(format!("task configuration candidate: {error}"));
    }
    if let Some(error) = status.last_error {
        return Err(format!("task configuration error: {error}"));
    }
    Ok(())
}

fn warn_hardlink_override_tasks(task_ids: &[String]) {
    if !task_ids.is_empty() {
        eprintln!(
            "warning: tasks {task_ids:?} allow writes through workspace hard links; they may modify data reachable outside their workspace"
        );
    }
}

fn create_worktree(
    workspace: &std::path::Path,
    reference: &str,
    requested_path: Option<&std::path::Path>,
    detach: bool,
) -> Result<(), String> {
    let reference = reference.trim();
    if reference.is_empty()
        || reference.len() > 256
        || reference.starts_with('-')
        || reference.chars().any(char::is_control)
    {
        return Err(
            "worktree reference must be 1–256 non-control characters and cannot start with `-`"
                .into(),
        );
    }
    let root_output = std::process::Command::new("git")
        .arg("-C")
        .arg(workspace)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .map_err(|error| format!("cannot run git: {error}"))?;
    if !root_output.status.success() {
        return Err(format!("not a Git repository: {}", bounded_process_text(&root_output.stderr)));
    }
    let root =
        std::path::PathBuf::from(String::from_utf8_lossy(&root_output.stdout).trim().to_owned());
    if !root.is_dir() {
        return Err("Git returned a repository root that is not a directory".into());
    }
    let destination = requested_path.map_or_else(
        || {
            let name = root.file_name().and_then(|value| value.to_str()).unwrap_or("repository");
            root.parent()
                .unwrap_or(&root)
                .join(format!("{name}-picogent-{}", worktree_slug(reference)))
        },
        |path| {
            if path.is_absolute() { path.to_path_buf() } else { root.join(path) }
        },
    );
    if std::fs::symlink_metadata(&destination).is_ok() {
        return Err(format!("worktree destination already exists: {}", destination.display()));
    }
    if !destination.parent().is_some_and(std::path::Path::is_dir) {
        return Err(format!(
            "worktree destination parent does not exist: {}",
            destination.parent().unwrap_or(&destination).display()
        ));
    }

    let mut command = std::process::Command::new("git");
    command.arg("-C").arg(&root).arg("worktree").arg("add");
    if detach {
        command.arg("--detach");
    }
    let output = command.arg(&destination).arg(reference).output().map_err(|error| {
        format!("cannot create Git worktree at {}: {error}", destination.display())
    })?;
    if !output.status.success() {
        return Err(format!(
            "git worktree add failed: {}",
            bounded_process_text(if output.stderr.is_empty() {
                &output.stdout
            } else {
                &output.stderr
            })
        ));
    }
    println!(
        "created {} worktree at {} for {}",
        if detach { "detached" } else { "branch" },
        destination.display(),
        reference
    );
    Ok(())
}

fn worktree_slug(reference: &str) -> String {
    let mut slug = String::new();
    for character in reference.chars() {
        if character.is_ascii_alphanumeric() {
            slug.push(character.to_ascii_lowercase());
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
        if slug.len() >= 64 {
            break;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.is_empty() { "worktree".into() } else { slug }
}

fn bounded_process_text(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let text = text.trim().replace(['\r', '\n'], " ");
    text.chars().take(512).collect()
}

fn run_provider_command(
    tokio: &tokio::runtime::Runtime,
    workspace: &std::path::Path,
    endpoint_policy: picogent_client::DaemonEndpointPolicy,
    command: &cli::ProviderCommands,
) -> Result<(), String> {
    use std::io::IsTerminal;

    let client = workspace_client(workspace, endpoint_policy);
    match command {
        cli::ProviderCommands::List { format } => {
            let snapshot = tokio.block_on(client.config_snapshot())?;
            let tree = snapshot.get("tree").ok_or("daemon omitted configuration tree")?;
            let records = provider_records(tree);
            if matches!(format, cli::DoctorFormat::Json) {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&records)
                        .map_err(|error| format!("cannot encode provider list: {error}"))?
                );
            } else if records.is_empty() {
                println!("no provider profiles are configured");
            } else {
                for record in records {
                    let id = record["id"].as_str().unwrap_or("?");
                    let api = record["api"].as_str().unwrap_or("unknown");
                    let enabled = if record["enabled"].as_bool().unwrap_or(false) {
                        "enabled"
                    } else {
                        "disabled"
                    };
                    let secrets = if record["secrets"].as_bool().unwrap_or(false) {
                        "credentials configured"
                    } else {
                        "no credentials"
                    };
                    println!("{id}: {api} · {enabled} · {secrets}");
                }
            }
            Ok(())
        }
        cli::ProviderCommands::Health { format } => {
            let report = tokio.block_on(client.provider_health())?;
            if matches!(format, cli::DoctorFormat::Json) {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report)
                        .map_err(|error| format!("cannot encode provider health: {error}"))?
                );
            } else {
                let providers = report
                    .get("providers")
                    .and_then(serde_json::Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                if providers.is_empty() {
                    println!("no providers are configured");
                } else {
                    for provider in providers {
                        let id =
                            provider.get("id").and_then(serde_json::Value::as_str).unwrap_or("?");
                        let status = provider
                            .get("status")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("unknown");
                        let endpoint = provider
                            .get("endpoint")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("unknown");
                        let credential = if provider
                            .get("credential_present")
                            .and_then(serde_json::Value::as_bool)
                            == Some(true)
                        {
                            "credential"
                        } else {
                            "no credential"
                        };
                        println!("{id}: {status} · {endpoint} · {credential}");
                        if let Some(error) =
                            provider.get("error").and_then(serde_json::Value::as_str)
                        {
                            println!("  {error}");
                        }
                    }
                }
            }
            Ok(())
        }
        cli::ProviderCommands::Add {
            id,
            api,
            base_url,
            name,
            model,
            api_key_env,
            authorization_env,
            headers,
            local,
            disabled,
        } => {
            validate_provider_id(id)?;
            let base_url = picogent_config::config_model::mcp_http_server_config(base_url)?
                .get("server_url")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| "provider URL validation returned no normalized URL".to_string())?
                .to_string();
            let headers = parse_provider_headers(headers)?;
            let profile = serde_json::json!({
                "api": api.as_str(),
                "base_url": base_url,
                "name": name.as_deref().filter(|value| !value.trim().is_empty()),
                "disabled": *disabled,
                "headers": headers,
            });
            let area = if *local {
                config_model::ConfigArea::Project
            } else {
                config_model::ConfigArea::Global
            };
            let mut updates = vec![(format!("provider.{id}"), profile)];
            if let Some(model) = model {
                validate_provider_model(model)?;
                updates.push(("model".into(), serde_json::json!(format!("{id}/{model}"))));
            }
            tokio.block_on(client.set_config_many(area, updates))?;

            let mut secrets = Vec::new();
            if let Some(environment) = api_key_env {
                secrets.push(("api_key".to_string(), read_provider_secret(environment)?));
            }
            if let Some(environment) = authorization_env {
                secrets
                    .push(("header:Authorization".to_string(), read_provider_secret(environment)?));
            }
            if !secrets.is_empty() {
                tokio.block_on(client.set_provider_secrets(area, id, &secrets))?;
            }
            println!(
                "saved provider `{id}` in {} config{}",
                if *local { "workspace" } else { "user" },
                if secrets.is_empty() { " without credentials" } else { " with credentials" }
            );
            Ok(())
        }
        cli::ProviderCommands::Login { id, local, authorization } => {
            validate_provider_id(id)?;
            if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
                return Err(
                    "provider login requires an interactive terminal; use an environment variable or the TUI for non-interactive setup"
                        .into(),
                );
            }
            let snapshot = tokio.block_on(client.config_snapshot())?;
            if snapshot
                .get("tree")
                .and_then(|tree| tree.get("provider"))
                .and_then(serde_json::Value::as_object)
                .is_none_or(|providers| !providers.contains_key(id))
            {
                return Err(format!("provider {id} is not configured; add its profile first"));
            }
            let secret = prompt_provider_secret(if *authorization {
                "Authorization header value"
            } else {
                "API key"
            })?;
            let field = if *authorization { "header:Authorization" } else { "api_key" };
            let area = if *local {
                config_model::ConfigArea::Project
            } else {
                config_model::ConfigArea::Global
            };
            tokio.block_on(client.set_provider_secrets(
                area,
                id,
                &[(field.to_string(), secret)],
            ))?;
            println!(
                "saved {} credential for provider {} in {} config",
                if *authorization { "Authorization" } else { "API key" },
                id,
                if *local { "workspace" } else { "user" }
            );
            Ok(())
        }
        cli::ProviderCommands::Remove { id, local } => {
            validate_provider_id(id)?;
            let area = if *local {
                config_model::ConfigArea::Project
            } else {
                config_model::ConfigArea::Global
            };
            tokio.block_on(client.remove_config(area, &format!("provider.{id}")))?;
            println!(
                "removed provider `{id}` from {} config",
                if *local { "workspace" } else { "user" }
            );
            Ok(())
        }
    }
}

fn validate_provider_id(id: &str) -> Result<(), String> {
    if id.is_empty()
        || id.len() > 128
        || !id.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err("provider id must use 1–128 ASCII letters, numbers, `-`, or `_`".into());
    }
    Ok(())
}

fn validate_provider_model(model: &str) -> Result<(), String> {
    if model.is_empty() || model.len() > 256 || model.chars().any(char::is_control) {
        return Err("provider model id must be 1–256 non-control characters".into());
    }
    Ok(())
}

fn parse_provider_headers(
    values: &[String],
) -> Result<serde_json::Map<String, serde_json::Value>, String> {
    let mut headers = serde_json::Map::new();
    for value in values {
        let (name, header_value) = value
            .split_once('=')
            .ok_or_else(|| format!("provider header must use NAME=VALUE syntax: {value:?}"))?;
        if name.is_empty()
            || name.len() > 256
            || name.chars().any(char::is_control)
            || header_value.chars().any(char::is_control)
        {
            return Err(
                "provider header names and values must be bounded and free of control characters"
                    .into(),
            );
        }
        if is_sensitive_provider_header(name) {
            return Err(format!(
                "header `{name}` is sensitive; use --api-key-env or --authorization-env"
            ));
        }
        if headers
            .insert(name.to_string(), serde_json::Value::String(header_value.to_string()))
            .is_some()
        {
            return Err(format!("provider header `{name}` was supplied more than once"));
        }
    }
    Ok(headers)
}

fn is_sensitive_provider_header(name: &str) -> bool {
    let lowered = name.to_ascii_lowercase();
    ["auth", "key", "token", "secret", "cookie", "credential"]
        .iter()
        .any(|marker| lowered.contains(marker))
}

fn read_provider_secret(environment: &str) -> Result<String, String> {
    if environment.is_empty()
        || environment.len() > 256
        || !environment.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        return Err(
            "credential environment variable names must use ASCII letters, numbers, and `_`".into(),
        );
    }
    let value = std::env::var(environment)
        .map_err(|_| format!("credential environment variable `{environment}` is not set"))?;
    if value.is_empty() || value.len() > 64 * 1024 || value.chars().any(char::is_control) {
        return Err(format!(
            "credential from `{environment}` is empty, oversized, or contains control characters"
        ));
    }
    Ok(value)
}

fn prompt_provider_secret(label: &str) -> Result<String, String> {
    use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
    use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
    use std::io::{self, IsTerminal, Write};

    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err("provider credential prompt requires an interactive terminal".into());
    }
    let mut secret = String::new();
    print!("{label}: ");
    io::stdout().flush().map_err(|error| format!("cannot display credential prompt: {error}"))?;
    enable_raw_mode().map_err(|error| format!("cannot hide credential input: {error}"))?;
    let result = loop {
        match event::read() {
            Ok(Event::Key(key)) if key.kind == KeyEventKind::Press => match key.code {
                KeyCode::Enter => break Ok(()),
                KeyCode::Esc => break Err("provider credential prompt cancelled".to_owned()),
                KeyCode::Backspace => {
                    secret.pop();
                }
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    break Err("provider credential prompt cancelled".to_owned());
                }
                KeyCode::Char(character) if !character.is_control() => {
                    if secret.len() >= 64 * 1024 {
                        break Err("provider credential exceeds the 64 KiB limit".to_owned());
                    }
                    secret.push(character);
                }
                _ => {}
            },
            Ok(_) => {}
            Err(error) => break Err(format!("cannot read provider credential: {error}")),
        }
    };
    let disable_result = disable_raw_mode();
    println!();
    disable_result.map_err(|error| format!("cannot restore terminal input: {error}"))?;
    result?;
    if secret.is_empty() || secret.chars().any(char::is_control) {
        return Err("provider credential cannot be empty or contain control characters".into());
    }
    Ok(secret)
}

fn provider_records(tree: &serde_json::Value) -> Vec<serde_json::Value> {
    tree.get("provider")
        .and_then(serde_json::Value::as_object)
        .into_iter()
        .flatten()
        .map(|(id, provider)| {
            let presence = provider.get("_picogentSecretPresence");
            serde_json::json!({
                "id": id,
                "name": provider.get("name").cloned().unwrap_or(serde_json::Value::Null),
                "api": provider.get("api").cloned().unwrap_or(serde_json::Value::Null),
                "base_url": provider.get("base_url").cloned().unwrap_or(serde_json::Value::Null),
                "enabled": !provider.get("disabled").and_then(serde_json::Value::as_bool).unwrap_or(false),
                "secrets": presence.is_some_and(|value| {
                    ["api_key", "authorization", "other_headers"]
                        .iter()
                        .any(|field| value.get(*field).and_then(serde_json::Value::as_bool) == Some(true))
                }),
            })
        })
        .collect()
}

fn run_mcp_oauth_command(
    command: &cli::McpAuthCommands,
    workspace: &std::path::Path,
    endpoint_policy: picogent_client::DaemonEndpointPolicy,
    tokio: &tokio::runtime::Runtime,
) -> Result<(), String> {
    let identity = identity::identity();
    let config_dir = identity.paths().config_dir.clone();
    let backend = credential_store::backend(&config_dir)?;
    let config = config_model::ConfigWalk::load_client(&identity, workspace)?.structured;
    let client = workspace_client(workspace, endpoint_policy);
    match command {
        cli::McpAuthCommands::Connect { server } => {
            let server_config = config
                .mcp
                .get(server)
                .ok_or_else(|| format!("remote MCP server `{server}` is not configured"))?;
            let server_url = server_config
                .server_url
                .as_deref()
                .ok_or_else(|| format!("MCP server `{server}` is not a remote HTTP server"))?;
            let client_metadata_url = server_config.oauth_client_metadata_url.as_deref();
            tokio.block_on(async {
                if client.is_system_daemon().await? {
                    return Err(
                        "remote MCP OAuth is disabled in shared system-daemon mode; use a per-user daemon"
                            .into(),
                    );
                }
                let profile = mcp_oauth::connect(
                    &config_dir,
                    backend,
                    server,
                    workspace,
                    server_url,
                    client_metadata_url,
                    confirm_mcp_oauth_origin,
                )
                .await?;
                client.set_config(
                    config_model::ConfigArea::Project,
                    &format!("mcp.{server}.oauth_enabled"),
                    serde_json::json!(true),
                )
                .await?;
                println!(
                    "Saved OAuth credentials for MCP server `{server}` ({} scopes)",
                    profile.scopes.len()
                );
                Ok(())
            })
        }
        cli::McpAuthCommands::Status { server } => {
            let server_config = config
                .mcp
                .get(server)
                .ok_or_else(|| format!("MCP server `{server}` is not configured"))?;
            let server_url = server_config
                .server_url
                .as_deref()
                .ok_or_else(|| format!("MCP server `{server}` is not a remote HTTP server"))?;
            match mcp_oauth_profile::load(&config_dir, backend, server, workspace, server_url)? {
                Some(profile) => {
                    println!("MCP OAuth credentials `{server}`: saved");
                    println!("Issuer: {}", profile.issuer);
                    println!("Expires (Unix): {}", profile.expires_at_unix);
                    println!("Scopes: {}", profile.scopes.join(" "));
                }
                None => println!("MCP OAuth `{server}`: not connected"),
            }
            Ok(())
        }
        cli::McpAuthCommands::Disconnect { server } => {
            tokio.block_on(async {
                if client.is_system_daemon().await? {
                    return Err(
                        "remote MCP OAuth is disabled in shared system-daemon mode; use a per-user daemon"
                            .into(),
                    );
                }
                mcp_oauth_profile::delete(&config_dir, backend, server, workspace)?;
                client.set_config(
                    config_model::ConfigArea::Project,
                    &format!("mcp.{server}.oauth_enabled"),
                    serde_json::json!(false),
                )
                .await?;
                Ok::<(), String>(())
            })?;
            println!("Removed MCP OAuth credentials for `{server}` in this workspace");
            Ok(())
        }
    }
}

fn confirm_mcp_oauth_origin(origin: &str) -> Result<bool, String> {
    use std::io::{BufRead, IsTerminal, Write};
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Err("MCP OAuth host approval requires an interactive terminal".into());
    }
    println!("MCP OAuth will contact this origin during sign-in: {origin}");
    print!("Allow this origin for this sign-in? [y/N] ");
    std::io::stdout()
        .flush()
        .map_err(|error| format!("cannot display OAuth host approval: {error}"))?;
    let mut answer = String::new();
    std::io::stdin()
        .lock()
        .read_line(&mut answer)
        .map_err(|error| format!("cannot read OAuth host approval: {error}"))?;
    Ok(matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes"))
}

fn run_chatgpt_auth_command(
    command: &cli::ChatgptAuthCommands,
    workspace: &std::path::Path,
    endpoint_policy: picogent_client::DaemonEndpointPolicy,
    tokio: &tokio::runtime::Runtime,
) -> Result<(), String> {
    use cli::ChatgptAuthCommands as AuthCommand;

    let identity = identity::identity();
    let config_dir = identity.paths().config_dir.clone();
    let backend = credential_store::backend(&config_dir)?;
    let client = workspace_client(workspace, endpoint_policy);
    tokio.block_on(async {
        if client.is_system_daemon().await? {
            return Err(
                "ChatGPT Plan sign-in is disabled in shared system-daemon mode; use a per-user daemon"
                    .into(),
            );
        }
        match command {
            AuthCommand::Connect {} => {
                let profile = chatgpt_oauth::connect(&config_dir, backend).await?;
                let key = "extensions.picogent.auth.openai";
                if profile.can_use_chatgpt_plan() {
                    client.set_config(
                        config_model::ConfigArea::Global,
                        key,
                        serde_json::json!("chatgpt"),
                    )
                    .await?;
                    println!("ChatGPT Plan account connected for {}", profile.email.as_deref().unwrap_or(&profile.subject));
                } else {
                    for area in [config_model::ConfigArea::Global, config_model::ConfigArea::Project] {
                        client.remove_config(area, key).await?;
                    }
                    println!("ChatGPT account connected, but ChatGPT Plan use was not granted; provider use remains disabled");
                }
                Ok(())
            }
            AuthCommand::Models {} => {
                let models = chatgpt_oauth::list_models(&config_dir, backend).await?;
                if models.is_empty() {
                    println!("No ChatGPT Plan models are available to this account");
                } else {
                    for model in models {
                        if model.name != model.slug {
                            println!("{} · {}", model.slug, model.name);
                        } else {
                            println!("{}", model.slug);
                        }
                    }
                }
                Ok(())
            }
            AuthCommand::Status {} => {
                let profile = chatgpt_auth::load(&config_dir, backend)?;
                let Some(profile) = profile else {
                    println!("ChatGPT account: not connected");
                    return Ok(());
                };
                let active = config_model::ConfigWalk::load_client(&identity, workspace)?
                    .uses_chatgpt_plan_auth("openai");
                println!("ChatGPT account: {}", profile.email.as_deref().unwrap_or(&profile.subject));
                println!("Plan authorization: {}", if profile.can_use_chatgpt_plan() { "granted" } else { "not granted" });
                println!("Provider mode: {}", if active { "enabled" } else { "disabled" });
                println!("Access token expiry (Unix): {}", profile.expires_at_unix);
                Ok(())
            }
            AuthCommand::Disconnect {} => {
                for area in [config_model::ConfigArea::Global, config_model::ConfigArea::Project] {
                    client.remove_config(area, "extensions.picogent.auth.openai").await?;
                }
                let status = chatgpt_oauth::disconnect(&config_dir, backend).await?;
                match status {
                    chatgpt_oauth::DisconnectStatus::NotConnected => {
                        println!("No local ChatGPT credentials were connected");
                    }
                    chatgpt_oauth::DisconnectStatus::RemoteRevocationConfirmed => {
                        println!("ChatGPT credentials removed and remote authorization revoked");
                    }
                    chatgpt_oauth::DisconnectStatus::RemoteRevocationUnconfirmed => {
                        println!("Local ChatGPT credentials removed, but remote authorization could not be confirmed as revoked");
                        println!("Remove Picogent from your OpenAI account settings if you want to ensure revocation");
                    }
                }
                Ok(())
            }
        }
    })
}

fn confirm_chatgpt_background_usage() -> Result<bool, String> {
    use std::io::{BufRead, Write};

    println!(
        "This setting lets enabled scheduled tasks use your ChatGPT plan connection in the background. OpenAI requires your express consent for background use."
    );
    print!("Allow scheduled ChatGPT plan use? [y/N] ");
    std::io::stdout().flush().map_err(|error| format!("cannot display consent prompt: {error}"))?;
    let mut answer = String::new();
    std::io::stdin()
        .lock()
        .read_line(&mut answer)
        .map_err(|error| format!("cannot read consent: {error}"))?;
    Ok(matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes"))
}

fn run_project_init(
    args: &Cli,
    tokio: &tokio::runtime::Runtime,
    endpoint_policy: picogent_client::DaemonEndpointPolicy,
    manifest_only: bool,
    dry_run: bool,
    json: bool,
) -> Result<(), String> {
    use std::io::{BufRead, Write};

    let workspace = args.cwd()?;
    let client = workspace_client(&workspace, endpoint_policy);
    if manifest_only {
        if dry_run {
            return Err("--manifest and --dry-run cannot be combined".into());
        }
        let manifest = tokio.block_on(client.project_manifest())?;
        if json {
            println!(
                "{}",
                serde_json::to_string_pretty(&manifest)
                    .map_err(|error| format!("cannot encode project manifest: {error}"))?
            );
        } else {
            print_manifest_report(&manifest);
        }
        return Ok(());
    }
    let target = workspace.join("AGENTS.md");
    if target.exists() {
        return Err(format!(
            "{} already exists; edit it directly instead of replacing project instructions",
            target.display()
        ));
    }
    let draft = tokio.block_on(client.project_instruction_draft())?;
    if dry_run {
        if json {
            println!("{}", serde_json::json!({"workspace": workspace, "draft": draft}));
        } else {
            println!("Project instruction draft for {}:\n{draft}", workspace.display());
        }
        return Ok(());
    }
    println!("Project instruction draft for {}:\n", workspace.display());
    println!("{draft}");
    print!("Create AGENTS.md with this content? [y/N] ");
    std::io::stdout().flush().map_err(|error| format!("cannot display confirmation: {error}"))?;
    let mut answer = String::new();
    std::io::stdin()
        .lock()
        .read_line(&mut answer)
        .map_err(|error| format!("cannot read confirmation: {error}"))?;
    if !matches!(answer.trim(), "y" | "Y" | "yes" | "YES") {
        println!("No file written.");
        return Ok(());
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&target)
        .map_err(|error| format!("cannot create {}: {error}", target.display()))?;
    if let Err(error) = file.write_all(draft.as_bytes()) {
        drop(file);
        let _ = std::fs::remove_file(&target);
        return Err(format!("cannot write {}: {error}", target.display()));
    }
    println!("Created {}", target.display());
    Ok(())
}

fn run_context_command(
    args: &Cli,
    tokio: &tokio::runtime::Runtime,
    endpoint_policy: picogent_client::DaemonEndpointPolicy,
    command: &cli::ContextCommands,
) -> Result<(), String> {
    let workspace = args.cwd()?;
    let client = workspace_client(&workspace, endpoint_policy);
    match command {
        cli::ContextCommands::Manifest { json } => {
            let manifest = tokio.block_on(client.project_manifest())?;
            if *json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&manifest)
                        .map_err(|error| format!("cannot encode project manifest: {error}"))?
                );
            } else {
                print_manifest_report(&manifest);
            }
        }
        cli::ContextCommands::Instructions => {
            println!("instruction diagnostics are available in the TUI with /context instructions");
        }
        cli::ContextCommands::Ignores => {
            println!("ignore diagnostics are available in the TUI with /context ignores");
        }
    }
    Ok(())
}

fn print_manifest_report(manifest: &serde_json::Value) {
    println!(
        "project manifest {}\nworkspace: {}\nfiles: {}\nlanguages: {}",
        manifest["schema"].as_str().unwrap_or("unknown"),
        manifest["workspace"].as_str().unwrap_or("unknown"),
        manifest["files"].as_array().map_or(0, Vec::len),
        manifest["languages"]
            .as_array()
            .map(|values| values
                .iter()
                .filter_map(serde_json::Value::as_str)
                .collect::<Vec<_>>()
                .join(", "))
            .unwrap_or_else(|| "none".to_owned())
    );
    for (label, key) in [
        ("instructions", "instruction_files"),
        ("project files", "project_files"),
        ("build", "build_entry_points"),
        ("test", "test_entry_points"),
        ("ignored roots", "ignored_roots"),
    ] {
        let values = manifest[key]
            .as_array()
            .map(|values| {
                values.iter().filter_map(serde_json::Value::as_str).collect::<Vec<_>>().join(", ")
            })
            .unwrap_or_default();
        if !values.is_empty() {
            println!("{label}: {values}");
        }
    }
    if manifest["capped"].as_bool() == Some(true) {
        println!("warning: scan reached its file limit");
    }
}

fn print_mcp_status(status: &serde_json::Value) {
    println!("{}", mcp_status_text(status));
}

fn mcp_status_text(status: &serde_json::Value) -> String {
    let servers = status["configured_servers"].as_array();
    let Some(servers) = servers.filter(|servers| !servers.is_empty()) else {
        return "no MCP servers are configured".into();
    };

    let tools = status["server_tools"].as_array();
    let mut lines = vec![format!("{} MCP server(s) configured", servers.len())];
    for server in servers {
        let name = server["name"].as_str().unwrap_or("unknown server");
        let state = server["status"].as_str().unwrap_or("unknown");
        lines.push(format!("{}: {}", mcp_text(name, 96), mcp_text(state, 32)));
        if let Some(failure) = server["failure"].as_str() {
            lines.push(format!("  error: {}", mcp_text(failure, 240)));
        }
        if state == "connected"
            && let Some(server_tools) =
                tools.into_iter().flatten().find(|entry| entry["server"].as_str() == Some(name))
        {
            let all_tools = server_tools["tools"].as_array().cloned().unwrap_or_default();
            let names = all_tools
                .iter()
                .take(24)
                .filter_map(serde_json::Value::as_str)
                .map(|tool| mcp_text(tool, 96))
                .collect::<Vec<_>>();
            if names.is_empty() {
                lines.push("  no tools exposed".into());
            } else {
                lines.push(format!("  tools: {}", names.join(", ")));
                let omitted = all_tools.len().saturating_sub(names.len());
                if omitted > 0 {
                    lines.push(format!("  … and {omitted} more"));
                }
            }
        }
    }
    for warning in status["warnings"].as_array().into_iter().flatten() {
        let server = mcp_text(warning["server"].as_str().unwrap_or("unknown server"), 96);
        let reason = mcp_text(warning["reason"].as_str().unwrap_or("workspace risk"), 240);
        lines.push(format!("warning: {server} — {reason}"));
    }
    lines.join("\n")
}

fn mcp_text(value: &str, limit: usize) -> String {
    value
        .chars()
        .map(|character| if character.is_control() { ' ' } else { character })
        .take(limit)
        .collect()
}

fn agent_profile_value(
    id: &str,
    system_prompt: &str,
    description: Option<&str>,
    model: Option<&str>,
    subagent: bool,
    disabled_tools: &[String],
) -> Result<serde_json::Value, String> {
    validate_agent_profile_id(id)?;
    if system_prompt.trim().is_empty()
        || system_prompt.len() > 64 * 1024
        || system_prompt.contains('\0')
    {
        return Err("system prompt must be non-empty, contain no NUL, and fit within 64 KiB".into());
    }
    if description.is_some_and(|value| value.len() > 1024 || value.contains('\0')) {
        return Err("agent description must fit within 1 KiB and contain no NUL".into());
    }
    if model.is_some_and(|value| {
        value.trim().is_empty() || value.len() > 256 || !value.contains('/') || value.contains('\0')
    }) {
        return Err("model must be a provider/model reference of at most 256 bytes".into());
    }

    let mut value = serde_json::Map::new();
    value.insert("system".into(), serde_json::Value::String(system_prompt.into()));
    if let Some(description) = description.filter(|value| !value.trim().is_empty()) {
        value.insert("description".into(), serde_json::Value::String(description.trim().into()));
    }
    if let Some(model) = model {
        value.insert("model".into(), serde_json::Value::String(model.trim().into()));
    }
    if subagent {
        value.insert("mode".into(), serde_json::Value::String("subagent".into()));
    }
    let mut tools = serde_json::Map::new();
    for tool in disabled_tools {
        validate_agent_tool_id(tool)?;
        if tools.insert(tool.clone(), serde_json::Value::Bool(false)).is_some() {
            return Err(format!("tool `{tool}` was listed more than once"));
        }
    }
    if !tools.is_empty() {
        value.insert("tools".into(), serde_json::Value::Object(tools));
    }
    Ok(serde_json::Value::Object(value))
}

fn validate_agent_profile_id(id: &str) -> Result<(), String> {
    if id.is_empty()
        || id.len() > 64
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"-_".contains(&byte))
    {
        return Err("agent id must be 1–64 lowercase ASCII letters, numbers, `-`, or `_`".into());
    }
    Ok(())
}

fn validate_agent_tool_id(tool: &str) -> Result<(), String> {
    if tool.is_empty()
        || tool.len() > 128
        || !tool.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"_-:".contains(&byte))
    {
        return Err(format!("invalid tool id `{tool}`"));
    }
    Ok(())
}

fn agent_config_area(local: bool) -> config_model::ConfigArea {
    if local { config_model::ConfigArea::Project } else { config_model::ConfigArea::Global }
}

fn require_configured_agent(agents: &[serde_json::Value], id: &str) -> Result<(), String> {
    let agent = agents
        .iter()
        .find(|agent| agent.get("id").and_then(serde_json::Value::as_str) == Some(id))
        .ok_or_else(|| format!("agent `{id}` is not configured"))?;
    if agent.get("builtin").and_then(serde_json::Value::as_bool).unwrap_or(false) {
        return Err(format!(
            "`{id}` is a built-in profile and cannot be changed with this command"
        ));
    }
    if agent.get("source").is_some_and(|source| !source.is_null()) {
        return Err(format!(
            "`{id}` comes from an agent file or extension; edit that source instead"
        ));
    }
    Ok(())
}

fn agent_profile_updates(
    id: &str,
    system_prompt: Option<&str>,
    description: Option<&str>,
    model: Option<&str>,
    mode: Option<cli::AgentProfileMode>,
    disabled_tools: &[String],
    enabled_tools: &[String],
) -> Result<Vec<(String, serde_json::Value)>, String> {
    validate_agent_profile_id(id)?;
    let mut updates = Vec::new();
    if let Some(prompt) = system_prompt {
        if prompt.trim().is_empty() || prompt.len() > 64 * 1024 || prompt.contains('\0') {
            return Err(
                "system prompt must be non-empty, contain no NUL, and fit within 64 KiB".into()
            );
        }
        updates.push((format!("agent.{id}.system"), serde_json::Value::String(prompt.into())));
    }
    if let Some(description) = description {
        if description.trim().is_empty() || description.len() > 1024 || description.contains('\0') {
            return Err(
                "description must be non-empty, contain no NUL, and fit within 1 KiB".into()
            );
        }
        updates.push((
            format!("agent.{id}.description"),
            serde_json::Value::String(description.trim().into()),
        ));
    }
    if let Some(model) = model {
        if model.trim().is_empty()
            || model.len() > 256
            || !model.contains('/')
            || model.contains('\0')
        {
            return Err("model must be a provider/model reference of at most 256 bytes".into());
        }
        updates.push((format!("agent.{id}.model"), serde_json::Value::String(model.trim().into())));
    }
    if let Some(mode) = mode {
        let mode = match mode {
            cli::AgentProfileMode::Primary => "primary",
            cli::AgentProfileMode::Subagent => "subagent",
        };
        updates.push((format!("agent.{id}.mode"), serde_json::Value::String(mode.into())));
    }

    let mut seen = std::collections::HashSet::new();
    for (tools, enabled) in [(disabled_tools, false), (enabled_tools, true)] {
        for tool in tools {
            validate_agent_tool_id(tool)?;
            if !seen.insert(tool.as_str()) {
                return Err(format!(
                    "tool `{tool}` was listed more than once or both enabled and disabled"
                ));
            }
            updates.push((format!("agent.{id}.tools.{tool}"), serde_json::Value::Bool(enabled)));
        }
    }
    if updates.is_empty() {
        return Err("provide at least one profile field or tool change".into());
    }
    Ok(updates)
}

fn canonical_model_file(path: &std::path::Path) -> Result<std::path::PathBuf, String> {
    let canonical = std::fs::canonicalize(path)
        .map_err(|error| format!("cannot resolve speech model path {}: {error}", path.display()))?;
    if !canonical.is_file() {
        return Err(format!("speech model path is not a file: {}", canonical.display()));
    }
    Ok(canonical)
}

fn canonical_model_dir(path: &std::path::Path) -> Result<std::path::PathBuf, String> {
    let canonical = std::fs::canonicalize(path).map_err(|error| {
        format!("cannot resolve speech model directory {}: {error}", path.display())
    })?;
    if !canonical.is_dir() {
        return Err(format!("speech model path is not a directory: {}", canonical.display()));
    }
    Ok(canonical)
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

#[cfg(test)]
mod agent_profile_tests {
    use super::{
        agent_profile_updates, agent_profile_value, daemon_endpoint_policy, matches_terms,
        mcp_status_text, parse_provider_headers, provider_records, query_terms,
        require_configured_agent, worktree_slug,
    };
    use crate::cli::AgentProfileMode;
    use serde_json::json;

    #[test]
    fn daemon_endpoint_policy_parser_rejects_unsupported_or_ambiguous_values() {
        assert_eq!(
            daemon_endpoint_policy("auto").unwrap(),
            picogent_client::DaemonEndpointPolicy::Automatic
        );
        assert_eq!(
            daemon_endpoint_policy("user").unwrap(),
            picogent_client::DaemonEndpointPolicy::PerUser
        );
        #[cfg(not(windows))]
        assert_eq!(
            daemon_endpoint_policy("system").unwrap(),
            picogent_client::DaemonEndpointPolicy::System
        );
        #[cfg(windows)]
        assert!(daemon_endpoint_policy("system").is_err());
        assert!(daemon_endpoint_policy("typo").is_err());
    }

    #[test]
    fn custom_agent_profiles_include_only_requested_overrides() {
        let profile = agent_profile_value(
            "reviewer",
            "Review for correctness and cite findings.",
            Some("Reviews code changes"),
            Some("local/qwen-coder"),
            true,
            &["write".into(), "shell".into()],
        )
        .expect("profile");
        assert_eq!(profile["system"], "Review for correctness and cite findings.");
        assert_eq!(profile["description"], "Reviews code changes");
        assert_eq!(profile["model"], "local/qwen-coder");
        assert_eq!(profile["mode"], "subagent");
        assert_eq!(profile["tools"]["write"], false);
        assert_eq!(profile["tools"]["shell"], false);
        assert!(profile.get("disabled").is_none());
    }

    #[test]
    fn custom_agent_profiles_reject_bad_ids_and_unbounded_fields() {
        assert!(agent_profile_value("../bad", "prompt", None, None, false, &[]).is_err());
        assert!(agent_profile_value("reviewer", " \n", None, None, false, &[]).is_err());
        assert!(
            agent_profile_value("reviewer", "prompt", None, Some("bad-model"), false, &[]).is_err()
        );
        assert!(
            agent_profile_value("reviewer", "prompt", None, None, false, &["bad tool".into()])
                .is_err()
        );
    }

    #[test]
    fn mcp_status_output_reports_health_tools_and_sanitizes_server_errors() {
        let status = json!({
            "configured_servers": [
                { "name": "docs", "status": "connected" },
                { "name": "broken", "status": "failed", "failure": "closed\nsecret" }
            ],
            "server_tools": [{ "server": "docs", "tools": ["fetch", "search"] }],
            "warnings": [{ "server": "docs", "reason": "hard link risk" }]
        });
        let output = mcp_status_text(&status);
        assert!(output.contains("docs: connected"));
        assert!(output.contains("tools: fetch, search"));
        assert!(output.contains("broken: failed"));
        assert!(output.contains("closed secret"));
        assert!(!output.contains("closed\nsecret"));
        assert!(output.contains("warning: docs — hard link risk"));
    }

    #[test]
    fn profile_updates_write_only_selected_fields_and_tool_flags() {
        let updates = agent_profile_updates(
            "reviewer",
            Some("Inspect changes carefully."),
            None,
            None,
            Some(AgentProfileMode::Primary),
            &["shell".into()],
            &["read".into()],
        )
        .expect("updates");
        assert_eq!(updates.len(), 4);
        assert!(
            updates
                .contains(&("agent.reviewer.system".into(), json!("Inspect changes carefully.")))
        );
        assert!(updates.contains(&("agent.reviewer.mode".into(), json!("primary"))));
        assert!(updates.contains(&("agent.reviewer.tools.shell".into(), json!(false))));
        assert!(updates.contains(&("agent.reviewer.tools.read".into(), json!(true))));
    }

    #[test]
    fn profile_updates_reject_empty_changes_conflicts_and_asset_agents() {
        assert!(agent_profile_updates("reviewer", None, None, None, None, &[], &[]).is_err());
        assert!(
            agent_profile_updates(
                "reviewer",
                None,
                None,
                None,
                None,
                &["read".into()],
                &["read".into()]
            )
            .is_err()
        );
        assert!(
            require_configured_agent(&[json!({"id": "builtin", "builtin": true})], "builtin")
                .is_err()
        );
        assert!(
            require_configured_agent(
                &[json!({"id": "extension", "builtin": false, "source": "asset.md"})],
                "extension"
            )
            .is_err()
        );
    }

    #[test]
    fn model_queries_match_all_terms_case_insensitively() {
        let terms = query_terms("TOOLS images");
        assert!(matches_terms(&["provider", "model", "tools", "images"], &terms));
        assert!(!matches_terms(&["provider", "model", "tools"], &terms));
    }

    #[test]
    fn provider_listing_is_redacted_and_header_parser_rejects_secret_values() {
        let tree = json!({
            "provider": {
                "example": {
                    "api": "openai-compatible",
                    "base_url": "https://example.test/v1",
                    "disabled": false,
                    "_picogentSecretPresence": {"api_key": true}
                }
            }
        });
        let records = provider_records(&tree);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["id"], "example");
        assert_eq!(records[0]["secrets"], true);
        assert!(parse_provider_headers(&["X-Tenant=alpha".into()]).is_ok());
        assert!(parse_provider_headers(&["X-API-Key=secret".into()]).is_err());
    }

    #[test]
    fn worktree_slug_is_bounded_and_filesystem_safe() {
        assert_eq!(worktree_slug("Feature/demo issue"), "feature-demo-issue");
        assert_eq!(worktree_slug("!!!"), "worktree");
        assert!(worktree_slug(&"x".repeat(200)).len() <= 64);
        assert!(!worktree_slug("feature/demo").contains('/'));
    }

    #[test]
    fn worktree_creation_checks_out_reference_and_refuses_existing_destination() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let repository = temp.path().join("repo");
        let destination = temp.path().join("repo-worktree");
        std::fs::create_dir(&repository).expect("repository directory");
        run_git(&repository, &["init", "-b", "main"]);
        run_git(&repository, &["config", "user.name", "Picogent Test"]);
        run_git(&repository, &["config", "user.email", "picogent@example.invalid"]);
        std::fs::write(repository.join("README.md"), "worktree fixture\n").expect("fixture file");
        run_git(&repository, &["add", "README.md"]);
        run_git(&repository, &["commit", "-m", "initial"]);
        run_git(&repository, &["branch", "feature/worktree"]);

        super::create_worktree(&repository, "feature/worktree", Some(&destination), false)
            .expect("branch worktree should be created");
        assert_eq!(
            std::fs::read_to_string(destination.join("README.md"))
                .expect("checked out file")
                .replace("\r\n", "\n"),
            "worktree fixture\n"
        );
        let error =
            super::create_worktree(&repository, "feature/worktree", Some(&destination), false)
                .expect_err("existing destinations must be refused");
        assert!(error.contains("already exists"));
    }

    fn run_git(repository: &std::path::Path, args: &[&str]) {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(repository)
            .args(args)
            .output()
            .expect("git executable");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
