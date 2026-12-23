//! Session-scoped admission, inspection, interaction, and mutation operations.

use super::{
    DelegationSessionSummary, DelegationStatus, DelegationSummary, DelegationTokenUsage, UserHost,
    permission_mode, session_permission_mode,
};
use picogent_protocol::{
    CheckOutput, CreateSessionRequest, InteractionAnswer, SessionPromptRequest,
};
pub(super) async fn permission_reply(
    state: &UserHost,
    workspace: &str,
    data: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let id = data
        .get("id")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "permission.reply requires an id".to_string())?;
    let reply = data
        .get("reply")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "permission.reply requires a reply".to_string())?;
    if !matches!(
        reply,
        neurust::permission::REPLY_ONCE
            | neurust::permission::REPLY_ALWAYS
            | neurust::permission::REPLY_REJECT
    ) {
        return Err("permission reply must be once, always, or reject".to_string());
    }
    let runtime = state.runtime(workspace, "terminal").await?;
    runtime.permissions.reply(id, reply.to_string()).await.map_err(|err| err.to_string())?;
    Ok(serde_json::json!({"accepted": true}))
}

pub(super) fn session_in_workspace(
    runtime: &crate::runtime::Runtime,
    session_id: &str,
) -> Result<neurust_store::Session, String> {
    project_session(
        runtime.store.session(session_id).map_err(|err| err.to_string())?,
        &runtime.project,
        session_id,
    )
}

pub(super) fn project_session(
    session: Option<neurust_store::Session>,
    project_id: &str,
    session_id: &str,
) -> Result<neurust_store::Session, String> {
    session
        .filter(|session| session.project_id == project_id)
        .ok_or_else(|| format!("session `{session_id}` not found in this workspace"))
}

pub(super) async fn create_session_in_daemon(
    state: &UserHost,
    workspace: &str,
    mode: &str,
    data: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let request: CreateSessionRequest = serde_json::from_value(data)
        .map_err(|err| format!("invalid session.create data: {err}"))?;
    let default_mode = permission_mode(mode)?;
    let requested_mode =
        request.permission_mode.as_deref().map(session_permission_mode).transpose()?;
    let runtime = state.runtime(workspace, mode).await?;
    for related_session in
        [request.parent_id.as_deref(), request.forked_from.as_deref()].into_iter().flatten()
    {
        session_in_workspace(&runtime, related_session)?;
    }
    let session = runtime
        .manager
        .create(neurust::session::CreateOptions {
            id: None,
            title: request.title,
            agent: request.agent,
            model: request.model,
            parent_id: request.parent_id,
            forked_from: request.forked_from,
            permission_mode: Some(requested_mode.unwrap_or(default_mode)),
        })
        .await
        .map_err(|err| err.to_string())?;
    serde_json::to_value(session).map_err(|err| err.to_string())
}

pub(super) async fn session_plan_in_daemon(
    state: &UserHost,
    workspace: &str,
    mode: &str,
    session_id: &str,
    update: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    let runtime = state.runtime(workspace, mode).await?;
    let session = session_in_workspace(&runtime, session_id)?;
    let key = crate::coding_plan::key(&runtime.project, &session.id);
    if let Some(data) = update {
        let plan: crate::coding_plan::Plan = serde_json::from_value(data)
            .map_err(|error| format!("invalid session plan: {error}"))?;
        plan.validate()?;
        let value = serde_json::to_string(&plan).map_err(|error| error.to_string())?;
        runtime
            .store
            .set_kv(&key, &value)
            .map_err(|error| format!("could not save session plan: {error}"))?;
        return serde_json::to_value(plan).map_err(|error| error.to_string());
    }

    let value = runtime
        .store
        .get_kv(&key)
        .map_err(|error| format!("could not load session plan: {error}"))?;
    match value {
        Some(value) => {
            let plan: crate::coding_plan::Plan = serde_json::from_str(&value)
                .map_err(|error| format!("stored session plan is invalid: {error}"))?;
            plan.validate()?;
            serde_json::to_value(plan).map_err(|error| error.to_string())
        }
        None => Ok(serde_json::Value::Null),
    }
}

