use agent_client_protocol::Client;
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{
    AgentCapabilities, CancelNotification, ContentBlock, ContentChunk, InitializeRequest,
    InitializeResponse, NewSessionRequest, NewSessionResponse, PermissionOption,
    PermissionOptionKind, PromptRequest, PromptResponse, RequestPermissionOutcome,
    RequestPermissionRequest, SelectedPermissionOutcome, SessionNotification, SessionUpdate,
    StopReason, TextContent, ToolCallId, ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields,
    ToolKind,
};
use agent_client_protocol::{Agent, Error, Stdio};
use picogent_client::daemon;
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[derive(Clone)]
struct SessionBinding {
    workspace: PathBuf,
    daemon_session: String,
}

type Sessions = Arc<Mutex<HashMap<String, SessionBinding>>>;

/// Serve ACP over stdin/stdout. Agent execution remains in the Picogent daemon.
pub async fn serve() -> Result<(), String> {
    let sessions: Sessions = Arc::default();
    Agent
        .v1()
        .name("picogent")
        .on_receive_request(
            async move |request: InitializeRequest, responder, _connection| {
                responder.respond(InitializeResponse::new(request.protocol_version)
                    .agent_capabilities(AgentCapabilities::new()))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let sessions = sessions.clone();
                async move |request: NewSessionRequest, responder, _connection| {
                    if !request.additional_directories.is_empty()
                        || !request.mcp_servers.is_empty()
                        || request.system_prompt.is_some()
                    {
                        return responder.respond_with_error(Error::invalid_params().data(
                            "Picogent ACP currently accepts only the workspace root; configure MCP and instructions in Picogent first",
                        ));
                    }
                    let workspace = match canonical_workspace(&request.cwd) {
                        Ok(path) => path,
                        Err(error) => return responder.respond_with_error(Error::invalid_params().data(error)),
                    };
                    if let Err(error) = daemon::workspace_reload(&workspace).await {
                        return responder.respond_with_error(Error::internal_error().data(error));
                    }
                    match daemon::create_session(
                        &workspace,
                        "terminal",
                        daemon::CreateSessionRequest::default(),
                    ).await {
                        Ok(session) => {
                            let id = session.id.clone();
                            sessions.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(
                                id.clone(),
                                SessionBinding { workspace, daemon_session: session.id },
                            );
                            responder.respond(NewSessionResponse::new(id))
                        }
                        Err(error) => responder.respond_with_error(Error::internal_error().data(error)),
                    }
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let sessions = sessions.clone();
                async move |request: PromptRequest, responder, connection: ConnectionTo<Client>| {
                    let Some(binding) = sessions
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .get(&request.session_id.to_string())
                        .cloned()
                    else {
                        return responder.respond_with_error(Error::invalid_params().data("unknown ACP session"));
                    };
                    let text = match prompt_text(request.prompt) {
                        Ok(text) => text,
                        Err(error) => return responder.respond_with_error(Error::invalid_params().data(error)),
                    };
                    let session_id = request.session_id.to_string();
                    let prompt_connection = connection.clone();
                    let spawn = connection.spawn(async move {
                        let response =
                            run_prompt(&binding, session_id, text, &prompt_connection).await;
                        responder.respond_with_result(response)
                    });
                    spawn?;
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            {
                let sessions = sessions.clone();
                async move |notification: CancelNotification, _connection| {
                    let key = notification.session_id.to_string();
                    let Some(binding) = sessions
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .get(&key)
                        .cloned()
                    else { return Ok(()); };
                    let _ = daemon::interrupt_session(
                        &binding.workspace,
                        "terminal",
                        &binding.daemon_session,
                    ).await;
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_to(Stdio::new())
        .await
        .map_err(|error| error.to_string())
}

fn canonical_workspace(path: &Path) -> Result<PathBuf, String> {
    let canonical = std::fs::canonicalize(path)
        .map_err(|error| format!("cannot resolve ACP workspace: {error}"))?;
    if !canonical.is_dir() {
        return Err("ACP workspace must be a directory".into());
    }
    Ok(canonical)
}

fn prompt_text(blocks: Vec<ContentBlock>) -> Result<String, String> {
    let mut text = String::new();
    for block in blocks {
        match block {
            ContentBlock::Text(block) => text.push_str(&block.text),
            ContentBlock::ResourceLink(link) => {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&format!("[context resource: {} ({})]", link.name, link.uri));
            }
            _ => {
                return Err(
                    "Picogent ACP currently supports text and resource-link prompt blocks".into()
                );
            }
        }
    }
    if text.trim().is_empty() {
        return Err("ACP prompt must include text".into());
    }
    Ok(text)
}

async fn run_prompt(
    binding: &SessionBinding,
    acp_session_id: String,
    text: String,
    connection: &ConnectionTo<Client>,
) -> Result<PromptResponse, Error> {
    let after = daemon::session_cursor(&binding.workspace, &binding.daemon_session)
        .await
        .map_err(|error| Error::internal_error().data(error))?;
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<(String, Value)>();
    let workspace = binding.workspace.clone();
    let daemon_session = binding.daemon_session.clone();
    let follower = tokio::spawn(async move {
        daemon::follow(&workspace, "terminal", &daemon_session, after, |status, event| {
            let terminal = is_terminal_event(event);
            let sent = sender.send((status.to_string(), event.clone())).is_ok();
            sent && !terminal
        })
        .await
    });
    match receiver.recv().await {
        Some((status, _)) if status == "attached" => {}
        Some((_, event)) => {
            follower.abort();
            return Err(Error::internal_error().data(
                event
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("could not attach to the Picogent session event stream")
                    .to_owned(),
            ));
        }
        None => {
            follower.abort();
            return Err(Error::internal_error().data("Picogent session event stream closed"));
        }
    }
    if let Err(error) = daemon::prompt_session(
        &binding.workspace,
        "terminal",
        &binding.daemon_session,
        neurust::session::PromptInput::new(text),
        false,
    )
    .await
    {
        follower.abort();
        return Err(Error::internal_error().data(error));
    }
    let mut stop_reason = StopReason::EndTurn;
    while let Some((status, event)) = receiver.recv().await {
        if status == "gap" {
            return Err(Error::internal_error().data("Picogent event stream reported a gap"));
        }
        match event.get("type").and_then(Value::as_str).unwrap_or_default() {
            neurust::bus::kind::TEXT_DELTA => {
                if let Some(delta) = event.pointer("/data/delta").and_then(Value::as_str)
                    && !delta.is_empty()
                {
                    connection
                        .send_notification(SessionNotification::new(
                            acp_session_id.clone(),
                            SessionUpdate::AgentMessageChunk(ContentChunk::new(
                                ContentBlock::Text(TextContent::new(delta)),
                            )),
                        ))
                        .map_err(|error| Error::internal_error().data(error.to_string()))?;
                }
            }
            neurust::bus::kind::PERMISSION_ASKED => {
                let data = event.get("data").cloned().unwrap_or(Value::Null);
                let Some(id) = data.get("id").and_then(Value::as_str).filter(|id| !id.is_empty())
                else {
                    return Err(
                        Error::internal_error().data("permission event omitted its request id")
                    );
                };
                let reply = match request_permission(connection, &acp_session_id, &data).await {
                    Ok(reply) => reply,
                    Err(error) => {
                        let _ = daemon::reply_permission(&binding.workspace, id, "reject").await;
                        return Err(error);
                    }
                };
                let choice = match reply.as_str() {
                    "once" => "once",
                    "always" => "always",
                    _ => "reject",
                };
                let _ = daemon::reply_permission(&binding.workspace, id, choice).await;
            }
            neurust::bus::kind::QUESTION_ASKED => {
                let data = event.get("data").cloned().unwrap_or(Value::Null);
                if let Some(questions) = data.get("questions").and_then(Value::as_array) {
                    for question in questions {
                        if let Some(id) = question.get("id").and_then(Value::as_str) {
                            let _ = daemon::answer_interaction(
                                &binding.workspace,
                                id,
                                daemon::InteractionAnswer::Cancelled,
                            )
                            .await;
                        }
                    }
                }
                connection
                    .send_notification(SessionNotification::new(
                        acp_session_id.clone(),
                        SessionUpdate::AgentMessageChunk(ContentChunk::new(
                            ContentBlock::Text(TextContent::new(
                                "Picogent question dialogs are unavailable in this ACP client; the question was cancelled.",
                            )),
                        )),
                    ))
                    .map_err(|error| Error::internal_error().data(error.to_string()))?;
            }
            neurust::bus::kind::SESSION_EXECUTION_INTERRUPTED => {
                stop_reason = StopReason::Cancelled
            }
            neurust::bus::kind::SESSION_EXECUTION_FAILED => stop_reason = StopReason::Refusal,
            _ => {}
        }
        if is_terminal_event(&event) {
            break;
        }
    }
    match follower.await {
        Ok(Ok(_)) => Ok(PromptResponse::new(stop_reason)),
        Ok(Err(error)) => Err(Error::internal_error().data(error)),
        Err(error) => Err(Error::internal_error().data(error.to_string())),
    }
}

async fn request_permission(
    connection: &ConnectionTo<Client>,
    session_id: &str,
    data: &Value,
) -> Result<String, Error> {
    let id = data.get("id").and_then(Value::as_str).unwrap_or_default();
    let action = data.get("action").and_then(Value::as_str).unwrap_or("tool");
    let message = data.get("message").and_then(Value::as_str).unwrap_or(action);
    let options = vec![
        PermissionOption::new("once", "Allow once", PermissionOptionKind::AllowOnce),
        PermissionOption::new("always", "Allow always", PermissionOptionKind::AllowAlways),
        PermissionOption::new("reject", "Reject", PermissionOptionKind::RejectOnce),
    ];
    let call = ToolCallUpdate::new(
        ToolCallId::new(id.to_owned()),
        ToolCallUpdateFields::new()
            .kind(ToolKind::Other)
            .status(ToolCallStatus::Pending)
            .title(message.to_owned())
            .name(action.to_owned())
            .raw_input(Some(data.clone())),
    );
    let response = connection
        .send_request(RequestPermissionRequest::new(session_id.to_owned(), call, options))
        .block_task()
        .await?;
    match response.outcome {
        RequestPermissionOutcome::Selected(SelectedPermissionOutcome { option_id, .. }) => {
            Ok(option_id.to_string())
        }
        RequestPermissionOutcome::Cancelled => Ok("reject".into()),
        _ => Ok("reject".into()),
    }
}

fn is_terminal_event(event: &Value) -> bool {
    matches!(
        event.get("type").and_then(Value::as_str),
        Some(neurust::bus::kind::SESSION_EXECUTION_SUCCEEDED)
            | Some(neurust::bus::kind::SESSION_EXECUTION_FAILED)
            | Some(neurust::bus::kind::SESSION_EXECUTION_INTERRUPTED)
    )
}

#[cfg(test)]
mod tests {
    use super::{is_terminal_event, prompt_text};
    use agent_client_protocol::v1::schema::{ContentBlock, ResourceLink, TextContent};
    use serde_json::json;

    #[test]
    fn prompt_text_preserves_text_and_formats_resource_links() {
        let prompt = prompt_text(vec![
            ContentBlock::Text(TextContent::new("Inspect this")),
            ContentBlock::ResourceLink(ResourceLink::new("notes", "file:///notes.md")),
        ])
        .expect("text and linked context are supported");
        assert_eq!(prompt, "Inspect this\n[context resource: notes (file:///notes.md)]");
    }

    #[test]
    fn prompt_text_rejects_empty_input() {
        assert!(prompt_text(Vec::new()).is_err());
        assert!(prompt_text(vec![ContentBlock::Text(TextContent::new("  "))]).is_err());
    }

    #[test]
    fn terminal_event_detection_matches_execution_lifecycle() {
        assert!(is_terminal_event(&json!({"type": "session.execution.succeeded"})));
        assert!(is_terminal_event(&json!({"type": "session.execution.failed"})));
        assert!(is_terminal_event(&json!({"type": "session.execution.interrupted"})));
        assert!(!is_terminal_event(&json!({"type": "text.delta"})));
    }
}
