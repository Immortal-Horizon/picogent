//! Session-scoped RPC operations.

use super::{
    PROTOCOL_VERSION, Request, Response, RunRequest, UserHost, children_in_daemon,
    close_session_in_daemon, create_session_in_daemon, delegations_in_daemon,
    expand_command_in_daemon, interaction_answer, interrupt_session_in_daemon,
    mutate_session_in_daemon, parse_checkpoint_approvals, permission_mode, permission_reply,
    prompt_session_in_daemon, session_check_in_daemon, session_cursor_in_daemon,
    session_export_in_daemon, session_inbox_in_daemon, session_permission_mode_set_in_daemon,
    session_plan_in_daemon, session_prompt_layers_in_daemon, session_replay_in_daemon,
    session_revert_state_in_daemon, session_sandbox_modes_in_daemon, session_share_in_daemon,
    session_shell_egress_in_daemon, session_shell_jobs_in_daemon, session_shell_kill_in_daemon,
    session_shell_output_in_daemon, session_tasks_in_daemon, session_tool_preflight_in_daemon,
    session_transcript_in_daemon, usage_report_in_daemon, validate_session_search,
};
use std::sync::Arc;

const STREAM_WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

pub(super) async fn dispatch(
    state: Arc<UserHost>,
    request: &mut Request,
) -> Option<(&'static str, serde_json::Value)> {
    let result = match request.operation.as_str() {
        "sessions.list" => {
            let result = match (request.workspace.as_deref(), request.mode.as_deref()) {
                (Some(workspace), Some(mode)) => {
                    let limit = request.limit.unwrap_or(10).min(1000);
                    let offset = request
                        .data
                        .get("offset")
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(0)
                        .min(1_000_000) as usize;
                    state
                        .runtime(workspace, mode)
                        .await
                        .and_then(|runtime| {
                            runtime
                                .store
                                .sessions_page(&runtime.project, limit, offset)
                                .map_err(|err| err.to_string())
                        })
                        .and_then(|sessions| {
                            serde_json::to_value(sessions).map_err(|err| err.to_string())
                        })
                }
                _ => Err("sessions.list requires workspace and mode".to_string()),
            };
            match result {
                Ok(data) if !data.is_null() => ("ok", data),
                Ok(_) => ("error", serde_json::json!({"error": "could not encode sessions"})),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "sessions.search" => {
            let query = request.data.get("query").and_then(serde_json::Value::as_str);
            let limit = request.limit.unwrap_or(20).min(100);
            let result = match (request.workspace.as_deref(), request.mode.as_deref(), query) {
                (Some(workspace), Some(mode), Some(query)) => {
                    async {
                        let query = validate_session_search(query, limit)?;
                        let runtime = state.runtime(workspace, mode).await?;
                        runtime
                            .store
                            .search_messages(&runtime.project, &query, limit)
                            .map_err(|error| error.to_string())
                    }
                    .await
                }
                (_, _, None) => Err("sessions.search requires a query".to_owned()),
                _ => Err("sessions.search requires workspace and mode".to_owned()),
            }
            .and_then(|hits| serde_json::to_value(hits).map_err(|error| error.to_string()));
            match result {
                Ok(data) => ("ok", data),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "usage.report" => {
            let days = request.limit.unwrap_or(30);
            let result = if days <= 3650 {
                usage_report_in_daemon(
                    &state,
                    request.workspace.as_deref(),
                    request.mode.as_deref().unwrap_or("terminal"),
                    days as u32,
                    request.data.get("all").and_then(serde_json::Value::as_bool).unwrap_or(false),
                )
                .await
            } else {
                Err("usage.report days must be between 0 and 3650".to_string())
            };
            match result {
                Ok(data) => ("ok", data),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "session.create" => {
            let result = match (request.workspace.as_deref(), request.mode.as_deref()) {
                (Some(workspace), Some(mode)) => {
                    create_session_in_daemon(
                        &state,
                        workspace,
                        mode,
                        std::mem::take(&mut request.data),
                    )
                    .await
                }
                _ => Err("session.create requires workspace and mode".to_string()),
            };
            match result {
                Ok(data) => ("ok", data),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "session.plan.get" | "session.plan.set" => {
            let result = match (
                request.workspace.as_deref(),
                request.mode.as_deref(),
                request.session.as_deref(),
            ) {
                (Some(workspace), Some(mode), Some(session_id)) => {
                    session_plan_in_daemon(
                        &state,
                        workspace,
                        mode,
                        session_id,
                        (request.operation == "session.plan.set")
                            .then(|| std::mem::take(&mut request.data)),
                    )
                    .await
                }
                _ => Err(format!("{} requires workspace, mode, and session", request.operation)),
            };
            match result {
                Ok(data) => ("ok", data),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "session.prompt_layers.get"
        | "session.prompt_layers.set"
        | "session.prompt_layers.reset" => {
            let result = match (
                request.workspace.as_deref(),
                request.mode.as_deref(),
                request.session.as_deref(),
            ) {
                (Some(workspace), Some(mode), Some(session_id)) => {
                    session_prompt_layers_in_daemon(
                        &state,
                        workspace,
                        mode,
                        session_id,
                        (request.operation == "session.prompt_layers.set")
                            .then(|| std::mem::take(&mut request.data)),
                        request.operation == "session.prompt_layers.reset",
                    )
                    .await
                }
                _ => Err(format!("{} requires workspace, mode, and session", request.operation)),
            };
            match result {
                Ok(data) => ("ok", data),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "session.tasks.get" | "session.tasks.set" => {
            let result = match (
                request.workspace.as_deref(),
                request.mode.as_deref(),
                request.session.as_deref(),
            ) {
                (Some(workspace), Some(mode), Some(session_id)) => {
                    session_tasks_in_daemon(
                        &state,
                        workspace,
                        mode,
                        session_id,
                        (request.operation == "session.tasks.set")
                            .then(|| std::mem::take(&mut request.data)),
                    )
                    .await
                }
                _ => Err(format!("{} requires workspace, mode, and session", request.operation)),
            };
            match result {
                Ok(data) => ("ok", data),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "session.shell_egress.get" => {
            let result = match (
                request.workspace.as_deref(),
                request.mode.as_deref(),
                request.session.as_deref(),
            ) {
                (Some(workspace), Some(mode), Some(session_id)) => {
                    session_shell_egress_in_daemon(&state, workspace, mode, session_id, None).await
                }
                _ => {
                    Err("session.shell_egress.get requires workspace, mode, and session"
                        .to_string())
                }
            };
            match result {
                Ok(data) => ("ok", data),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "session.shell_egress.set" => {
            let result =
                match (
                    request.workspace.as_deref(),
                    request.mode.as_deref(),
                    request.session.as_deref(),
                ) {
                    (Some(workspace), Some(mode), Some(session_id)) => {
                        session_shell_egress_in_daemon(
                            &state,
                            workspace,
                            mode,
                            session_id,
                            Some(std::mem::take(&mut request.data)),
                        )
                        .await
                    }
                    _ => Err("session.shell_egress.set requires workspace, mode, and session"
                        .to_string()),
                };
            match result {
                Ok(data) => ("ok", data),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "session.sandbox_modes.get" => {
            let result = match (
                request.workspace.as_deref(),
                request.mode.as_deref(),
                request.session.as_deref(),
            ) {
                (Some(workspace), Some(mode), Some(session_id)) => {
                    session_sandbox_modes_in_daemon(&state, workspace, mode, session_id, None).await
                }
                _ => {
                    Err("session.sandbox_modes.get requires workspace, mode, and session"
                        .to_string())
                }
            };
            match result {
                Ok(data) => ("ok", data),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "session.sandbox_modes.set" => {
            let result =
                match (
                    request.workspace.as_deref(),
                    request.mode.as_deref(),
                    request.session.as_deref(),
                ) {
                    (Some(workspace), Some(mode), Some(session_id)) => {
                        session_sandbox_modes_in_daemon(
                            &state,
                            workspace,
                            mode,
                            session_id,
                            Some(std::mem::take(&mut request.data)),
                        )
                        .await
                    }
                    _ => Err("session.sandbox_modes.set requires workspace, mode, and session"
                        .to_string()),
                };
            match result {
                Ok(data) => ("ok", data),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "checkpoint.list" | "checkpoint.create" | "checkpoint.apply" => {
            let operation = match request.operation.as_str() {
                "checkpoint.list" => parse_checkpoint_approvals(&request.data)
                    .map(|approvals| crate::checkpoints::Operation::List { approvals }),
                "checkpoint.create" => {
                    match request.data.get("name").and_then(serde_json::Value::as_str) {
                        Some(name) => parse_checkpoint_approvals(&request.data).map(|approvals| {
                            crate::checkpoints::Operation::Create {
                                name: name.to_owned(),
                                approvals,
                            }
                        }),
                        None => Err("checkpoint.create requires a name".to_owned()),
                    }
                }
                "checkpoint.apply" => request
                    .data
                    .get("checkpoint")
                    .cloned()
                    .ok_or_else(|| "checkpoint.apply requires a checkpoint".to_owned())
                    .and_then(|checkpoint| {
                        let approvals = parse_checkpoint_approvals(&request.data)?;
                        serde_json::from_value::<crate::checkpoints::Checkpoint>(checkpoint)
                            .map(|checkpoint| crate::checkpoints::Operation::Apply {
                                checkpoint,
                                approvals,
                            })
                            .map_err(|error| format!("invalid checkpoint: {error}"))
                    }),
                _ => unreachable!("checkpoint operation is selected by the match arm"),
            };
            let result = match (request.workspace.as_deref(), request.mode.as_deref(), operation) {
                (Some(workspace), Some(mode), Ok(operation)) => {
                    match state.runtime(workspace, mode).await {
                        Ok(runtime) => runtime.checkpoint(operation).await,
                        Err(error) => Err(error),
                    }
                }
                (_, _, Err(error)) => Err(error),
                _ => Err("checkpoint operation requires workspace and mode".to_owned()),
            };
            match result {
                Ok(data) => ("ok", data),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "session.prompt" => {
            let result = match (
                request.workspace.as_deref(),
                request.mode.as_deref(),
                request.session.as_deref(),
            ) {
                (Some(workspace), Some(mode), Some(session_id)) => {
                    prompt_session_in_daemon(
                        &state,
                        workspace,
                        mode,
                        session_id,
                        std::mem::take(&mut request.data),
                    )
                    .await
                }
                _ => Err("session.prompt requires workspace, mode, and session".to_string()),
            };
            match result {
                Ok(data) => ("ok", data),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "session.permission_mode.set" => {
            let result =
                match (
                    request.workspace.as_deref(),
                    request.mode.as_deref(),
                    request.session.as_deref(),
                ) {
                    (Some(workspace), Some(mode), Some(session_id)) => {
                        session_permission_mode_set_in_daemon(
                            &state,
                            workspace,
                            mode,
                            session_id,
                            std::mem::take(&mut request.data),
                        )
                        .await
                    }
                    _ => Err("session.permission_mode.set requires workspace, mode, and session"
                        .to_owned()),
                };
            match result {
                Ok(data) => ("ok", data),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "command.expand" => {
            let result = match (
                request.workspace.as_deref(),
                request.mode.as_deref(),
                request.session.as_deref(),
            ) {
                (Some(workspace), Some(mode), Some(session_id)) => {
                    expand_command_in_daemon(
                        &state,
                        workspace,
                        mode,
                        session_id,
                        std::mem::take(&mut request.data),
                    )
                    .await
                }
                _ => Err("command.expand requires workspace, mode, and session".to_string()),
            };
            match result {
                Ok(data) => ("ok", data),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "session.check" => {
            let result = match (
                request.workspace.as_deref(),
                request.mode.as_deref(),
                request.session.as_deref(),
            ) {
                (Some(workspace), Some(mode), Some(session_id)) => {
                    session_check_in_daemon(
                        &state,
                        workspace,
                        mode,
                        session_id,
                        std::mem::take(&mut request.data),
                    )
                    .await
                }
                _ => Err("session.check requires workspace, mode, and session".to_owned()),
            };
            match result {
                Ok(data) => ("ok", data),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "session.tool.preflight" => {
            let result = match (
                request.workspace.as_deref(),
                request.mode.as_deref(),
                request.session.as_deref(),
            ) {
                (Some(workspace), Some(mode), Some(session_id)) => {
                    session_tool_preflight_in_daemon(
                        &state,
                        workspace,
                        mode,
                        session_id,
                        std::mem::take(&mut request.data),
                    )
                    .await
                }
                _ => Err("session.tool.preflight requires workspace, mode, and session".to_owned()),
            };
            match result {
                Ok(()) => ("ok", serde_json::json!(true)),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "session.interrupt" => {
            let result = match (
                request.workspace.as_deref(),
                request.mode.as_deref(),
                request.session.as_deref(),
            ) {
                (Some(workspace), Some(mode), Some(session_id)) => {
                    interrupt_session_in_daemon(&state, workspace, mode, session_id).await
                }
                _ => Err("session.interrupt requires workspace, mode, and session".to_string()),
            };
            match result {
                Ok(data) => ("ok", data),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "session.close" => {
            let result = match (
                request.workspace.as_deref(),
                request.mode.as_deref(),
                request.session.as_deref(),
            ) {
                (Some(workspace), Some(mode), Some(session_id)) => {
                    close_session_in_daemon(&state, workspace, mode, session_id).await
                }
                _ => Err("session.close requires workspace, mode, and session".to_string()),
            };
            match result {
                Ok(data) => ("ok", data),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "session.mutate" => {
            let result = match (request.workspace.as_deref(), request.mode.as_deref()) {
                (Some(workspace), Some(mode)) => {
                    mutate_session_in_daemon(
                        &state,
                        workspace,
                        mode,
                        request.session.as_deref().unwrap_or_default(),
                        std::mem::take(&mut request.data),
                    )
                    .await
                }
                _ => Err("session.mutate requires workspace and mode".to_string()),
            };
            match result {
                Ok(data) => ("ok", data),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "session.children" => {
            let result = match (request.workspace.as_deref(), request.mode.as_deref()) {
                (Some(workspace), Some(mode)) => {
                    children_in_daemon(
                        &state,
                        workspace,
                        mode,
                        request.session.as_deref().unwrap_or_default(),
                    )
                    .await
                }
                _ => Err("session.children requires workspace, mode, and session".to_string()),
            };
            match result {
                Ok(data) => ("ok", data),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "session.delegations" => {
            let result = match (request.workspace.as_deref(), request.mode.as_deref()) {
                (Some(workspace), Some(mode)) => {
                    delegations_in_daemon(
                        &state,
                        workspace,
                        mode,
                        request.session.as_deref().unwrap_or_default(),
                    )
                    .await
                }
                _ => Err("session.delegations requires workspace, mode, and session".to_string()),
            };
            match result {
                Ok(data) => ("ok", data),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "session.read" => {
            let result = match (request.workspace.as_deref(), request.mode.as_deref()) {
                (Some(workspace), Some(mode)) => {
                    let id = request.session.as_deref().unwrap_or_default();
                    state.runtime(workspace, mode).await.and_then(|runtime| {
                            let session = runtime
                                .store
                                .session(id)
                                .map_err(|err| err.to_string())?
                                .filter(|session| session.project_id == runtime.project)
                                .ok_or_else(|| format!("session `{id}` not found"))?;
                            let history = runtime
                                .store
                                .messages_with_parts(id, 10_000)
                                .map_err(|err| err.to_string())?;
                            let messages: Vec<_> = history
                                .iter()
                                .map(|entry| {
                                    serde_json::json!({
                                        "id": entry.message.id,
                                        "role": entry.message.role,
                                        "created": entry.message.created_at,
                                        "finish": entry.message.finish,
                                        "error": entry.message.error,
                                        "tokens": entry.message.tokens,
                                        "cost": entry.message.cost,
                                        "parts": entry.parts,
                                    })
                                })
                                .collect();
                            Ok(serde_json::json!({
                                "session": crate::commands::session_json(&session),
                                "duration": crate::commands::age(session.created_at, session.updated_at),
                                "messages": messages,
                            }))
                        })
                }
                _ => Err("session.read requires workspace and mode".to_string()),
            };
            match result {
                Ok(data) => ("ok", data),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "session.transcript" => {
            let result = match (
                request.workspace.as_deref(),
                request.mode.as_deref(),
                request.session.as_deref(),
            ) {
                (Some(workspace), Some(mode), Some(id)) => {
                    session_transcript_in_daemon(
                        &state,
                        workspace,
                        mode,
                        id,
                        request.limit.unwrap_or(500).min(1000),
                        request.data.get("offset").and_then(serde_json::Value::as_u64).map(
                            |offset| offset.min(i64::MAX as u64).min(usize::MAX as u64) as usize,
                        ),
                    )
                    .await
                }
                _ => Err("session.transcript requires workspace, mode, and session".to_string()),
            };
            match result {
                Ok(data) => ("ok", data),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "session.export" => {
            let result = match (
                request.workspace.as_deref(),
                request.mode.as_deref(),
                request.session.as_deref(),
            ) {
                (Some(workspace), Some(mode), Some(session_id)) => {
                    let format = request
                        .data
                        .get("format")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("markdown");
                    session_export_in_daemon(&state, workspace, mode, session_id, format).await
                }
                _ => Err("session.export requires workspace, mode, and session".to_owned()),
            };
            match result {
                Ok(content) => ("ok", serde_json::Value::String(content)),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "session.share" => {
            let result = match (
                request.workspace.as_deref(),
                request.mode.as_deref(),
                request.session.as_deref(),
            ) {
                (Some(workspace), Some(mode), Some(session_id)) => {
                    let format = request
                        .data
                        .get("format")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("html");
                    let redact = request
                        .data
                        .get("redact")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(true);
                    session_share_in_daemon(&state, workspace, mode, session_id, format, redact)
                        .await
                }
                _ => Err("session.share requires workspace, mode, and session".to_owned()),
            };
            match result {
                Ok(content) => ("ok", serde_json::Value::String(content)),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "session.inbox" => {
            let result = match (
                request.workspace.as_deref(),
                request.mode.as_deref(),
                request.session.as_deref(),
            ) {
                (Some(workspace), Some(mode), Some(id)) => {
                    session_inbox_in_daemon(&state, workspace, mode, id).await
                }
                _ => Err("session.inbox requires workspace, mode, and session".to_string()),
            };
            match result {
                Ok(data) => ("ok", data),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "session.revert_state" => {
            let result = match (
                request.workspace.as_deref(),
                request.mode.as_deref(),
                request.session.as_deref(),
            ) {
                (Some(workspace), Some(mode), Some(id)) => {
                    session_revert_state_in_daemon(
                        &state,
                        workspace,
                        mode,
                        id,
                        request.data.get("from").and_then(serde_json::Value::as_str),
                    )
                    .await
                }
                _ => Err("session.revert_state requires workspace, mode, and session".to_string()),
            };
            match result {
                Ok(data) => ("ok", data),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "session.cursor" => {
            let result = match (
                request.workspace.as_deref(),
                request.mode.as_deref(),
                request.session.as_deref(),
            ) {
                (Some(workspace), Some(mode), Some(id)) => {
                    session_cursor_in_daemon(&state, workspace, mode, id).await
                }
                _ => Err("session.cursor requires workspace, mode, and session".to_string()),
            };
            match result {
                Ok(cursor) => ("ok", serde_json::json!({"cursor": cursor})),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "session.shell_jobs" => {
            let result = match (
                request.workspace.as_deref(),
                request.mode.as_deref(),
                request.session.as_deref(),
            ) {
                (Some(workspace), Some(mode), Some(id)) => {
                    session_shell_jobs_in_daemon(&state, workspace, mode, id).await
                }
                _ => Err("session.shell_jobs requires workspace, mode, and session".to_string()),
            };
            match result {
                Ok(jobs) => ("ok", serde_json::json!({"jobs": jobs})),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "session.shell_output" => {
            let result = match (
                    request.workspace.as_deref(),
                    request.mode.as_deref(),
                    request.session.as_deref(),
                    request.data.get("job_id").and_then(serde_json::Value::as_str),
                    request.data.get("cursor").and_then(serde_json::Value::as_u64),
                    request.data.get("limit").and_then(serde_json::Value::as_u64),
                ) {
                    (
                        Some(workspace),
                        Some(mode),
                        Some(session),
                        Some(job),
                        Some(cursor),
                        Some(limit),
                    ) => {
                        session_shell_output_in_daemon(
                            &state,
                            workspace,
                            mode,
                            session,
                            job,
                            cursor,
                            usize::try_from(limit).unwrap_or(usize::MAX),
                        )
                        .await
                    }
                    _ => Err("session.shell_output requires workspace, mode, session, job_id, cursor, and limit".to_string()),
                };
            match result {
                Ok(chunk) => ("ok", serde_json::json!({"chunk": chunk})),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "session.shell_kill" => {
            let result =
                match (
                    request.workspace.as_deref(),
                    request.mode.as_deref(),
                    request.session.as_deref(),
                    request.data.get("job_id").and_then(serde_json::Value::as_str),
                ) {
                    (Some(workspace), Some(mode), Some(session), Some(job)) => {
                        session_shell_kill_in_daemon(&state, workspace, mode, session, job).await
                    }
                    _ => Err("session.shell_kill requires workspace, mode, session, and job_id"
                        .to_string()),
                };
            match result {
                Ok(stopped) => ("ok", serde_json::json!({"stopped": stopped})),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "session.replay" => {
            let result = match (
                request.workspace.as_deref(),
                request.mode.as_deref(),
                request.session.as_deref(),
            ) {
                (Some(workspace), Some(mode), Some(id)) => {
                    session_replay_in_daemon(
                        &state,
                        workspace,
                        mode,
                        id,
                        request.after.unwrap_or_default(),
                    )
                    .await
                }
                _ => Err("session.replay requires workspace, mode, and session".to_string()),
            };
            match result {
                Ok(data) => ("ok", data),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "permission.reply" => {
            let result = match request.workspace.as_deref() {
                Some(workspace) => {
                    permission_reply(&state, workspace, std::mem::take(&mut request.data)).await
                }
                None => Err("permission.reply requires a workspace".to_string()),
            };
            match result {
                Ok(data) => ("ok", data),
                Err(error) if error == "permission request not found" => {
                    ("stale", serde_json::json!({"error": error}))
                }
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        "interaction.answer" => {
            let result = match request.workspace.as_deref() {
                Some(workspace) => {
                    interaction_answer(&state, workspace, std::mem::take(&mut request.data)).await
                }
                None => Err("interaction.answer requires a workspace".to_string()),
            };
            match result {
                Ok(true) => ("ok", serde_json::json!({"accepted": true})),
                Ok(false) => ("stale", serde_json::json!({"accepted": false})),
                Err(error) => ("error", serde_json::json!({"error": error})),
            }
        }
        _ => return None,
    };
    Some(result)
}

pub(super) async fn handle_run_connection<S>(
    mut stream: S,
    request: Request,
    state: Arc<UserHost>,
) -> Result<(), String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let result = async {
        let workspace = request.workspace.as_deref().ok_or("session.run requires workspace")?;
        let mode = request.mode.as_deref().ok_or("session.run requires mode")?;
        let input: RunRequest =
            serde_json::from_value(request.data).map_err(|err| err.to_string())?;
        let runtime = state.runtime(workspace, mode).await?;
        let started = crate::run_service::RunService::new(&runtime)
            .start(crate::run_service::StartRequest {
                text: &input.text,
                session: input.session.as_deref(),
                continue_last: input.continue_last,
                model: input.model.as_deref(),
                agent: input.agent.as_deref(),
                new_session_id: input.new_session_id.as_deref(),
                submission_id: input.submission_id.as_deref(),
                permission_mode: permission_mode(mode)?,
            })
            .await?;
        Ok::<_, String>((runtime, started))
    }
    .await;

    let (_runtime, mut started) = match result {
        Ok(started) => started,
        Err(error) => {
            let response = Response {
                protocol: PROTOCOL_VERSION,
                status: "error".to_string(),
                version: env!("CARGO_PKG_VERSION").to_string(),
                pid: std::process::id(),
                data: serde_json::json!({"error": error}),
            };
            return write_stream_frame(&mut stream, &response).await;
        }
    };

    let session_id = started.session.id.clone();
    let metadata = serde_json::json!({
        "session_id": session_id,
        "model": started.model,
        "agent": started.agent,
        "has_turn": started.has_turn,
        "deny_note": started.deny_note,
    });
    let mut client_connected = write_stream_frame(
        &mut stream,
        &Response {
            protocol: PROTOCOL_VERSION,
            status: if started.has_turn { "started" } else { "finished" }.to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            pid: std::process::id(),
            data: metadata,
        },
    )
    .await
    .is_ok();
    if !started.has_turn {
        return Ok(());
    }

    let mut replay_cursor = started.replay_cursor;
    loop {
        match tokio::time::timeout(std::time::Duration::from_millis(250), started.events.recv())
            .await
        {
            Err(_) => {
                let Some(terminal) = crate::run_service::RunService::new(&_runtime)
                    .poll_terminal(&session_id, &mut replay_cursor)?
                else {
                    continue;
                };
                let failed = terminal.kind == neurust::bus::kind::SESSION_EXECUTION_FAILED;
                if client_connected {
                    let _ = write_stream_frame(
                        &mut stream,
                        &Response {
                            protocol: PROTOCOL_VERSION,
                            status: if failed { "error" } else { "finished" }.to_string(),
                            version: env!("CARGO_PKG_VERSION").to_string(),
                            pid: std::process::id(),
                            data: serde_json::json!({
                                "session_id": session_id,
                                "error": terminal.data.get("error").cloned().unwrap_or(serde_json::Value::Null),
                                "reconciled": true,
                            }),
                        },
                    )
                    .await;
                }
                return Ok(());
            }
            Ok(Ok(event)) if event.session_id.as_deref() == Some(&session_id) => {
                if let Some(seq) = event.seq {
                    replay_cursor = replay_cursor.max(seq);
                }
                let terminal = matches!(
                    event.kind.as_str(),
                    neurust::bus::kind::SESSION_EXECUTION_SUCCEEDED
                        | neurust::bus::kind::SESSION_EXECUTION_FAILED
                        | neurust::bus::kind::SESSION_EXECUTION_INTERRUPTED
                );
                let failed = event.kind == neurust::bus::kind::SESSION_EXECUTION_FAILED;
                let reason = event.data.get("error").cloned().unwrap_or(serde_json::Value::Null);
                let data = serde_json::to_value(event).map_err(|err| err.to_string())?;
                if client_connected
                    && write_stream_frame(
                        &mut stream,
                        &Response {
                            protocol: PROTOCOL_VERSION,
                            status: "event".to_string(),
                            version: env!("CARGO_PKG_VERSION").to_string(),
                            pid: std::process::id(),
                            data,
                        },
                    )
                    .await
                    .is_err()
                {
                    client_connected = false;
                }
                if terminal {
                    if client_connected {
                        let _ = write_stream_frame(
                            &mut stream,
                            &Response {
                                protocol: PROTOCOL_VERSION,
                                status: if failed { "error" } else { "finished" }.to_string(),
                                version: env!("CARGO_PKG_VERSION").to_string(),
                                pid: std::process::id(),
                                data: serde_json::json!({"session_id": session_id, "error": reason}),
                            },
                        )
                        .await;
                    }
                    return Ok(());
                }
            }
            Ok(Ok(_)) => {}
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped))) => {
                if client_connected
                    && write_stream_frame(
                        &mut stream,
                        &Response {
                            protocol: PROTOCOL_VERSION,
                            status: "event".to_string(),
                            version: env!("CARGO_PKG_VERSION").to_string(),
                            pid: std::process::id(),
                            data: serde_json::json!({"kind": "stream_gap", "skipped": skipped}),
                        },
                    )
                    .await
                    .is_err()
                {
                    client_connected = false;
                }
            }
            Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => {
                return Err("event stream closed before the turn finished".to_string());
            }
        }
    }
}

pub(in crate::daemon) async fn write_frame<S>(
    stream: &mut S,
    response: &Response,
) -> Result<(), String>
where
    S: tokio::io::AsyncWrite + Unpin,
{
    picogent_protocol::write_response(stream, response).await
}

async fn write_stream_frame<S>(stream: &mut S, response: &Response) -> Result<(), String>
where
    S: tokio::io::AsyncWrite + Unpin,
{
    write_stream_frame_with_timeout(stream, response, STREAM_WRITE_TIMEOUT).await
}

async fn write_stream_frame_with_timeout<S>(
    stream: &mut S,
    response: &Response,
    timeout: std::time::Duration,
) -> Result<(), String>
where
    S: tokio::io::AsyncWrite + Unpin,
{
    tokio::time::timeout(timeout, write_frame(stream, response))
        .await
        .map_err(|_| "daemon stream write timed out; client is no longer keeping up".to_owned())?
}

pub(in crate::daemon) async fn handle_follow_connection<S>(
    mut stream: S,
    request: Request,
    state: Arc<UserHost>,
) -> Result<(), String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let result = async {
        let workspace = request.workspace.as_deref().ok_or("session.follow requires workspace")?;
        let mode = request.mode.as_deref().ok_or("session.follow requires mode")?;
        let session_id = request.session.as_deref().ok_or("session.follow requires session")?;
        let runtime = state.runtime(workspace, mode).await?;
        let session = runtime
            .store
            .session(session_id)
            .map_err(|err| err.to_string())?
            .filter(|session| session.project_id == runtime.project)
            .ok_or_else(|| format!("session `{session_id}` not found"))?;
        let events = runtime.bus.subscribe();
        let cursor = runtime.manager.replay_cursor(session_id).map_err(|err| err.to_string())?;
        let after = request.after.unwrap_or_default();
        if after < 0 || after > cursor {
            return Err(format!("session replay cursor {after} is outside 0..={cursor}"));
        }
        let permissions = runtime.permissions.requests(session_id).await;
        let mut questions = runtime.manager.interaction.list().await;
        questions.retain(|question| question.session_id == session_id);
        Ok::<_, String>((runtime, session, events, cursor, after, permissions, questions))
    }
    .await;

    let (_runtime, session, mut events, cursor, after, permissions, questions) = match result {
        Ok(attached) => attached,
        Err(error) => {
            return write_stream_frame(
                &mut stream,
                &Response {
                    protocol: PROTOCOL_VERSION,
                    status: "error".to_string(),
                    version: env!("CARGO_PKG_VERSION").to_string(),
                    pid: std::process::id(),
                    data: serde_json::json!({"error": error}),
                },
            )
            .await;
        }
    };
    let session_id = session.id.clone();
    write_stream_frame(
        &mut stream,
        &Response {
            protocol: PROTOCOL_VERSION,
            status: "attached".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            pid: std::process::id(),
            data: serde_json::json!({
                "session": crate::commands::session_json(&session),
                "cursor": after,
                "latest_cursor": cursor,
                "running": _runtime.manager.is_running(&session_id),
                "permissions": permissions,
                "questions": questions,
            }),
        },
    )
    .await?;

    let mut replay_cursor = after;
    loop {
        let page = match _runtime.manager.replay(&session_id, replay_cursor) {
            Ok(page) => page,
            Err(error) => {
                let _ = write_stream_frame(
                    &mut stream,
                    &Response {
                        protocol: PROTOCOL_VERSION,
                        status: "error".to_string(),
                        version: env!("CARGO_PKG_VERSION").to_string(),
                        pid: std::process::id(),
                        data: serde_json::json!({"error": error.to_string()}),
                    },
                )
                .await;
                return Ok(());
            }
        };
        let exhausted_page = page.events.len() < 1000;
        for event in page.events {
            replay_cursor = replay_cursor.max(event.seq);
            write_stream_frame(
                &mut stream,
                &Response {
                    protocol: PROTOCOL_VERSION,
                    status: "replay_event".to_string(),
                    version: env!("CARGO_PKG_VERSION").to_string(),
                    pid: std::process::id(),
                    data: serde_json::to_value(event).map_err(|err| err.to_string())?,
                },
            )
            .await?;
        }
        if exhausted_page {
            break;
        }
    }

    loop {
        match events.recv().await {
            Ok(event) if event.session_id.as_deref() == Some(&session_id) => {
                if let Some(seq) = event.seq {
                    if seq <= replay_cursor {
                        continue;
                    }
                    replay_cursor = seq;
                }
                write_stream_frame(
                    &mut stream,
                    &Response {
                        protocol: PROTOCOL_VERSION,
                        status: "live_event".to_string(),
                        version: env!("CARGO_PKG_VERSION").to_string(),
                        pid: std::process::id(),
                        data: serde_json::to_value(event).map_err(|err| err.to_string())?,
                    },
                )
                .await?;
            }
            Ok(_) => {}
            Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                let _ = write_stream_frame(
                    &mut stream,
                    &Response {
                        protocol: PROTOCOL_VERSION,
                        status: "gap".to_string(),
                        version: env!("CARGO_PKG_VERSION").to_string(),
                        pid: std::process::id(),
                        data: serde_json::json!({"cursor": replay_cursor, "skipped": skipped}),
                    },
                )
                .await;
                return Ok(());
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => return Ok(()),
        }
    }
}

#[cfg(test)]
mod stream_write_tests {
    use super::*;

    #[tokio::test]
    async fn slow_client_write_is_bounded() {
        let (mut daemon, _client) = tokio::io::duplex(1);
        let response = Response {
            protocol: PROTOCOL_VERSION,
            status: "live_event".to_owned(),
            version: "test".to_owned(),
            pid: 1,
            data: serde_json::json!({"payload": "x".repeat(4096)}),
        };

        let result = write_stream_frame_with_timeout(
            &mut daemon,
            &response,
            std::time::Duration::from_millis(10),
        )
        .await;

        assert!(result.unwrap_err().contains("timed out"));
    }
}