pub(super) async fn session_prompt_layers_in_daemon(
    state: &UserHost,
    workspace: &str,
    mode: &str,
    session_id: &str,
    update: Option<serde_json::Value>,
    reset: bool,
) -> Result<serde_json::Value, String> {
    let runtime = state.runtime(workspace, mode).await?;
    session_in_workspace(&runtime, session_id)?;
    if reset {
        runtime
            .manager
            .clear_session_prompt_layers(session_id)
            .await
            .map_err(|error| error.to_string())?;
    } else if let Some(data) = update {
        let layers: neurust::prompt::PromptLayers = serde_json::from_value(data)
            .map_err(|error| format!("invalid session prompt layers: {error}"))?;
        layers.validate().map_err(|error| error.to_string())?;
        runtime
            .manager
            .set_session_prompt_layers(session_id, layers)
            .await
            .map_err(|error| error.to_string())?;
    }
    Ok(crate::prompt_layers::view(&runtime.manager.session_prompt_layers(session_id)))
}

pub(super) async fn session_tasks_in_daemon(
    state: &UserHost,
    workspace: &str,
    mode: &str,
    session_id: &str,
    update: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    let runtime = state.runtime(workspace, mode).await?;
    let session = session_in_workspace(&runtime, session_id)?;
    let key = crate::coding_tasks::key(&runtime.project, &session.id);
    if let Some(data) = update {
        let tasks: crate::coding_tasks::TaskList = serde_json::from_value(data)
            .map_err(|error| format!("invalid session tasks: {error}"))?;
        tasks.validate()?;
        let value = serde_json::to_string(&tasks).map_err(|error| error.to_string())?;
        runtime
            .store
            .set_kv(&key, &value)
            .map_err(|error| format!("could not save session tasks: {error}"))?;
        return serde_json::to_value(tasks).map_err(|error| error.to_string());
    }
    let value = runtime
        .store
        .get_kv(&key)
        .map_err(|error| format!("could not load session tasks: {error}"))?;
    match value {
        Some(value) => {
            let tasks: crate::coding_tasks::TaskList = serde_json::from_str(&value)
                .map_err(|error| format!("stored session tasks are invalid: {error}"))?;
            tasks.validate()?;
            serde_json::to_value(tasks).map_err(|error| error.to_string())
        }
        None => serde_json::to_value(crate::coding_tasks::TaskList::default())
            .map_err(|error| error.to_string()),
    }
}

pub(super) async fn session_shell_egress_in_daemon(
    state: &UserHost,
    workspace: &str,
    mode: &str,
    session_id: &str,
    update: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    let runtime = state.runtime(workspace, mode).await?;
    session_in_workspace(&runtime, session_id)?;
    if let Some(data) = update {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Update {
            destinations: Vec<neurust::tool::NetworkDestination>,
        }
        let Update { mut destinations } = serde_json::from_value(data)
            .map_err(|error| format!("invalid session shell egress list: {error}"))?;
        for destination in &mut destinations {
            destination.host = destination.host.trim().trim_end_matches('.').to_ascii_lowercase();
            let is_ip = destination.host.parse::<std::net::IpAddr>().is_ok();
            let valid_hostname = destination.host.chars().all(|character| {
                character.is_ascii_alphanumeric() || matches!(character, '.' | '-')
            });
            if destination.host.is_empty()
                || (!is_ip && !valid_hostname)
                || destination.host.starts_with('.')
                || destination.host.starts_with('-')
            {
                return Err(format!("invalid shell egress host {:?}", destination.host));
            }
            if destination.port == 0 {
                return Err("shell egress ports must be between 1 and 65535".into());
            }
        }
        destinations
            .sort_by(|left, right| left.host.cmp(&right.host).then(left.port.cmp(&right.port)));
        destinations.dedup();
        runtime
            .store
            .set_session_egress_allowlist(session_id, destinations.clone())
            .map_err(|error| error.to_string())?;
        runtime
            .manager
            .set_session_egress_allowlist(session_id, destinations.clone())
            .await
            .map_err(|error| error.to_string())?;
    }
    let destinations =
        runtime.store.session_egress_allowlist(session_id).map_err(|error| error.to_string())?;
    runtime
        .manager
        .set_session_egress_allowlist(session_id, destinations.clone())
        .await
        .map_err(|error| error.to_string())?;
    serde_json::to_value(destinations).map_err(|error| error.to_string())
}

