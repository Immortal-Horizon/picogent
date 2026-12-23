//! Shared session admission and execution observation for daemon-owned runs.
//!
//! Front ends and schedulers keep their own presentation, policy resolution,
//! and cancellation rules. They use this service for the common boundary where
//! a durable session is resolved and a prompt is admitted to Neurust.

use crate::runtime::Runtime;
use neurust::bus::Event;
use neurust::permission::Mode;
use neurust::session::{CreateOptions, PromptInput};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, OnceLock, Weak};

pub struct RunService<'a> {
    runtime: &'a Runtime,
}

pub enum SessionSelection<'a> {
    Existing(&'a str),
    ContinueLast,
    Create { id: Option<&'a str> },
}

pub struct SessionRequest<'a> {
    pub selection: SessionSelection<'a>,
    pub agent: Option<&'a str>,
    pub model: Option<&'a str>,
    pub permission_mode: Mode,
}

pub struct RunAdmission {
    pub session: neurust_store::Session,
    pub events: tokio::sync::broadcast::Receiver<Event>,
    /// Durable-log watermark captured before prompt admission.
    pub replay_cursor: i64,
    pub has_active_turn: bool,
}

pub struct DurableTerminal {
    pub seq: i64,
    pub kind: String,
    pub data: serde_json::Value,
}

pub struct StartRequest<'a> {
    pub text: &'a str,
    pub session: Option<&'a str>,
    pub continue_last: bool,
    pub model: Option<&'a str>,
    pub agent: Option<&'a str>,
    pub new_session_id: Option<&'a str>,
    pub submission_id: Option<&'a str>,
    pub permission_mode: Mode,
}

pub struct StartedExecution {
    pub session: neurust_store::Session,
    pub events: tokio::sync::broadcast::Receiver<Event>,
    pub model: String,
    pub agent: String,
    pub deny_note: bool,
    pub has_turn: bool,
    pub replay_cursor: i64,
}

impl<'a> RunService<'a> {
    pub fn new(runtime: &'a Runtime) -> Self {
        Self { runtime }
    }

    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<Event> {
        self.runtime.bus.subscribe()
    }

    /// Resolves a session, runs preflight once, and durably admits a prompt.
    /// Presentation and event rendering belong to the caller.
    pub async fn start(&self, request: StartRequest<'_>) -> Result<StartedExecution, String> {
        if request.text.trim().is_empty() && request.session.is_none() {
            return Err("nothing to do: pass a prompt, or --session <id>".to_owned());
        }

        let events = self.subscribe();
        let selection = if let Some(id) = request.session {
            SessionSelection::Existing(id)
        } else if request.continue_last {
            SessionSelection::ContinueLast
        } else {
            SessionSelection::Create { id: request.new_session_id }
        };
        let session = self
            .resolve_session(SessionRequest {
                selection,
                agent: request.agent,
                model: request.model,
                permission_mode: request.permission_mode,
            })
            .await?;
        let model = self.runtime.describe_model(request.model);
        let agent = request.agent.unwrap_or("build").to_owned();
        let deny_note = session.permission_mode == Mode::DenyAll;
        if request.text.trim().is_empty() {
            let replay_cursor = self
                .runtime
                .manager
                .replay_cursor(&session.id)
                .map_err(|error| error.to_string())?;
            return Ok(StartedExecution {
                session,
                events,
                model,
                agent,
                deny_note,
                has_turn: false,
                replay_cursor,
            });
        }

        let submission_id =
            request.submission_id.map(str::to_owned).unwrap_or_else(neurust::id::inbox);
        let commands = self.runtime.commands();
        let expansion =
            expand_command_once(self.runtime, &session.id, &submission_id, request.text, &commands)
                .await?;
        let text =
            expansion.as_ref().map_or_else(|| request.text.to_owned(), |item| item.text.clone());
        if let Some(expansion) = &expansion {
            if let Some(agent) = &expansion.agent {
                self.runtime.manager.switch_agent(&session.id, agent).await.map_err(|error| {
                    format!("/{} wants agent `{agent}`: {error}", expansion.command)
                })?;
            }
            if let Some(model) = &expansion.model {
                self.runtime.manager.switch_model(&session.id, model).await.map_err(|error| {
                    format!("/{} wants model `{model}`: {error}", expansion.command)
                })?;
            }
        }
        let input = PromptInput {
            id: Some(submission_id),
            text,
            agent: request.agent.map(str::to_owned),
            ..Default::default()
        };
        // Persisting the session's mode in `resolve_session` is not enough:
        // another run may update it while this request expands a command.
        // Install the mode atomically with this prompt so each admitted turn
        // keeps the policy selected by its own caller.
        let admitted = self
            .admit_with_receiver(&session.id, input, Some(request.permission_mode), events)
            .await?;
        Ok(StartedExecution {
            session: admitted.session,
            events: admitted.events,
            model,
            agent,
            deny_note,
            has_turn: admitted.has_active_turn,
            replay_cursor: admitted.replay_cursor,
        })
    }

