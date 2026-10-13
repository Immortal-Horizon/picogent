//! Live application state. Every field is derived from the store or the event
//! bus — nothing here invents content the model did not produce.

use crate::runtime::Runtime;
use picogent_core::bus::{kind, Event};
use picogent_core::session::{CreateOptions, PromptInput};
use picogent_store::{PartKind, Role};

/// One renderable line of the transcript.
#[derive(Clone, Debug)]
pub enum Row {
    User { text: String },
    Assistant { text: String },
    Reasoning { text: String },
    Tool {
        id: String,
        name: String,
        status: String,
        detail: String,
        failed: bool,
    },
    Notice { text: String },
}

impl Row {
    fn set_tool_detail(&mut self, id: &str, status: &str, detail: &str, failed: bool) -> bool {
        match self {
            Row::Tool { id: tool_id, status: s, detail: d, failed: f, .. } if tool_id == id => {
                *s = status.to_string();
                *d = detail.to_string();
                *f = failed;
                true
            }
            _ => false,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Theme {
    Dark,
    Light,
}

pub struct App {
    pub theme: Theme,
    /// Sessions available for switching, newest first.
    pub sessions: Vec<picogent_store::Session>,
    pub session_index: usize,
    pub session_id: Option<String>,
    pub rows: Vec<Row>,
    pub composer: String,
    pub running: bool,
    pub status: String,
    /// The permission request currently awaiting an answer.
    pub ask: Option<Ask>,
    pub show_sessions: bool,
    pub show_palette: bool,
    pub palette_filter: String,
    pub palette_index: usize,
    pub should_quit: bool,
    pub scroll: usize,
    /// Rows that fit on screen; the renderer keeps this current.
    pub viewport: usize,
    /// Text received for the in-flight assistant message.
    streaming: String,
    /// The assistant message currently being streamed into.
    streaming_id: Option<String>,
}

pub struct Ask {
    pub id: String,
    pub action: String,
    pub resources: Vec<String>,
}

impl App {
    pub fn new(runtime: &Runtime) -> Self {
        let sessions = runtime.sessions(20);
        let session_id = sessions.first().map(|session| session.id.clone());
        let mut app = App {
            theme: Theme::Dark,
            sessions,
            session_index: 0,
            session_id,
            rows: Vec::new(),
            composer: String::new(),
            running: false,
            status: String::new(),
            ask: None,
            show_sessions: false,
            show_palette: false,
            palette_filter: String::new(),
            palette_index: 0,
            should_quit: false,
            scroll: 0,
            viewport: 20,
            streaming: String::new(),
            streaming_id: None,
        };
        app.load_current(runtime);
        app
    }

    /// Rebuilds the transcript from the store. Called on open and on switch.
    pub fn load_current(&mut self, runtime: &Runtime) {
        self.rows.clear();
        self.streaming.clear();
        self.streaming_id = None;
        let Some(session_id) = self.session_id.clone() else {
            self.status = "no session".to_string();
            return;
        };
        let Ok(history) = runtime.store.messages_with_parts(&session_id, 500) else {
            self.status = "could not read the transcript".to_string();
            return;
        };
        for entry in &history {
            for part in &entry.parts {
                match part.kind {
                    PartKind::Text => {
                        let text = part.text.clone().unwrap_or_default();
                        if text.trim().is_empty() {
                            continue;
                        }
                        match entry.message.role {
                            Role::User => self.rows.push(Row::User { text }),
                            Role::Assistant => self.rows.push(Row::Assistant { text }),
                            Role::System => self.rows.push(Row::Notice { text }),
                        }
                    }
                    PartKind::Reasoning => {
                        let text = part.text.clone().unwrap_or_default();
                        if !text.trim().is_empty() {
                            self.rows.push(Row::Reasoning { text });
                        }
                    }
                    PartKind::Tool => {
                        let failed = part.tool_error.is_some();
                        let detail = part
                            .tool_error
                            .clone()
                            .or_else(|| part.tool_output.clone())
                            .unwrap_or_default();
                        // Key on the call id so live events update this row.
                        let key = part
                            .tool_call_id
                            .clone()
                            .unwrap_or_else(|| part.id.clone());
                        self.rows.push(Row::Tool {
                            id: key,
                            name: part.tool_name.clone().unwrap_or_else(|| "tool".into()),
                            status: status_text(part.tool_status),
                            detail: first_line(&detail),
                            failed,
                        });
                    }
                }
            }
        }
        self.scroll_to_end();
    }

    /// Folds one bus event into the view.
    pub fn on_event(&mut self, runtime: &Runtime, event: &Event) {
        // Only the open session's events reach the transcript.
        if event.session_id.as_deref() != self.session_id.as_deref() {
            return;
        }
        match event.kind.as_str() {
            kind::STEP_STARTED => {
                self.begin_step(&event.data);
            }
            kind::TEXT_DELTA => {
                if let Some(delta) = event.data.get("delta").and_then(|value| value.as_str()) {
                    self.push_text(delta);
                }
            }
            kind::REASONING_DELTA => {
                if let Some(delta) = event.data.get("delta").and_then(|value| value.as_str()) {
                    self.push_reasoning(delta);
                }
            }
            kind::MESSAGE_PART_UPDATED => self.on_part(&event.data),
            kind::TOOL_CALLED => {
                if let (Some(id), Some(name)) = (
                    event.data.get("id").and_then(|v| v.as_str()),
                    event.data.get("name").and_then(|v| v.as_str()),
                ) {
                    self.upsert_tool(id, name, "running", "", false);
                }
            }
            kind::PERMISSION_ASKED => self.on_permission_ask(&event.data),
            kind::SESSION_EXECUTION_STARTED => {
                self.running = true;
                self.status = "working".to_string();
            }
            kind::SESSION_EXECUTION_SUCCEEDED => self.finish("done", true),
            kind::SESSION_EXECUTION_FAILED => {
                let error = event
                    .data
                    .get("error")
                    .and_then(|value| value.as_str())
                    .unwrap_or("failed")
                    .to_string();
                self.finish(&error, false);
            }
            kind::SESSION_EXECUTION_INTERRUPTED => self.finish("interrupted", false),
            _ => {}
        }
        // Refresh the session list so titles and costs stay current.
        if event.kind.starts_with("session.") {
            self.sessions = runtime.sessions(20);
        }
    }

    fn begin_step(&mut self, data: &serde_json::Value) {
        let id = data
            .get("assistantMessageID")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .to_string();
        self.streaming_id = Some(id);
        self.streaming.clear();
    }

    fn push_text(&mut self, delta: &str) {
        self.streaming.push_str(delta);
        if let Some(Row::Assistant { text }) = self.rows.last_mut() {
            text.push_str(delta);
            self.scroll_to_end();
            return;
        }
        if self.streaming_id.is_some() {
            self.rows.push(Row::Assistant { text: self.streaming.clone() });
            self.scroll_to_end();
        }
    }

    fn push_reasoning(&mut self, delta: &str) {
        match self.rows.last_mut() {
            Some(Row::Reasoning { text }) => text.push_str(delta),
            _ => self.rows.push(Row::Reasoning { text: delta.to_string() }),
        }
        self.scroll_to_end();
    }

    fn on_part(&mut self, data: &serde_json::Value) {
        // Tool parts carry `tool_name`; text parts do not.
        let Some(name) = data.get("tool_name").and_then(|value| value.as_str()) else {
            return;
        };
        // `session.tool.called` identifies a call by its call id, while the part
        // is keyed by part id. Prefer the call id so both events land on the
        // same row instead of producing two.
        let key = data
            .get("tool_call_id")
            .and_then(|value| value.as_str())
            .or_else(|| data.get("id").and_then(|value| value.as_str()))
            .unwrap_or_default();
        let status = data
            .get("tool_status")
            .and_then(|value| value.as_str())
            .unwrap_or("running");
        let error = data.get("tool_error").and_then(|value| value.as_str());
        let output = data.get("tool_output").and_then(|value| value.as_str());
        let detail = first_line(error.or(output).unwrap_or_default());
        let failed = error.is_some();
        self.upsert_tool(key, name, status, &detail, failed);
    }

    fn upsert_tool(&mut self, id: &str, name: &str, status: &str, detail: &str, failed: bool) {
        let key = format!("tool:{id}");
        for row in self.rows.iter_mut() {
            if row.set_tool_detail(&key, status, detail, failed) {
                return;
            }
        }
        self.rows.push(Row::Tool {
            id: key,
            name: name.to_string(),
            status: status.to_string(),
            detail: detail.to_string(),
            failed,
        });
        self.scroll_to_end();
    }

    fn on_permission_ask(&mut self, data: &serde_json::Value) {
        let id = data.get("id").and_then(|value| value.as_str()).unwrap_or_default();
        let action = data.get("action").and_then(|value| value.as_str()).unwrap_or("tool");
        let resources = data
            .get("resources")
            .and_then(|value| value.as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str())
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if id.is_empty() {
            return;
        }
        self.ask = Some(Ask { id: id.to_string(), action: action.to_string(), resources });
    }

    fn finish(&mut self, message: &str, ok: bool) {
        self.running = false;
        self.streaming.clear();
        self.streaming_id = None;
        self.status = message.to_string();
        if !ok {
            self.rows.push(Row::Notice { text: message.to_string() });
        }
        self.scroll_to_end();
    }

    pub fn submit(&mut self, runtime: &Runtime, tokio: &tokio::runtime::Handle) {
        let text = self.composer.trim().to_string();
        if text.is_empty() || self.running {
            return;
        }
        if self.session_id.is_none() {
            match tokio.block_on(runtime.manager.create(CreateOptions::default())) {
                Ok(session) => {
                    self.session_id = Some(session.id.clone());
                    self.sessions = runtime.sessions(20);
                }
                Err(err) => {
                    self.status = format!("could not create a session: {err}");
                    return;
                }
            }
        }
        let Some(session_id) = self.session_id.clone() else { return };
        let input = PromptInput::new(text.clone());
        if let Err(err) = tokio.block_on(runtime.manager.prompt(&session_id, input)) {
            self.status = format!("could not send the prompt: {err}");
            return;
        }
        self.rows.push(Row::User { text });
        self.composer.clear();
        self.running = true;
        self.status = "working".to_string();
        self.scroll_to_end();
    }

    pub fn interrupt(&mut self, runtime: &Runtime, tokio: &tokio::runtime::Handle) {
        let Some(session_id) = self.session_id.clone() else { return };
        if tokio
            .block_on(runtime.manager.interrupt(&session_id))
            .is_err()
        {
            self.status = "could not interrupt".to_string();
        }
    }

    pub fn reply_permission(
        &mut self,
        runtime: &Runtime,
        tokio: &tokio::runtime::Handle,
        reply: &str,
    ) {
        let Some(ask) = self.ask.take() else { return };
        if let Err(err) = tokio.block_on(runtime.permissions.reply(&ask.id, reply.to_string())) {
            self.status = format!("could not reply: {err}");
        }
    }

    pub fn new_session(&mut self, runtime: &Runtime, tokio: &tokio::runtime::Handle) {
        match tokio.block_on(runtime.manager.create(CreateOptions::default())) {
            Ok(session) => {
                self.session_id = Some(session.id.clone());
                self.rows.clear();
                self.composer.clear();
                self.status = "new session".to_string();
                self.sessions = runtime.sessions(20);
            }
            Err(err) => self.status = format!("could not create a session: {err}"),
        }
    }

    pub fn open(&mut self, runtime: &Runtime, index: usize) {
        let Some(session) = self.sessions.get(index) else { return };
        self.session_id = Some(session.id.clone());
        self.session_index = index;
        self.show_sessions = false;
        self.scroll = 0;
        self.load_current(runtime);
    }

    pub fn scroll_by(&mut self, delta: isize) {
        let max = self.rows.len().saturating_sub(1);
        let next = (self.scroll as isize + delta).clamp(0, max as isize);
        self.scroll = next as usize;
    }

    pub fn scroll_to_end(&mut self) {
        self.scroll = self.rows.len().saturating_sub(self.viewport);
    }

    /// Runs one palette command.
    ///
    /// On `App` rather than free-standing so every command reaches the same
    /// session, the same status line and the same row list — and so the palette's
    /// honesty test can compare the palette against this one match.
    pub fn command(
        &mut self,
        runtime: &Runtime,
        tokio: &tokio::runtime::Handle,
        line: &str,
    ) {
        let mut parts = line.splitn(2, char::is_whitespace);
        let command = parts.next().unwrap_or_default().to_lowercase();
        // `/rename <title>` is one command with an argument, so the rest of the
        // line is the argument and not a second word.
        let argument = parts.next().unwrap_or_default().trim();

        match command.as_str() {
            "/new" => self.new_session(runtime, tokio),
            "/interrupt" => {
                if !self.running {
                    self.rows.push(Row::Notice { text: "nothing is running".into() });
                } else {
                    self.interrupt(runtime, tokio);
                }
            }
            "/sessions" => self.show_sessions = true,
            "/rename" => self.rename(runtime, tokio, argument),
            "/fork" => self.fork(runtime, tokio),
            "/revert" => self.revert(runtime, tokio),
            "/stats" => self.stats(runtime),
            "/reload" => self.reload(runtime, tokio),
            "/theme" => {
                self.theme = match self.theme {
                    Theme::Dark => Theme::Light,
                    Theme::Light => Theme::Dark,
                }
            }
            "/quit" | "/exit" => self.should_quit = true,
            "" => {}
            other => {
                self.rows.push(Row::Notice { text: format!("unknown command `{other}`") });
            }
        }
    }

    /// The current session's id, or a complaint.
    fn current(&self) -> Result<String, String> {
        self.session_id
            .clone()
            .ok_or_else(|| "no session is open".to_string())
    }

    fn rename(&mut self, runtime: &Runtime, tokio: &tokio::runtime::Handle, title: &str) {
        let title = title.trim();
        if title.is_empty() {
            self.rows.push(Row::Notice { text: "usage: /rename <title>".into() });
            return;
        }
        let session = match self.current() {
            Ok(session) => session,
            Err(err) => {
                self.rows.push(Row::Notice { text: err });
                return;
            }
        };
        match tokio.block_on(runtime.manager.rename(&session, title)) {
            Ok(renamed) => {
                self.status = format!("renamed to {}", renamed.title.as_deref().unwrap_or(""));
                self.sessions = runtime.sessions(20);
            }
            Err(err) => self.rows.push(Row::Notice { text: format!("rename failed: {err}") }),
        }
    }

    /// Forks the open session and switches to the fork.
    ///
    /// Switching rather than staying put: a fork exists to be worked in, and
    /// leaving the user in the session they were already in would make `/fork`
    /// look like it did nothing.
    fn fork(&mut self, runtime: &Runtime, tokio: &tokio::runtime::Handle) {
        let session = match self.current() {
            Ok(session) => session,
            Err(err) => {
                self.rows.push(Row::Notice { text: err });
                return;
            }
        };
        match tokio.block_on(runtime.manager.fork(&session, None)) {
            Ok(fork) => {
                self.session_id = Some(fork.id.clone());
                self.rows.clear();
                self.scroll = 0;
                self.load_current(runtime);
                self.sessions = runtime.sessions(20);
                self.session_index =
                    self.sessions.iter().position(|s| s.id == fork.id).unwrap_or(0);
                self.status = format!("forked into {}", fork.id);
            }
            Err(err) => self.rows.push(Row::Notice { text: format!("fork failed: {err}") }),
        }
    }

    /// Empties the open session's transcript.
    ///
    /// The whole thing, with no confirmation and no message id to aim at: the TUI
    /// does not surface message ids, so a "revert to message N" command here
    /// would be a command the user cannot use. `/revert` therefore does the one
    /// thing it can name exactly, and `picogent revert --at` is the precise one.
    fn revert(&mut self, runtime: &Runtime, tokio: &tokio::runtime::Handle) {
        let session = match self.current() {
            Ok(session) => session,
            Err(err) => {
                self.rows.push(Row::Notice { text: err });
                return;
            }
        };
        if self.running {
            // A live step is reading the transcript. Cutting it out from under
            // one leaves a conversation with a hole in it.
            self.rows.push(Row::Notice { text: "interrupt the turn before reverting".into() });
            return;
        }
        match tokio.block_on(runtime.manager.revert(&session, None)) {
            Ok(report) => {
                self.rows.clear();
                self.load_current(runtime);
                self.status = format!(
                    "reverted — {} message(s) removed",
                    report.removed_messages
                );
                if report.pending_prompts > 0 {
                    self.rows.push(Row::Notice {
                        text: format!(
                            "{} queued prompt(s) were composed for the removed transcript",
                            report.pending_prompts
                        ),
                    });
                }
            }
            Err(err) => self.rows.push(Row::Notice { text: format!("revert failed: {err}") }),
        }
    }

    /// Spend for this project, pushed as a notice rather than a new screen.
    fn stats(&mut self, runtime: &Runtime) {
        let project = match runtime.project_id() {
            Ok(project) => project,
            Err(err) => {
                self.rows.push(Row::Notice { text: format!("stats failed: {err}") });
                return;
            }
        };
        let report = match runtime.store.usage_report(Some(&project), 30) {
            Ok(report) => report,
            Err(err) => {
                self.rows.push(Row::Notice { text: format!("stats failed: {err}") });
                return;
            }
        };
        let mut text = format!(
            "last 30 days · {} in · {} out · ${:.4}",
            report.input, report.output, report.cost
        );
        for row in report.by_model.iter().take(3) {
            text.push_str(&format!("\n  {} · ${:.4}", row.key, row.cost));
        }
        self.rows.push(Row::Notice { text });
    }

    fn reload(&mut self, runtime: &Runtime, tokio: &tokio::runtime::Handle) {
        // Re-reads config and reconnects MCP servers. Without this a server that
        // failed to start stays broken for the whole process, and editing config
        // means restarting.
        match tokio.block_on(runtime.reload()) {
            Ok(report) => {
                let mut lines = Vec::new();
                if !report.reconnected.is_empty() {
                    lines.push(format!("reconnected {}", report.reconnected.join(", ")));
                }
                if !report.removed.is_empty() {
                    lines.push(format!("removed {}", report.removed.join(", ")));
                }
                for (server, reason) in &report.failed {
                    lines.push(format!("{server}: {reason}"));
                }
                if lines.is_empty() {
                    lines.push(format!("{} tools, unchanged", report.tools.len()));
                }
                for line in lines {
                    self.rows.push(Row::Notice { text: line });
                }
            }
            Err(err) => {
                self.rows.push(Row::Notice { text: format!("reload failed: {err}") });
            }
        }
    }
}

fn status_text(status: Option<picogent_store::ToolStatus>) -> String {
    match status {
        Some(picogent_store::ToolStatus::Pending) => "pending",
        Some(picogent_store::ToolStatus::Running) => "running",
        Some(picogent_store::ToolStatus::Completed) => "done",
        Some(picogent_store::ToolStatus::Error) => "failed",
        None => "unknown",
    }
    .to_string()
}

fn first_line(text: &str) -> String {
    let line = text.lines().find(|line| !line.trim().is_empty()).unwrap_or("").trim();
    if line.chars().count() > 120 {
        let head: String = line.chars().take(117).collect();
        format!("{head}…")
    } else {
        line.to_string()
    }
}