pub(super) async fn session_sandbox_modes_in_daemon(
    state: &UserHost,
    workspace: &str,
    mode: &str,
    session_id: &str,
    update: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    let runtime = state.runtime(workspace, mode).await?;
    session_in_workspace(&runtime, session_id)?;
    if let Some(data) = update {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Update {
            modes: std::collections::BTreeMap<
                crate::security_policy::SandboxCapability,
                crate::security_policy::SandboxSelection,
            >,
        }
        let Update { modes } = serde_json::from_value(data)
            .map_err(|error| format!("invalid session sandbox modes: {error}"))?;
        let policy = runtime
            .config_walk
            .lock()
            .map_err(|_| "workspace security policy is unavailable".to_string())?
            .effective_security_policy
            .clone();
        for (capability, selection) in &modes {
            policy
                .validate_sandbox_selection(*capability, *selection)
                .map_err(|error| error.to_string())?;
        }
        let modes: std::collections::BTreeMap<_, _> = modes
            .into_iter()
            .map(|(capability, selection)| {
                (
                    capability.as_key().to_owned(),
                    neurust::permission::SandboxSelection {
                        mode: selection.mode.to_neurust(),
                        acknowledged: selection.acknowledged,
                        network_scope: selection
                            .network_scope
                            .map(crate::security_policy::NetworkScope::to_neurust),
                        network_scope_acknowledged: selection.network_scope_acknowledged,
                    },
                )
            })
            .collect();
        runtime
            .store
            .set_session_sandbox_modes(session_id, modes.clone())
            .map_err(|error| error.to_string())?;
        runtime
            .manager
            .set_session_sandbox_modes(session_id, modes)
            .await
            .map_err(|error| error.to_string())?;
    }
    let stored =
        runtime.store.session_sandbox_modes(session_id).map_err(|error| error.to_string())?;
    let modes: std::collections::BTreeMap<_, _> = stored
        .into_iter()
        .map(|(key, selection)| {
            let capability = serde_json::from_value::<crate::security_policy::SandboxCapability>(
                serde_json::Value::String(key.clone()),
            )
            .map_err(|_| format!("stored unknown sandbox capability `{key}`"))?;
            Ok((
                capability,
                crate::security_policy::SandboxSelection {
                    mode: match selection.mode {
                        neurust::permission::SandboxMode::Secure => {
                            crate::security_policy::SandboxMode::Secure
                        }
                        neurust::permission::SandboxMode::Minimal => {
                            crate::security_policy::SandboxMode::Minimal
                        }
                        neurust::permission::SandboxMode::Off => {
                            crate::security_policy::SandboxMode::Off
                        }
                    },
                    acknowledged: selection.acknowledged,
                    network_scope: selection.network_scope.map(|scope| match scope {
                        neurust::permission::NetworkScope::BrokeredDestinations => {
                            crate::security_policy::NetworkScope::BrokeredDestinations
                        }
                        neurust::permission::NetworkScope::DirectPublic => {
                            crate::security_policy::NetworkScope::DirectPublic
                        }
                        neurust::permission::NetworkScope::PrivateOnly => {
                            crate::security_policy::NetworkScope::PrivateOnly
                        }
                        neurust::permission::NetworkScope::Unrestricted => {
                            crate::security_policy::NetworkScope::Unrestricted
                        }
                    }),
                    network_scope_acknowledged: selection.network_scope_acknowledged,
                },
            ))
        })
        .collect::<Result<_, String>>()?;
    serde_json::to_value(modes).map_err(|error| error.to_string())
}

pub(super) async fn session_transcript_in_daemon(
    state: &UserHost,
    workspace: &str,
    mode: &str,
    session_id: &str,
    limit: usize,
    offset: Option<usize>,
) -> Result<serde_json::Value, String> {
    let runtime = state.runtime(workspace, mode).await?;
    let session = session_in_workspace(&runtime, session_id)?;
    let history = match offset {
        Some(offset) => runtime
            .store
            .messages_page_with_parts(session_id, offset, limit)
            .map_err(|err| err.to_string())?,
        None => {
            runtime.store.messages_with_parts(session_id, limit).map_err(|err| err.to_string())?
        }
    };
    let (message_count, part_count) =
        runtime.store.transcript_counts(session_id).map_err(|err| err.to_string())?;
    let messages: Vec<_> = history
        .into_iter()
        .map(|entry| serde_json::json!({"message": entry.message, "parts": entry.parts}))
        .collect();
    Ok(serde_json::json!({
        "session": crate::commands::session_json(&session),
        "messages": messages,
        "message_count": message_count,
        "part_count": part_count,
    }))
}

pub(super) async fn session_export_in_daemon(
    state: &UserHost,
    workspace: &str,
    mode: &str,
    session_id: &str,
    format: &str,
) -> Result<String, String> {
    let format = match format {
        "markdown" => crate::cli::ExportFormat::Markdown,
        "json" => crate::cli::ExportFormat::Json,
        _ => return Err("session export format must be `markdown` or `json`".to_owned()),
    };
    let runtime = state.runtime(workspace, mode).await?;
    session_in_workspace(&runtime, session_id)?;
    let data = crate::commands::sessions::session_data(&runtime, session_id)?;
    crate::commands::sessions::render_export(&data, format)
}