    /// Resolves or creates a session and applies choices requested for this run.
    pub async fn resolve_session(
        &self,
        request: SessionRequest<'_>,
    ) -> Result<neurust_store::Session, String> {
        let manager = &self.runtime.manager;
        let (selected, create_id, apply_run_choices) = match request.selection {
            SessionSelection::Existing(id) => {
                (Some(manager.get(id).await.map_err(|error| error.to_string())?), None, true)
            }
            SessionSelection::ContinueLast => (
                manager.list(1).await.map_err(|error| error.to_string())?.into_iter().next(),
                None,
                true,
            ),
            SessionSelection::Create { id: Some(id) }
                if self.runtime.store.session(id).map_err(|error| error.to_string())?.is_some() =>
            {
                (Some(manager.get(id).await.map_err(|error| error.to_string())?), None, false)
            }
            SessionSelection::Create { id } => (None, id, false),
        };

        if let Some(session) = selected {
            let session = self.ensure_session_in_workspace(session)?;
            if apply_run_choices {
                manager
                    .set_mode(&session.id, request.permission_mode)
                    .await
                    .map_err(|error| error.to_string())?;
                if let Some(agent) = request.agent {
                    manager
                        .switch_agent(&session.id, agent)
                        .await
                        .map_err(|error| format!("cannot select agent `{agent}`: {error}"))?;
                }
                if let Some(model) = request.model {
                    manager
                        .switch_model(&session.id, model)
                        .await
                        .map_err(|error| format!("cannot select model `{model}`: {error}"))?;
                }
            }
            return manager.get(&session.id).await.map_err(|error| error.to_string());
        }

        let options = CreateOptions {
            id: create_id.map(str::to_owned),
            title: None,
            agent: request.agent.map(str::to_owned),
            model: request.model.map(str::to_owned),
            permission_mode: Some(request.permission_mode),
            ..Default::default()
        };
        manager.create(options).await.map_err(|error| error.to_string())
    }

    fn ensure_session_in_workspace(
        &self,
        session: neurust_store::Session,
    ) -> Result<neurust_store::Session, String> {
        if session.project_id == self.runtime.project {
            Ok(session)
        } else {
            Err(format!("session `{}` not found in this workspace", session.id))
        }
    }

    /// Subscribes before admission, then submits under either the durable
    /// session policy or an atomically selected mode. The returned receiver is
    /// only a live notification channel; callers recover missed events from the
    /// durable session log.
    pub async fn admit(
        &self,
        session_id: &str,
        input: PromptInput,
        mode: Option<Mode>,
    ) -> Result<RunAdmission, String> {
        self.admit_with_receiver(session_id, input, mode, self.subscribe()).await
    }

    /// Admits using a receiver captured by the caller before earlier
    /// preparation work, such as command expansion, began.
    pub async fn admit_with_receiver(
        &self,
        session_id: &str,
        input: PromptInput,
        mode: Option<Mode>,
        events: tokio::sync::broadcast::Receiver<Event>,
    ) -> Result<RunAdmission, String> {
        let delivery = input.delivery;
        let submission_id = input.id.clone();
        let requested_identity =
            submission_id.as_ref().map(|_| prompt_identity(&input)).transpose()?;
        let manager = &self.runtime.manager;
        let replay_cursor = manager.replay_cursor(session_id).map_err(|error| error.to_string())?;
        let already_admitted = match submission_id.as_deref() {
            Some(id) => self
                .runtime
                .store
                .inbox_item(id, session_id)
                .map_err(|error| error.to_string())?
                .is_some(),
            None => false,
        };
        if let Some(mode) = mode {
            match delivery {
                neurust::log::Delivery::Queue => {
                    manager.queue_with_mode(session_id, input, mode).await
                }
                _ => manager.prompt_with_mode(session_id, input, mode).await,
            }
        } else {
            match delivery {
                neurust::log::Delivery::Queue => manager.queue(session_id, input).await,
                _ => manager.prompt(session_id, input).await,
            }
        }
        .map_err(|error| error.to_string())?;
        if let (Some(id), Some(requested_identity)) =
            (submission_id.as_deref(), requested_identity.as_ref())
        {
            let Some(item) =
                self.runtime.store.inbox_item(id, session_id).map_err(|error| error.to_string())?
            else {
                return Err(format!(
                    "submission ID `{id}` is already used by another session or operation"
                ));
            };
            let admitted_input: PromptInput = serde_json::from_str(&item.payload)
                .map_err(|error| format!("cannot inspect durable submission `{id}`: {error}"))?;
            if prompt_identity(&admitted_input)? != *requested_identity {
                return Err(format!(
                    "submission ID `{id}` was already used for different prompt input"
                ));
            }
        }
        let session = manager.get(session_id).await.map_err(|error| error.to_string())?;
        // `resume()` only queues an actor command. A newly admitted prompt can
        // therefore be durable before the actor publishes its running state.
        // Mark new admissions active unconditionally and use the durable inbox
        // row to recognize an older, still-undelivered duplicate. Completed
        // duplicate submissions can return their transcript immediately.
        let pending_duplicate = if already_admitted {
            match submission_id.as_deref() {
                Some(id) => self
                    .runtime
                    .store
                    .inbox_item(id, session_id)
                    .map_err(|error| error.to_string())?
                    .is_some_and(|item| item.delivered_at.is_none() && item.cancelled_at.is_none()),
                None => false,
            }
        } else {
            true
        };
        Ok(RunAdmission {
            session,
            events,
            replay_cursor,
            has_active_turn: manager.is_running(session_id) || pending_duplicate,
        })
    }

