//! Run admission and durable event streaming over one RPC connection.

use super::super::policy::client_mode as permission_mode;
use super::super::user_host::UserHost;
use picogent_protocol::{PROTOCOL_VERSION, Request, Response, RunRequest};
use std::sync::Arc;

const STREAM_WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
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
    let run_service = crate::run_service::RunService::new(&_runtime);
    loop {
        match run_service.observe_next(&session_id, &mut started.events, &mut replay_cursor).await?
        {
            crate::run_service::ExecutionObservation::Pending => {}
            crate::run_service::ExecutionObservation::DurableTerminal(terminal) => {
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
            crate::run_service::ExecutionObservation::Live(event) => {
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
            crate::run_service::ExecutionObservation::Gap { skipped } => {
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
            crate::run_service::ExecutionObservation::Closed => {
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
                "session": crate::session_wire::session_json(&session),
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