pub(super) async fn session_share_in_daemon(
    state: &UserHost,
    workspace: &str,
    mode: &str,
    session_id: &str,
    format: &str,
    redact: bool,
) -> Result<String, String> {
    let format = match format {
        "html" => crate::cli::ShareFormat::Html,
        "json" => crate::cli::ShareFormat::Json,
        _ => return Err("session share format must be `html` or `json`".to_owned()),
    };
    let runtime = state.runtime(workspace, mode).await?;
    session_in_workspace(&runtime, session_id)?;
    let data = crate::commands::sessions::session_data(&runtime, session_id)?;
    crate::commands::sessions::render_share(&data, format, redact)
}

pub(super) async fn session_inbox_in_daemon(
    state: &UserHost,
    workspace: &str,
    mode: &str,
    session_id: &str,
) -> Result<serde_json::Value, String> {
    let runtime = state.runtime(workspace, mode).await?;
    let session = session_in_workspace(&runtime, session_id)?;
    let items = runtime.manager.inbox(&session.id).map_err(|err| err.to_string())?;
    Ok(serde_json::Value::Array(
        items
            .into_iter()
            .filter(|item| item.is_pending())
            .map(|item| {
                serde_json::json!({
                    "id": item.id,
                    "kind": item.kind,
                    "payload": item.payload,
                    "delivery": item.delivery.as_str(),
                    "enqueued_at": item.enqueued_at,
                })
            })
            .collect(),
    ))
}

pub(super) async fn session_shell_jobs_in_daemon(
    state: &UserHost,
    workspace: &str,
    mode: &str,
    session_id: &str,
) -> Result<Vec<neurust::shell::Job>, String> {
    let runtime = state.runtime(workspace, mode).await?;
    let session = session_in_workspace(&runtime, session_id)?;
    Ok(runtime.manager.shell.list(Some(&session.id)).await)
}

pub(super) async fn session_shell_output_in_daemon(
    state: &UserHost,
    workspace: &str,
    mode: &str,
    session_id: &str,
    job_id: &str,
    cursor: u64,
    limit: usize,
) -> Result<picogent_protocol::ShellChunk, String> {
    let runtime = state.runtime(workspace, mode).await?;
    let session = session_in_workspace(&runtime, session_id)?;
    let jobs = runtime.manager.shell.list(Some(&session.id)).await;
    if !jobs.iter().any(|job| job.id == job_id) {
        return Err(format!("shell job `{job_id}` not found in this session"));
    }
    if limit == 0 || limit > 256 * 1024 {
        return Err("shell output limit must be between 1 and 262144 bytes".to_string());
    }
    let chunk = runtime.manager.shell.output(job_id, cursor, limit).await?;
    let outcome = match chunk.outcome {
        neurust::shell::Outcome::Running => picogent_protocol::ShellOutcome::Running,
        neurust::shell::Outcome::Exited(code) => picogent_protocol::ShellOutcome::Exited(code),
        neurust::shell::Outcome::Killed => picogent_protocol::ShellOutcome::Killed,
        neurust::shell::Outcome::Interrupted => picogent_protocol::ShellOutcome::Interrupted,
    };
    Ok(picogent_protocol::ShellChunk {
        text: chunk.text,
        cursor: chunk.cursor,
        remaining: chunk.remaining,
        outcome,
    })
}

pub(super) async fn session_shell_kill_in_daemon(
    state: &UserHost,
    workspace: &str,
    mode: &str,
    session_id: &str,
    job_id: &str,
) -> Result<bool, String> {
    let runtime = state.runtime(workspace, mode).await?;
    let session = session_in_workspace(&runtime, session_id)?;
    let jobs = runtime.manager.shell.list(Some(&session.id)).await;
    if !jobs.iter().any(|job| job.id == job_id) {
        return Err(format!("shell job `{job_id}` not found in this session"));
    }
    Ok(runtime.manager.shell.kill(job_id).await)
}

pub(super) async fn session_replay_in_daemon(
    state: &UserHost,
    workspace: &str,
    mode: &str,
    session_id: &str,
    after: i64,
) -> Result<serde_json::Value, String> {
    let runtime = state.runtime(workspace, mode).await?;
    let session = runtime
        .store
        .session(session_id)
        .map_err(|err| err.to_string())?
        .filter(|session| session.project_id == runtime.project);
    let Some(session) = session else {
        return serde_json::to_value(neurust::log::EventPage::default())
            .map_err(|err| err.to_string());
    };
    let page = runtime.manager.replay(&session.id, after).map_err(|err| err.to_string())?;
    serde_json::to_value(page).map_err(|err| err.to_string())
}