    pub async fn install_tool_policy(
        &self,
        session_id: &str,
        policy: neurust::permission::ToolAccessPolicy,
    ) -> Result<(), String> {
        self.runtime
            .manager
            .set_session_tool_access_policy(session_id, Some(policy))
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn install_instruction_snapshot(
        &self,
        session_id: &str,
        instructions: Vec<neurust::instructions::Instruction>,
    ) -> Result<(), String> {
        self.runtime
            .manager
            .set_session_instruction_overrides(session_id, instructions)
            .await
            .map_err(|error| error.to_string())
    }

    /// Requests interruption and confirms the engine reached idle within the
    /// caller's grace period. A false result means the caller must persist an
    /// uncertain outcome rather than treating the work as safely stopped.
    pub async fn interrupt_and_wait(&self, session_id: &str, grace: std::time::Duration) -> bool {
        let _ = self.runtime.manager.interrupt(session_id).await;
        self.runtime.manager.await_idle_timeout(session_id, grace).await.is_ok()
    }

    /// Advances a durable cursor and returns the first terminal event after it.
    /// Live broadcasts keep output responsive; this replay check lets callers
    /// reconcile a lost terminal notification and finish instead of waiting
    /// forever. Ephemeral runtimes simply return no durable event.
    pub fn poll_terminal(
        &self,
        session_id: &str,
        cursor: &mut i64,
    ) -> Result<Option<DurableTerminal>, String> {
        let page =
            self.runtime.manager.replay(session_id, *cursor).map_err(|error| error.to_string())?;
        for event in page.events {
            *cursor = (*cursor).max(event.seq);
            if is_terminal(&event.kind) {
                let data = serde_json::from_str(&event.payload).unwrap_or(serde_json::Value::Null);
                return Ok(Some(DurableTerminal { seq: event.seq, kind: event.kind, data }));
            }
        }
        *cursor = (*cursor).max(page.cursor);
        Ok(None)
    }
}

fn prompt_identity(input: &PromptInput) -> Result<serde_json::Value, String> {
    serde_json::to_value((
        &input.text,
        &input.response_style,
        &input.attachments,
        &input.agent,
        &input.delivery,
    ))
    .map_err(|error| format!("cannot encode prompt identity: {error}"))
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum PreflightRecord {
    Started { input_sha256: String },
    Completed { input_sha256: String, expansion: neurust::command::Expansion },
}

impl PreflightRecord {
    fn resolve(self, input_sha256: &str) -> Result<neurust::command::Expansion, String> {
        match self {
            Self::Completed { input_sha256: recorded, expansion } if recorded == input_sha256 => {
                Ok(expansion)
            }
            Self::Started { input_sha256: recorded } if recorded == input_sha256 => Err(
                "command shell preflight outcome is uncertain; it was not repeated. Inspect its effects, then resubmit with a new submission ID".to_owned(),
            ),
            _ => Err("command submission ID was already used for different command input".to_owned()),
        }
    }
}

static PREFLIGHT_LOCKS: OnceLock<std::sync::Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>> =
    OnceLock::new();

pub(crate) async fn expand_command_once(
    runtime: &Runtime,
    session_id: &str,
    submission_id: &str,
    text: &str,
    commands: &[neurust::command::Command],
) -> Result<Option<neurust::command::Expansion>, String> {
    let Some(plan) = neurust::command::plan(text, commands) else {
        return Ok(None);
    };
    let shell_steps = plan
        .segments
        .iter()
        .filter_map(|segment| match segment {
            neurust::command::CommandSegment::Shell(command) => Some(command.clone()),
            neurust::command::CommandSegment::Text(_) => None,
        })
        .collect::<Vec<_>>();
    if shell_steps.is_empty() {
        return plan
            .finish(&[])
            .map(Some)
            .ok_or_else(|| "command expansion did not receive every shell result".to_owned());
    }

    let lock_key = format!("{}\0{session_id}\0{submission_id}", runtime.project);
    let lock = {
        let locks = PREFLIGHT_LOCKS.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
        let mut locks = locks.lock().map_err(|_| "command preflight lock poisoned".to_owned())?;
        locks.retain(|_, lock| lock.strong_count() > 0);
        if let Some(lock) = locks.get(&lock_key).and_then(Weak::upgrade) {
            lock
        } else {
            let lock = Arc::new(tokio::sync::Mutex::new(()));
            locks.insert(lock_key.clone(), Arc::downgrade(&lock));
            lock
        }
    };
    let _guard = lock.lock().await;
    let input_sha256 = {
        use sha2::Digest as _;
        let digest = sha2::Sha256::digest(text.as_bytes());
        digest.iter().map(|byte| format!("{byte:02x}")).collect::<String>()
    };
    let storage_key = {
        use sha2::Digest as _;
        let digest = sha2::Sha256::digest(lock_key.as_bytes());
        format!(
            "picogent.command_preflight.v1:{}",
            digest.iter().map(|byte| format!("{byte:02x}")).collect::<String>()
        )
    };

    if let Some(value) = runtime.store.kv_get(&storage_key).map_err(|error| error.to_string())? {
        let record: PreflightRecord = serde_json::from_value(value)
            .map_err(|error| format!("cannot decode durable command preflight state: {error}"))?;
        return record.resolve(&input_sha256).map(Some);
    }

    let started = PreflightRecord::Started { input_sha256: input_sha256.clone() };
    runtime
        .store
        .kv_set(&storage_key, &serde_json::to_value(started).map_err(|error| error.to_string())?)
        .map_err(|error| format!("cannot persist command preflight admission: {error}"))?;
    let mut outputs = Vec::with_capacity(shell_steps.len());
    for command in shell_steps {
        outputs.push(
            runtime
                .manager
                .preflight_shell(session_id, &command)
                .await
                .map_err(|error| error.to_string())?,
        );
    }
    let expansion = plan
        .finish(&outputs)
        .ok_or_else(|| "command expansion did not receive every shell result".to_owned())?;
    let completed = PreflightRecord::Completed { input_sha256, expansion: expansion.clone() };
    runtime
        .store
        .kv_set(&storage_key, &serde_json::to_value(completed).map_err(|error| error.to_string())?)
        .map_err(|error| {
            format!(
                "command shell preflight completed but its result could not be persisted; resubmission is blocked as uncertain: {error}"
            )
        })?;
    Ok(Some(expansion))
}

fn is_terminal(kind: &str) -> bool {
    matches!(
        kind,
        neurust::bus::kind::SESSION_EXECUTION_SUCCEEDED
            | neurust::bus::kind::SESSION_EXECUTION_FAILED
            | neurust::bus::kind::SESSION_EXECUTION_INTERRUPTED
    )
}

#[cfg(test)]
mod preflight_tests {
    use super::{PreflightRecord, prompt_identity};
    use neurust::session::PromptInput;

    fn expansion() -> neurust::command::Expansion {
        neurust::command::Expansion {
            text: "expanded".to_string(),
            command: "review".to_string(),
            agent: None,
            model: None,
            subagent: false,
        }
    }

    #[test]
    fn completed_shell_preflight_is_reused_for_the_same_input() {
        let record = PreflightRecord::Completed {
            input_sha256: "same-input".to_string(),
            expansion: expansion(),
        };
        assert_eq!(record.resolve("same-input").unwrap(), expansion());
    }

    #[test]
    fn uncertain_shell_preflight_is_not_repeated() {
        let record = PreflightRecord::Started { input_sha256: "same-input".to_string() };
        let error = record.resolve("same-input").unwrap_err();
        assert!(error.contains("outcome is uncertain"));
        assert!(error.contains("new submission ID"));
    }

    #[test]
    fn submission_id_cannot_be_reused_for_different_input() {
        let record = PreflightRecord::Completed {
            input_sha256: "original-input".to_string(),
            expansion: expansion(),
        };
        assert!(record.resolve("different-input").unwrap_err().contains("different command input"));
    }

    #[test]
    fn prompt_identity_ignores_admission_policy_but_covers_user_content() {
        let original = PromptInput {
            id: Some("sub_1".to_owned()),
            text: "same prompt".to_owned(),
            ..Default::default()
        };
        let mut admitted = original.clone();
        admitted.permission_mode = Some(neurust::permission::Mode::DenyAll);
        admitted.policy_generation = Some(4);
        assert_eq!(prompt_identity(&original).unwrap(), prompt_identity(&admitted).unwrap());

        admitted.text = "different prompt".to_owned();
        assert_ne!(prompt_identity(&original).unwrap(), prompt_identity(&admitted).unwrap());
    }
}