pub(super) async fn session_revert_state_in_daemon(
    state: &UserHost,
    workspace: &str,
    mode: &str,
    session_id: &str,
    from: Option<&str>,
) -> Result<serde_json::Value, String> {
    let runtime = state.runtime(workspace, mode).await?;
    let session = session_in_workspace(&runtime, session_id)?;
    let revert_count = runtime.store.revert_count(&session.id).map_err(|err| err.to_string())?;
    let said_since = runtime
        .store
        .anything_said_since_last_revert(&session.id)
        .map_err(|err| err.to_string())?;
    let undoable = runtime.store.undoable_revert(&session.id).map_err(|err| err.to_string())?;
    let counts = from
        .map(|from| runtime.store.count_from(&session.id, Some(from)))
        .transpose()
        .map_err(|err| err.to_string())?;
    Ok(serde_json::json!({
        "revert_guard": {
            "undoable": revert_count == 0 || !said_since,
            "previous_reverts": revert_count,
        },
        "undoable_revert": undoable,
        "removed_counts": counts.map(|(messages, parts)| serde_json::json!({
            "messages": messages,
            "parts": parts,
        })),
    }))
}

pub(super) async fn session_cursor_in_daemon(
    state: &UserHost,
    workspace: &str,
    mode: &str,
    session_id: &str,
) -> Result<i64, String> {
    let runtime = state.runtime(workspace, mode).await?;
    let session = session_in_workspace(&runtime, session_id)?;
    runtime.manager.replay_cursor(&session.id).map_err(|err| err.to_string())
}

pub(super) async fn usage_report_in_daemon(
    state: &UserHost,
    workspace: Option<&str>,
    mode: &str,
    days: u32,
    all: bool,
) -> Result<serde_json::Value, String> {
    let report = if all {
        state.store.usage_report(None, days).map_err(|err| err.to_string())?
    } else {
        let workspace = workspace.ok_or_else(|| "usage.report requires workspace".to_string())?;
        let runtime = state.runtime(workspace, mode).await?;
        runtime.store.usage_report(Some(&runtime.project), days).map_err(|err| err.to_string())?
    };
    serde_json::to_value(report).map_err(|err| err.to_string())
}

pub(super) async fn children_in_daemon(
    state: &UserHost,
    workspace: &str,
    mode: &str,
    session_id: &str,
) -> Result<serde_json::Value, String> {
    let runtime = state.runtime(workspace, mode).await?;
    let session = session_in_workspace(&runtime, session_id)?;
    let children = runtime.store.children_of(&session.id).map_err(|error| error.to_string())?;
    let children = children.into_iter().filter(|child| child.project_id == runtime.project);
    serde_json::to_value(children.collect::<Vec<_>>()).map_err(|error| error.to_string())
}

pub(super) async fn delegations_in_daemon(
    state: &UserHost,
    workspace: &str,
    mode: &str,
    session_id: &str,
) -> Result<serde_json::Value, String> {
    let runtime = state.runtime(workspace, mode).await?;
    let session = session_in_workspace(&runtime, session_id)?;
    let children = runtime.store.children_of(&session.id).map_err(|error| error.to_string())?;
    let children = children
        .into_iter()
        .filter(|child| child.project_id == runtime.project)
        .map(|session| {
            let status = delegation_status(&runtime, &session.id);
            let permission_mode = serde_json::to_value(session.permission_mode)
                .map_err(|error| error.to_string())?
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| "session permission mode is not a protocol string".to_owned())?;
            let session = DelegationSessionSummary {
                id: session.id,
                parent_id: session.parent_id,
                forked_from: session.forked_from,
                project_id: session.project_id,
                title: session.title,
                agent_id: session.agent_id,
                model_ref: session.model_ref,
                permission_mode,
                policy_generation: session.policy_generation,
                pinned: session.pinned,
                created_at: session.created_at,
                updated_at: session.updated_at,
                archived_at: session.archived_at,
                tokens: DelegationTokenUsage {
                    input: session.tokens.input,
                    output: session.tokens.output,
                    reasoning: session.tokens.reasoning,
                    cache_read: session.tokens.cache_read,
                    cache_write: session.tokens.cache_write,
                },
                cost: session.cost,
            };
            Ok(DelegationSummary { session, status })
        })
        .collect::<Result<Vec<_>, String>>()?;
    serde_json::to_value(children).map_err(|error| error.to_string())
}

pub(super) fn delegation_status(
    runtime: &crate::runtime::Runtime,
    session_id: &str,
) -> DelegationStatus {
    if runtime.manager.is_running(session_id) {
        return DelegationStatus::Running;
    }
    let Ok(cursor) = runtime.manager.replay_cursor(session_id) else {
        return DelegationStatus::Unknown;
    };
    let after = cursor.saturating_sub(1000);
    let Ok(page) = runtime.manager.replay(session_id, after) else {
        return DelegationStatus::Unknown;
    };
    let kinds = page.events.into_iter().map(|event| event.kind).collect::<Vec<_>>();
    if runtime.manager.is_running(session_id) {
        DelegationStatus::Running
    } else {
        delegation_status_from_event_kinds(false, &kinds)
    }
}

pub(super) fn delegation_status_from_event_kinds(
    running: bool,
    kinds: &[String],
) -> DelegationStatus {
    if running {
        return DelegationStatus::Running;
    }
    kinds
        .iter()
        .rev()
        .find_map(|kind| match kind.as_str() {
            neurust::bus::kind::SESSION_EXECUTION_SUCCEEDED => Some(DelegationStatus::Succeeded),
            neurust::bus::kind::SESSION_EXECUTION_FAILED => Some(DelegationStatus::Failed),
            neurust::bus::kind::SESSION_EXECUTION_INTERRUPTED => {
                Some(DelegationStatus::Interrupted)
            }
            neurust::bus::kind::SESSION_EXECUTION_STARTED
            | neurust::bus::kind::SESSION_EXECUTION_RECOVERED => Some(DelegationStatus::Unknown),
            _ => None,
        })
        .unwrap_or(DelegationStatus::Idle)
}

pub(super) async fn prompt_session_in_daemon(
    state: &UserHost,
    workspace: &str,
    mode: &str,
    session_id: &str,
    data: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let request: SessionPromptRequest = serde_json::from_value(data)
        .map_err(|err| format!("invalid session.prompt data: {err}"))?;
    let selected_mode = permission_mode(mode)?;
    let runtime = state.runtime(workspace, mode).await?;
    let session = session_in_workspace(&runtime, session_id)?;
    let shell_egress =
        runtime.store.session_egress_allowlist(session_id).map_err(|error| error.to_string())?;
    runtime
        .manager
        .set_session_egress_allowlist(session_id, shell_egress)
        .await
        .map_err(|error| error.to_string())?;
    let mut input: neurust::session::PromptInput = serde_json::from_value(request.input)
        .map_err(|err| format!("invalid session.prompt input: {err}"))?;
    if request.queue {
        input.delivery = neurust::log::Delivery::Queue;
    }
    let _admission = crate::run_service::RunService::new(&runtime)
        .admit(&session.id, input, Some(selected_mode))
        .await?;
    Ok(serde_json::json!({"accepted": true}))
}

pub(super) async fn session_permission_mode_set_in_daemon(
    state: &UserHost,
    workspace: &str,
    current_mode: &str,
    session_id: &str,
    data: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let requested = data
        .get("permission_mode")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "session.permission_mode.set requires permission_mode".to_owned())?;
    let mode = permission_mode(requested)?;
    let runtime = state.runtime(workspace, current_mode).await?;
    let session = session_in_workspace(&runtime, session_id)?;
    runtime.manager.set_mode(&session.id, mode).await.map_err(|error| error.to_string())?;
    Ok(serde_json::json!({"permission_mode": mode.as_str()}))
}

pub(super) async fn expand_command_in_daemon(
    state: &UserHost,
    workspace: &str,
    mode: &str,
    session_id: &str,
    data: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let text = data
        .get("text")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "command.expand requires text".to_string())?;
    let submission_id = match data.get("submission_id") {
        None => neurust::id::inbox(),
        Some(value) => {
            let id = value
                .as_str()
                .filter(|id| !id.is_empty() && id.len() <= 128)
                .ok_or_else(|| "command.expand submission_id is invalid".to_string())?;
            id.to_owned()
        }
    };
    let runtime = state.runtime(workspace, mode).await?;
    let session = session_in_workspace(&runtime, session_id)?;
    let shell_egress =
        runtime.store.session_egress_allowlist(session_id).map_err(|error| error.to_string())?;
    runtime
        .manager
        .set_session_egress_allowlist(session_id, shell_egress)
        .await
        .map_err(|error| error.to_string())?;
    let commands = runtime.commands.lock().unwrap_or_else(|error| error.into_inner()).clone();
    if neurust::command::plan(text, &commands).is_some_and(|plan| {
        plan.segments
            .iter()
            .any(|segment| matches!(segment, neurust::command::CommandSegment::Shell(_)))
    }) {
        runtime
            .manager
            .set_mode(&session.id, permission_mode(mode)?)
            .await
            .map_err(|error| error.to_string())?;
    }
    let Some(expansion) = crate::run_service::expand_command_once(
        &runtime,
        &session.id,
        &submission_id,
        text,
        &commands,
    )
    .await?
    else {
        return Ok(serde_json::Value::Null);
    };
    serde_json::to_value(expansion).map_err(|error| error.to_string())
}

pub(super) async fn session_check_in_daemon(
    state: &UserHost,
    workspace: &str,
    mode: &str,
    session_id: &str,
    data: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let command = data
        .get("command")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "session.check requires a command".to_owned())?;
    let command = command.trim();
    if command.is_empty() || command.chars().count() > 8_192 {
        return Err("check command must be between 1 and 8192 characters".to_owned());
    }
    let runtime = state.runtime(workspace, mode).await?;
    let session = session_in_workspace(&runtime, session_id)?;
    let shell_egress =
        runtime.store.session_egress_allowlist(session_id).map_err(|error| error.to_string())?;
    runtime
        .manager
        .set_session_egress_allowlist(session_id, shell_egress)
        .await
        .map_err(|error| error.to_string())?;
    let part = runtime
        .manager
        .preflight_tool(&session.id, "shell", serde_json::json!({"command": command}))
        .await
        .map_err(|error| error.to_string())?;
    let metadata = part
        .tool_metadata
        .ok_or_else(|| "shell check returned no execution metadata".to_owned())?;
    serde_json::to_value(check_output_from_metadata(&metadata)).map_err(|error| error.to_string())
}

pub(super) fn check_output_from_metadata(metadata: &serde_json::Value) -> CheckOutput {
    CheckOutput {
        exit_code: metadata
            .get("exitCode")
            .and_then(serde_json::Value::as_i64)
            .and_then(|code| i32::try_from(code).ok()),
        timed_out: metadata.get("timedOut").and_then(serde_json::Value::as_bool).unwrap_or(false),
        truncated: metadata.get("truncated").and_then(serde_json::Value::as_bool).unwrap_or(false),
        stdout: metadata
            .get("stdout")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        stderr: metadata
            .get("stderr")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned(),
    }
}

pub(super) async fn session_tool_preflight_in_daemon(
    state: &UserHost,
    workspace: &str,
    mode: &str,
    session_id: &str,
    data: serde_json::Value,
) -> Result<(), String> {
    const MAX_INPUT_BYTES: usize = 1024 * 1024;
    let name = data
        .get("name")
        .and_then(serde_json::Value::as_str)
        .filter(|name| !name.trim().is_empty() && name.len() <= 128)
        .ok_or_else(|| "tool preflight requires a valid tool name".to_owned())?;
    let input = data
        .get("input")
        .cloned()
        .ok_or_else(|| "tool preflight requires tool input".to_owned())?;
    if serde_json::to_vec(&input).map_err(|error| error.to_string())?.len() > MAX_INPUT_BYTES {
        return Err("tool preflight input exceeds the 1 MiB limit".to_owned());
    }
    let runtime = state.runtime(workspace, mode).await?;
    let session = session_in_workspace(&runtime, session_id)?;
    let shell_egress =
        runtime.store.session_egress_allowlist(session_id).map_err(|error| error.to_string())?;
    runtime
        .manager
        .set_session_egress_allowlist(session_id, shell_egress)
        .await
        .map_err(|error| error.to_string())?;
    runtime
        .manager
        .preflight_tool(&session.id, name, input)
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

pub(super) async fn interrupt_session_in_daemon(
    state: &UserHost,
    workspace: &str,
    mode: &str,
    session_id: &str,
) -> Result<serde_json::Value, String> {
    let runtime = state.runtime(workspace, mode).await?;
    let session = session_in_workspace(&runtime, session_id)?;
    runtime.manager.interrupt(&session.id).await.map_err(|err| err.to_string())?;
    Ok(serde_json::json!({"accepted": true}))
}

pub(super) async fn close_session_in_daemon(
    state: &UserHost,
    workspace: &str,
    mode: &str,
    session_id: &str,
) -> Result<serde_json::Value, String> {
    let runtime = state.runtime(workspace, mode).await?;
    let session = session_in_workspace(&runtime, session_id)?;
    if runtime.manager.is_running(&session.id) {
        runtime.manager.interrupt(&session.id).await.map_err(|error| error.to_string())?;
        runtime.manager.await_idle(&session.id).await.map_err(|error| error.to_string())?;
    }
    runtime
        .manager
        .close_session_resources(&session.id)
        .await
        .map_err(|error| error.to_string())?;
    Ok(serde_json::json!({"closed": true}))
}

pub(super) async fn mutate_session_in_daemon(
    state: &UserHost,
    workspace: &str,
    mode: &str,
    session_id: &str,
    data: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let action = data
        .get("action")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "session.mutate requires an action".to_string())?;
    let runtime = state.runtime(workspace, mode).await?;
    let _session = session_in_workspace(&runtime, session_id)?;
    let input = data.get("value").cloned().unwrap_or(serde_json::Value::Null);
    let requires_idle = matches!(action, "fork" | "revert" | "undo_revert" | "delete" | "compact");
    if requires_idle && runtime.manager.is_running(session_id) {
        return Err(format!("cannot {action} while session `{session_id}` is running"));
    }
    match action {
        "fork" => {
            let at = input.get("at").and_then(serde_json::Value::as_str);
            let fork = runtime.manager.fork(session_id, at).await.map_err(|err| err.to_string())?;
            serde_json::to_value(fork).map_err(|err| err.to_string())
        }
        "revert" => {
            let from = input.get("from").and_then(serde_json::Value::as_str);
            let report =
                runtime.manager.revert(session_id, from).await.map_err(|err| err.to_string())?;
            serde_json::to_value(report).map_err(|err| err.to_string())
        }
        "undo_revert" => {
            let report =
                runtime.manager.undo_revert(session_id).await.map_err(|err| err.to_string())?;
            serde_json::to_value(report).map_err(|err| err.to_string())
        }
        "rename" => {
            let title = input
                .get("title")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| "session.mutate rename requires a title".to_string())?;
            let renamed =
                runtime.manager.rename(session_id, title).await.map_err(|err| err.to_string())?;
            serde_json::to_value(renamed).map_err(|err| err.to_string())
        }
        "switch_agent" => {
            let agent = input
                .get("agent")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| "session.mutate switch_agent requires an agent".to_string())?;
            runtime.manager.switch_agent(session_id, agent).await.map_err(|err| err.to_string())?;
            Ok(serde_json::json!({"changed": true}))
        }
        "switch_model" => {
            let model = input
                .get("model")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| "session.mutate switch_model requires a model".to_string())?;
            runtime.manager.switch_model(session_id, model).await.map_err(|err| err.to_string())?;
            Ok(serde_json::json!({"changed": true}))
        }
        "set_pinned" => {
            let pinned = input
                .as_bool()
                .ok_or_else(|| "session.mutate set_pinned requires a boolean".to_string())?;
            runtime.store.set_session_pinned(session_id, pinned).map_err(|err| err.to_string())?;
            Ok(serde_json::json!({"pinned": pinned}))
        }
        "compact" => {
            runtime.manager.compact(session_id).await.map_err(|err| err.to_string())?;
            Ok(serde_json::json!({"compacted": true}))
        }
        "delete" => {
            runtime
                .manager
                .close_session_resources(session_id)
                .await
                .map_err(|err| err.to_string())?;
            runtime.store.delete_session(session_id).map_err(|err| err.to_string())?;
            Ok(serde_json::json!({"deleted": true}))
        }
        _ => Err(format!("unknown session mutation `{action}`")),
    }
}

pub(super) async fn interaction_answer(
    state: &UserHost,
    workspace: &str,
    data: serde_json::Value,
) -> Result<bool, String> {
    let id = data
        .get("id")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "interaction.answer requires an id".to_string())?;
    let answer: InteractionAnswer = serde_json::from_value(
        data.get("outcome")
            .cloned()
            .ok_or_else(|| "interaction.answer requires an outcome".to_string())?,
    )
    .map_err(|err| format!("invalid question outcome: {err}"))?;
    let outcome = match answer {
        InteractionAnswer::Answered { answers } => neurust::interaction::Outcome::Answered(answers),
        InteractionAnswer::Cancelled => neurust::interaction::Outcome::Cancelled,
    };
    let runtime = state.runtime(workspace, "terminal").await?;
    Ok(runtime.manager.interaction.answer(id, outcome).await)
}
