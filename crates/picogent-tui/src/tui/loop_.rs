//! Terminal event loop.
//!
//! The loop polls for input and drains the event bus on a tick, so streaming
//! output appears while the turn is still running.

use crate::runtime::UiRuntime;
use crate::tui::state::{
    App, CheckResult, Confirm, ExportResult, MessageMenu, ModeKind, ReviewRestoreResult, Row,
    TerminalCommandRequest, VoiceSynthesisResult, VoiceTranscriptionResult, VoiceVadEvent,
};
use crate::tui::ui;
use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use std::io::Stdout;
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// How often the loop wakes when nothing is happening.
const TICK: Duration = Duration::from_millis(40);

pub fn run(runtime: &UiRuntime, tokio: &tokio::runtime::Handle) -> std::io::Result<()> {
    enable_raw_mode().map_err(|err| {
        std::io::Error::other(format!(
            "cannot put the terminal into raw mode: {err}. The terminal interface needs a \
             terminal — `picogent run \"...\"` is the headless path."
        ))
    })?;
    let mut stdout = std::io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    // Capture is a terminal mode and the only moment the TUI mouse preference
    // can be honoured, so the resolved settings stay on the runtime rather than being
    // re-read mid-loop. Without capture the terminal swallows clicks for its
    // own selection; with it, the app owns what they mean.
    //
    // No view consumes clicks yet, so today this only affects whether the
    // terminal's own mouse handling is disabled.
    if runtime.settings().mouse {
        execute!(stdout, EnableMouseCapture)?;
    }
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let result = event_loop(&mut terminal, runtime, tokio);

    disable_raw_mode()?;
    // Unconditional: a crash between the two would otherwise leave the user's
    // terminal in a state where clicking does nothing they recognise.
    if runtime.settings().mouse {
        execute!(terminal.backend_mut(), DisableMouseCapture)?;
    }
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    result
}

fn event_loop(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    runtime: &UiRuntime,
    tokio: &tokio::runtime::Handle,
) -> std::io::Result<()> {
    let mut app = App::new(runtime, tokio.clone());
    let (terminal_command_tx, mut terminal_command_rx) = tokio::sync::mpsc::unbounded_channel();
    app.set_terminal_command_sender(terminal_command_tx);
    let (command_expansion_tx, mut command_expansion_rx) = tokio::sync::mpsc::unbounded_channel();
    app.set_command_expansion_sender(command_expansion_tx);
    let (check_tx, mut check_rx) = tokio::sync::mpsc::unbounded_channel::<CheckResult>();
    app.set_check_sender(check_tx);
    let (review_restore_tx, mut review_restore_rx) =
        tokio::sync::mpsc::unbounded_channel::<ReviewRestoreResult>();
    app.set_review_restore_sender(review_restore_tx);
    let (export_tx, mut export_rx) = tokio::sync::mpsc::unbounded_channel::<ExportResult>();
    app.set_export_sender(export_tx);
    let (voice_tx, mut voice_rx) =
        tokio::sync::mpsc::unbounded_channel::<VoiceTranscriptionResult>();
    app.set_voice_result_sender(voice_tx);
    let (voice_synthesis_tx, mut voice_synthesis_rx) =
        tokio::sync::mpsc::unbounded_channel::<VoiceSynthesisResult>();
    app.set_voice_synthesis_sender(voice_synthesis_tx);
    let (vad_event_tx, mut vad_event_rx) = tokio::sync::mpsc::channel::<VoiceVadEvent>(16);
    app.set_vad_event_sender(vad_event_tx);
    const FOLLOW_QUEUE_CAPACITY: usize = 256;
    let (follow_tx, mut follow_rx) = tokio::sync::mpsc::channel(FOLLOW_QUEUE_CAPACITY);
    let mut followed_session: Option<String> = None;
    let mut follow_task: Option<tokio::task::JoinHandle<()>> = None;
    let mut follow_retry_at: Option<Instant> = None;
    let mut follow_cursor = 0_i64;
    // Draw once before accepting input so transcript-dependent keys have a
    // measured viewport and wrapped content height from the start.
    let mut last_redraw = Instant::now() - TICK;
    let mut last_poll = Instant::now();
    let mut dirty = true;

    while !app.should_quit {
        dirty |= app.drain_voice_capture();
        let session_changed = app.session_id != followed_session;
        let retry_due = follow_task.as_ref().is_some_and(tokio::task::JoinHandle::is_finished)
            && follow_retry_at.is_some_and(|at| Instant::now() >= at);
        if session_changed || retry_due {
            if let Some(task) = follow_task.take() {
                task.abort();
            }
            followed_session = app.session_id.clone();
            follow_retry_at = Some(Instant::now() + Duration::from_secs(1));
            if let Some(session_id) = followed_session.clone() {
                let sender = follow_tx.clone();
                let session = runtime.workspace_client().attach_session(session_id);
                let after = if session_changed {
                    let cursor = tokio.block_on(session.cursor()).unwrap_or_default();
                    follow_cursor = cursor;
                    cursor
                } else {
                    follow_cursor
                };
                follow_task = Some(tokio.spawn(async move {
                    let sender_on_end = sender.clone();
                    let result = session
                        .follow(after, move |status, data| {
                            sender.try_send((status.to_string(), data.clone())).is_ok()
                        })
                        .await;
                    let message =
                        result.err().unwrap_or_else(|| "session.follow ended".to_string());
                    let _ = sender_on_end.try_send((
                        "follow_ended".to_string(),
                        serde_json::json!({"error": message}),
                    ));
                }));
            } else {
                follow_retry_at = None;
            }
        }
        if follow_task.as_ref().is_some_and(tokio::task::JoinHandle::is_finished)
            && follow_retry_at.is_none()
        {
            follow_retry_at = Some(Instant::now() + Duration::from_secs(1));
        }
        if should_draw(&app, dirty, last_redraw.elapsed()) {
            terminal.draw(|frame| ui::draw_with(frame, &mut app, Some(runtime)))?;
            last_redraw = Instant::now();
            dirty = false;
        }

        if event::poll(TICK)? {
            let event = event::read()?;
            dirty |= handle_event(&mut app, runtime, tokio, event);
        }

        // Drain events from the daemon-owned durable follow stream.
        dirty |= drain_follow_events(&mut app, runtime, tokio, &mut follow_rx, &mut follow_cursor);

        while let Ok(result) = command_expansion_rx.try_recv() {
            app.finish_command_expansion(runtime, tokio, result);
            dirty = true;
        }

        while let Ok(result) = check_rx.try_recv() {
            app.finish_check(result);
            dirty = true;
        }

        while let Ok(result) = review_restore_rx.try_recv() {
            app.finish_review_restore(result);
            dirty = true;
        }

        while let Ok(result) = export_rx.try_recv() {
            app.finish_export(result);
            dirty = true;
        }

        while let Ok(result) = voice_rx.try_recv() {
            app.finish_voice_transcription(runtime, tokio, result);
            dirty = true;
        }

        while let Ok(result) = voice_synthesis_rx.try_recv() {
            app.finish_voice_synthesis(result, tokio);
            dirty = true;
        }

        while let Ok(event) = vad_event_rx.try_recv() {
            app.handle_vad_event(tokio, event);
            dirty = true;
        }

        dirty |= app.update_voice_playback(tokio);

        while let Ok(request) = terminal_command_rx.try_recv() {
            match run_terminal_command(
                terminal,
                runtime,
                tokio,
                &mut app,
                &mut follow_rx,
                &mut follow_cursor,
                &request,
            )? {
                Ok(status) if status.success() => {
                    if request.refreshes_settings() {
                        match tokio.block_on(runtime.refresh()) {
                            Ok(settings) => {
                                app.settings = settings;
                                app.theme = app.settings.theme;
                                app.skills = runtime.skills();
                            }
                            Err(error) => app.push_row(Row::Notice {
                                text: format!(
                                    "OAuth command completed, but the TUI config refresh failed: {error}"
                                ),
                            }),
                        }
                    }
                    app.push_row(Row::Notice {
                        text: format!("{} finished", request.description()),
                    });
                }
                Ok(status) => app.push_row(Row::Notice {
                    text: format!(
                        "{} failed (exit {})",
                        request.description(),
                        status.code().map_or_else(|| "unknown".to_owned(), |code| code.to_string())
                    ),
                }),
                Err(error) => app.push_row(Row::Notice {
                    text: format!("could not run {}: {error}", request.description()),
                }),
            }
            dirty = true;
            last_redraw = Instant::now() - TICK;
        }

        // While a command's output is on screen, read what it has written since
        // last time. Polled rather than pushed, because the spool file is the
        // only source and a file does not publish events. Kept off the frame
        // tick so a screen of static text is not re-read 25 times a second.
        if app.output().is_some() && last_poll.elapsed() >= crate::tui::jobs::POLL {
            app.refresh_output(runtime, tokio);
            last_poll = Instant::now();
            dirty = true;
        }
    }

    if let Some(task) = follow_task {
        task.abort();
    }

    // Restore the cursor before the alternate screen is torn down.
    terminal.draw(|frame| ui::draw_with(frame, &mut app, Some(runtime)))?;
    Ok(())
}

fn drain_follow_events(
    app: &mut App,
    runtime: &UiRuntime,
    tokio: &tokio::runtime::Handle,
    follow_rx: &mut tokio::sync::mpsc::Receiver<(String, serde_json::Value)>,
    cursor: &mut i64,
) -> bool {
    let mut changed = false;
    while let Ok((status, data)) = follow_rx.try_recv() {
        match status.as_str() {
            "replay_event" | "live_event" => {
                if let Some(event) = followed_event(&data) {
                    let matches_session = app.session_id.as_deref() == event.session_id.as_deref();
                    if matches_session && follow_event_is_new(*cursor, &event) {
                        app.on_event(runtime, &event);
                        advance_follow_cursor(cursor, &status, &data);
                        changed = true;
                    }
                }
            }
            "attached" => {
                advance_follow_cursor(cursor, &status, &data);
                let session_id = app.session_id.clone();
                if let Some(session_id) = session_id.as_deref() {
                    app.set_session_running(session_id, data["running"].as_bool().unwrap_or(false));
                    app.reconcile_task_run_on_attach(
                        runtime,
                        data["running"].as_bool().unwrap_or(false),
                    );
                }
                for permission in data["permissions"].as_array().into_iter().flatten() {
                    let event = followed_prompt_event(
                        permission,
                        neurust::bus::kind::PERMISSION_ASKED,
                        session_id.as_deref(),
                    );
                    app.on_event(runtime, &event);
                }
                for question in data["questions"].as_array().into_iter().flatten() {
                    let event = followed_prompt_event(
                        question,
                        neurust::bus::kind::QUESTION_ASKED,
                        session_id.as_deref(),
                    );
                    app.on_event(runtime, &event);
                }
                changed = true;
            }
            "gap" => {
                app.reload_transcript(runtime);
                if let Some(session_id) = app.session_id.as_deref()
                    && let Ok(latest) = tokio
                        .block_on(runtime.workspace_client().attach_session(session_id).cursor())
                {
                    *cursor = latest;
                }
                changed = true;
            }
            "follow_ended" => {
                app.set_status(format!(
                    "daemon event stream disconnected: {}",
                    data["error"].as_str().unwrap_or("connection closed")
                ));
                changed = true;
            }
            _ => {}
        }
    }
    changed
}

fn advance_follow_cursor(cursor: &mut i64, status: &str, data: &serde_json::Value) {
    let sequence = match status {
        "attached" => data.get("cursor").and_then(serde_json::Value::as_i64),
        "replay_event" | "live_event" => data.get("seq").and_then(serde_json::Value::as_i64),
        _ => None,
    };
    if let Some(sequence) = sequence {
        *cursor = (*cursor).max(sequence);
    }
}

fn follow_event_is_new(cursor: i64, event: &neurust::bus::Event) -> bool {
    event.seq.is_none_or(|sequence| sequence > cursor)
}

fn run_terminal_command(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    runtime: &UiRuntime,
    tokio: &tokio::runtime::Handle,
    app: &mut App,
    follow_rx: &mut tokio::sync::mpsc::Receiver<(String, serde_json::Value)>,
    follow_cursor: &mut i64,
    request: &TerminalCommandRequest,
) -> std::io::Result<Result<ExitStatus, String>> {
    let mut suspended = SuspendedTerminal::new(terminal, runtime.settings().mouse)?;
    let args = request.cli_args();
    let result = match std::env::current_exe() {
        Err(error) => Err(format!("cannot find Picogent executable: {error}")),
        Ok(executable) => match Command::new(executable)
            .args(args)
            .current_dir(&runtime.cwd)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()
        {
            Err(error) => Err(format!("cannot start Picogent authentication command: {error}")),
            Ok(mut child) => loop {
                match child.try_wait() {
                    Ok(Some(status)) => break Ok(status),
                    Ok(None) => {
                        drain_follow_events(app, runtime, tokio, follow_rx, follow_cursor);
                        std::thread::sleep(TICK);
                    }
                    Err(error) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break Err(format!("cannot inspect Picogent OAuth command: {error}"));
                    }
                }
            },
        },
    };
    suspended.restore()?;
    Ok(result)
}

struct SuspendedTerminal<'a> {
    terminal: &'a mut Terminal<CrosstermBackend<Stdout>>,
    mouse: bool,
    active: bool,
}

impl<'a> SuspendedTerminal<'a> {
    fn new(
        terminal: &'a mut Terminal<CrosstermBackend<Stdout>>,
        mouse: bool,
    ) -> std::io::Result<Self> {
        let suspended = Self { terminal, mouse, active: true };
        disable_raw_mode()?;
        if mouse {
            execute!(suspended.terminal.backend_mut(), DisableMouseCapture)?;
        }
        execute!(suspended.terminal.backend_mut(), LeaveAlternateScreen)?;
        suspended.terminal.show_cursor()?;
        Ok(suspended)
    }

    fn restore(&mut self) -> std::io::Result<()> {
        if !self.active {
            return Ok(());
        }
        let mut failure = None;
        if let Err(error) = execute!(self.terminal.backend_mut(), EnterAlternateScreen) {
            failure = Some(error);
        }
        if self.mouse
            && let Err(error) = execute!(self.terminal.backend_mut(), EnableMouseCapture)
            && failure.is_none()
        {
            failure = Some(error);
        }
        if let Err(error) = enable_raw_mode()
            && failure.is_none()
        {
            failure = Some(error);
        }
        if let Err(error) = self.terminal.clear()
            && failure.is_none()
        {
            failure = Some(error);
        }
        if let Err(error) = self.terminal.hide_cursor()
            && failure.is_none()
        {
            failure = Some(error);
        }
        self.active = false;
        failure.map_or(Ok(()), Err)
    }
}

impl Drop for SuspendedTerminal<'_> {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

fn followed_event(value: &serde_json::Value) -> Option<neurust::bus::Event> {
    Some(neurust::bus::Event {
        id: value.get("id")?.as_str()?.to_string(),
        created: value.get("created")?.as_u64()?,
        kind: value.get("type")?.as_str()?.to_string(),
        session_id: value.get("session_id").and_then(serde_json::Value::as_str).map(str::to_string),
        data: value.get("data")?.clone(),
        seq: value.get("seq").and_then(serde_json::Value::as_i64),
        durable: value.get("durable").and_then(serde_json::Value::as_bool).unwrap_or(false),
    })
}

fn followed_prompt_event(
    value: &serde_json::Value,
    kind: &str,
    session_id: Option<&str>,
) -> neurust::bus::Event {
    neurust::bus::Event {
        id: value.get("id").and_then(serde_json::Value::as_str).unwrap_or_default().to_string(),
        created: 0,
        kind: kind.to_string(),
        session_id: session_id.map(str::to_string),
        data: value.clone(),
        seq: None,
        durable: false,
    }
}

/// Whether this frame should be drawn.
///
/// Named and public because it *is* the redraw policy, and a policy that lives
/// inline in the loop is a policy nothing can test.
///
///
/// Three conditions, and the order is not arbitrary: the tick gate is a rate
/// limit and applies to every frame, so it is checked first and a caller reading
/// the tests cannot mistake "too soon" for "not needed".
#[must_use]
pub fn should_draw(app: &App, dirty: bool, since_last_redraw: Duration) -> bool {
    if since_last_redraw < TICK {
        return false;
    }
    dirty || app.needs_redraw_for_motion()
}

/// Routes one terminal event. Returns whether the screen now needs redrawing.
///
/// Public, and separate from the event loop, so a test can hand it an
/// `Event::Resize` that no terminal will ever produce. That gap was the bug:
/// `App::rerender_diff` existed, was correct, and was never called, because
/// `Event::Resize` only set `dirty = true`.
///
/// The obvious fix — extract `on_resize`, test that — is not enough, and
/// mutation-checking said so. Deleting the call from the event loop left every
/// test green, because the test called `on_resize` directly rather than through
/// the dispatch that the bug was in. This function is the dispatch, so a test
/// that drives it also covers the arm that calls it.
///
/// What depends on the width: `diff_view: auto` picks split or unified at 100
/// columns, so an open diff rendered for the old terminal keeps a layout fitted
/// to it. Everything else is re-laid-out by the renderer each frame and needs
/// nothing here.
#[must_use]
pub fn handle_event(
    app: &mut App,
    runtime: &UiRuntime,
    tokio: &tokio::runtime::Handle,
    event: Event,
) -> bool {
    match event {
        Event::Key(key) if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) => {
            handle_key(app, runtime, tokio, key);
            true
        }
        Event::Paste(_) if app.command_expansion_pending() => false,
        Event::Paste(text) if app.mode() == ModeKind::Transcript => {
            app.insert_composer(&text);
            true
        }
        Event::Paste(text) if app.mode() == ModeKind::Files => {
            app.file_filter.push_str(&text);
            app.file_index = 0;
            true
        }
        Event::Paste(text) if app.mode() == ModeKind::ProviderSetup => {
            if let Some(input) = &mut app.provider_setup.input {
                input.push_str(&text);
                true
            } else {
                false
            }
        }
        Event::Resize(width, _) => {
            app.rerender_diff(width);
            true
        }
        _ => false,
    }
}

/// Routes one key to whatever is currently in front.
///
/// A prior review found that rendering and key handling had no tests.
/// `tests/keys.rs` now pins the outcome of routing each key.
///
/// Two things sit above the mode and are *not* modes:
///
/// * `Ctrl+C`, which quits from anywhere. A dialog that swallowed it would be a
///   dialog that can trap someone in a session they cannot leave.
/// * `question` and `ask`, which can be open at the same time as each other —
///   the model asked something while a permission was still pending. Both outrank
///   the mode: a model blocked on the user is blocked regardless of what else is
///   on screen. A question outranks a permission, because a question is the
///   model asking and a permission is a decision the user was already asked to
///   make; answering the permission first would leave the question stranded.
///
/// Everything else is a total dispatch on [`ModeKind`]. It used to be an `if`
/// chain whose order *was* the precedence rule, checked against a renderer whose
/// order was the same list reversed. Adding a mode meant editing two lists in
/// opposite directions and hoping; this is a match the compiler finishes.
pub fn handle_key(
    app: &mut App,
    runtime: &UiRuntime,
    tokio: &tokio::runtime::Handle,
    key: KeyEvent,
) {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

    if ctrl && matches!(key.code, KeyCode::Char('c')) {
        app.should_quit = true;
        return;
    }

    // Ctrl+X is available from every overlay, including permission and question
    // prompts; Esc retains each mode's normal cancel/reject behavior.
    if ctrl && matches!(key.code, KeyCode::Char('x')) {
        if app.running() {
            app.interrupt(runtime, tokio);
        } else {
            app.set_status("nothing is running");
        }
        return;
    }

    if ctrl && matches!(key.code, KeyCode::Char('v')) && app.mode() == ModeKind::Transcript {
        paste_clipboard(app, runtime);
        return;
    }

    if ctrl && matches!(key.code, KeyCode::Char('g')) && app.mode() == ModeKind::Transcript {
        app.toggle_voice_capture(tokio);
        return;
    }

    if key.modifiers.contains(KeyModifiers::ALT)
        && matches!(key.code, KeyCode::Backspace)
        && app.mode() == ModeKind::Transcript
    {
        app.remove_last_attachment();
        return;
    }

    if app.question.is_some() {
        handle_question_key(app, runtime, tokio, key);
        return;
    }

    if app.ask.is_some() {
        match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => app.reply_permission(runtime, tokio, "once"),
            KeyCode::Char('a') | KeyCode::Char('A') => {
                app.reply_permission(runtime, tokio, "always")
            }
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                app.reply_permission(runtime, tokio, "reject")
            }
            _ => {}
        }
        return;
    }

    // Dispatched on the *kind* rather than the mode, so each arm holds no borrow
    // and can go on to call `&mut self` methods — `close_output` while scrolling
    // the view it closes is the case that made the mode itself unusable as a
    // match subject.
    match app.mode() {
        ModeKind::Confirm => handle_confirm_key(app, runtime, tokio, key),
        ModeKind::Palette => handle_palette_key(app, runtime, tokio, key),
        ModeKind::Settings => handle_settings_key(app, runtime, tokio, key),
        ModeKind::Prompts => handle_prompts_key(app, runtime, tokio, key),
        ModeKind::ProviderSetup => handle_provider_setup_key(app, runtime, tokio, key),
        ModeKind::ConfigRecovery => handle_config_recovery_key(app, runtime, tokio, key),
        ModeKind::Menu => handle_menu_key(app, runtime, tokio, key),
        ModeKind::Picking => handle_pick_key(app, key),
        ModeKind::Sessions => handle_sessions_key(app, runtime, key),
        ModeKind::Skills => handle_skills_key(app, key),
        ModeKind::Files => handle_files_key(app, key),
        ModeKind::Plan => handle_plan_key(app, runtime, key),
        ModeKind::Checkpoints => handle_checkpoints_key(app, key),
        ModeKind::Output => handle_output_key(app, runtime, tokio, key),
        ModeKind::Diff => handle_diff_key(app, key),
        ModeKind::Review => handle_review_key(app, key),
        ModeKind::Jobs => handle_jobs_key(app, runtime, tokio, key),
        ModeKind::Transcript => handle_transcript_key(app, runtime, tokio, key, ctrl),
    }
}

fn handle_review_key(app: &mut App, key: KeyEvent) {
    match key.code {
        KeyCode::Char('[') => app.move_review_turn(-1),
        KeyCode::Char(']') => app.move_review_turn(1),
        KeyCode::Up | KeyCode::Char('k') => app.move_review(-1),
        KeyCode::Down | KeyCode::Char('j') => app.move_review(1),
        KeyCode::Enter => app.open_review_diff(),
        KeyCode::Char('r') => app.confirm_review_restore(false),
        KeyCode::Char('R') => app.confirm_review_restore(true),
        KeyCode::Esc | KeyCode::Tab => app.close_mode(),
        _ => {}
    }
}

/// Keys while picking a message out of the transcript.
///
/// Arrows move, `Enter` asks what to do with it, and anything else backs out. The
/// last part is deliberate: a mode that swallowed the whole alphabet would leave
/// no way out except `Esc`, and "press Esc to give up" is not something a user
/// can be expected to guess at.
///
/// No `runtime`: selecting a message touches nothing outside the app. The
/// handlers that *do* reach the engine take one, so the dispatch says which
/// modes are capable of doing work.
fn handle_pick_key(app: &mut App, key: KeyEvent) {
    match key.code {
        KeyCode::Up | KeyCode::Char('k') => app.move_pick(-1),
        KeyCode::Down | KeyCode::Char('j') => app.move_pick(1),
        KeyCode::Enter => {
            if app.toggle_picked_reasoning() {
                return;
            }
            if let Err(err) = app.open_menu() {
                app.cancel_pick();
                app.rows.push(Row::Notice { text: err });
            }
        }
        _ => app.cancel_pick(),
    }
}

fn handle_sessions_key(app: &mut App, runtime: &UiRuntime, key: KeyEvent) {
    if app.session_filtering {
        match key.code {
            KeyCode::Enter => app.session_filtering = false,
            KeyCode::Esc => {
                if app.session_filter.is_empty() {
                    app.session_filtering = false;
                } else {
                    app.clear_session_filter();
                }
            }
            KeyCode::Backspace => {
                app.backspace_session_filter();
                if app.session_filter.is_empty() {
                    app.session_filtering = false;
                }
            }
            KeyCode::Char(c) if !ctrl(key) => app.filter_sessions(&c.to_string()),
            _ => {}
        }
        return;
    }
    match key.code {
        KeyCode::Up | KeyCode::Char('k') => {
            app.session_index = app.session_index.saturating_sub(1);
        }
        KeyCode::Down | KeyCode::Char('j') => {
            app.session_index =
                (app.session_index + 1).min(app.visible_session_indices().len().saturating_sub(1));
        }
        KeyCode::Enter => app.open_selected_session(runtime),
        KeyCode::Char('/') => app.session_filtering = true,
        KeyCode::Char('t') => app.toggle_session_tree(runtime),
        KeyCode::Esc | KeyCode::Tab => app.hide_sessions(),
        _ => {}
    }
}

/// Keys while the skill picker is open.
///
/// Read-only, like every other overlay: `Enter` names the skill in the composer
/// and closes, `Esc` backs out, and nothing types here. A keystroke meant to
/// dismiss a picker must not land in the composer behind it.
fn handle_skills_key(app: &mut App, key: KeyEvent) {
    match key.code {
        KeyCode::Up | KeyCode::Char('k') => app.move_skill(-1),
        KeyCode::Down | KeyCode::Char('j') => app.move_skill(1),
        KeyCode::Enter => app.use_skill(),
        KeyCode::Esc | KeyCode::Tab => app.close_mode(),
        _ => {}
    }
}

fn handle_files_key(app: &mut App, key: KeyEvent) {
    match key.code {
        KeyCode::Up => app.move_file(-1),
        KeyCode::Down => app.move_file(1),
        KeyCode::Enter => app.use_file(),
        KeyCode::Backspace => {
            app.file_filter.pop();
            app.file_index = 0;
        }
        KeyCode::Char(c) if !ctrl(key) => {
            app.file_filter.push(c);
            app.file_index = 0;
        }
        KeyCode::Esc | KeyCode::Tab => app.close_mode(),
        _ => {}
    }
}

fn handle_plan_key(app: &mut App, runtime: &UiRuntime, key: KeyEvent) {
    match key.code {
        KeyCode::Up => app.move_plan_step(-1),
        KeyCode::Down => app.move_plan_step(1),
        KeyCode::Enter | KeyCode::Char(' ') => {
            if app.toggle_plan_step() {
                app.persist_plan(runtime);
            } else {
                app.set_status("complete the selected step's dependencies first");
            }
        }
        KeyCode::Esc | KeyCode::Tab => app.close_mode(),
        _ => {}
    }
}

fn handle_checkpoints_key(app: &mut App, key: KeyEvent) {
    match key.code {
        KeyCode::Up => app.move_checkpoint(-1),
        KeyCode::Down => app.move_checkpoint(1),
        KeyCode::Enter => app.confirm_checkpoint(),
        KeyCode::Esc | KeyCode::Tab => app.close_mode(),
        _ => {}
    }
}

fn paste_clipboard(app: &mut App, runtime: &UiRuntime) {
    let Ok(mut clipboard) = arboard::Clipboard::new() else {
        app.set_status("could not open the system clipboard");
        return;
    };
    if let Ok(image) = clipboard.get_image() {
        match crate::tui::context::clipboard_attachment(
            image.width,
            image.height,
            image.bytes.as_ref(),
        ) {
            Ok(attachment) => app.add_attachment(runtime, attachment),
            Err(error) => app.set_status(format!("could not paste image: {error}")),
        }
        return;
    }
    match clipboard.get_text() {
        Ok(text) => app.insert_composer(&text),
        Err(_) => app.set_status("clipboard has no text or supported image"),
    }
}

fn handle_jobs_key(
    app: &mut App,
    runtime: &UiRuntime,
    tokio: &tokio::runtime::Handle,
    key: KeyEvent,
) {
    match key.code {
        KeyCode::Up | KeyCode::Char('k') => app.move_job(-1),
        KeyCode::Down | KeyCode::Char('j') => app.move_job(1),
        KeyCode::Enter => app.open_job(runtime, tokio),
        KeyCode::Esc => app.close_jobs(),
        _ => {}
    }
}

/// Keys while a diff is open.
///
/// Read-only: the arrows and page keys scroll, `Esc` and `Enter` close, and
/// nothing types. A keystroke meant to close a diff must not reach the composer
/// behind it and become a character.
fn handle_diff_key(app: &mut App, key: KeyEvent) {
    match key.code {
        KeyCode::Esc | KeyCode::Enter => app.close_mode(),
        KeyCode::Up | KeyCode::Char('k') => app.diff_scroll = app.diff_scroll.saturating_sub(1),
        KeyCode::Down | KeyCode::Char('j') => app.diff_scroll = app.diff_scroll.saturating_add(1),
        KeyCode::PageUp => app.diff_scroll = app.diff_scroll.saturating_sub(10),
        KeyCode::PageDown => app.diff_scroll = app.diff_scroll.saturating_add(10),
        _ => {}
    }
}

/// Keys in the transcript, where the composer lives.
///
/// This is the only place `Char` becomes text, and it refuses any character
/// carrying CONTROL. It used to take it unconditionally, so `Ctrl+w`,
/// `Ctrl+u` and every other editing shortcut put a stray letter in the message
/// the user was composing — and the user had no way to tell which letters were
/// meant and which were accidents.
fn handle_transcript_key(
    app: &mut App,
    runtime: &UiRuntime,
    tokio: &tokio::runtime::Handle,
    key: KeyEvent,
    ctrl: bool,
) {
    if app.command_expansion_pending() {
        return;
    }
    if ctrl && matches!(key.code, KeyCode::Char(',')) {
        app.settings_index = 0;
        app.settings_notice.clear();
        app.settings_input = None;
        app.settings_path_scroll = 0;
        app.enter(crate::tui::state::Mode::Settings);
        return;
    }
    if ctrl && matches!(key.code, KeyCode::Char('i')) {
        app.inspector_open = !app.inspector_open;
        return;
    }
    if ctrl && matches!(key.code, KeyCode::Char('a')) {
        app.composer_cursor = 0;
        return;
    }
    if ctrl && matches!(key.code, KeyCode::Char('e')) {
        app.composer_cursor = app.composer.len();
        return;
    }
    match key.code {
        KeyCode::Enter if key.modifiers.contains(KeyModifiers::SHIFT) => {
            app.insert_composer("\n");
        }
        KeyCode::Enter => {
            let text = app.composer.trim().to_string();
            if text.starts_with('/') {
                app.composer.clear();
                app.command(runtime, tokio, &text);
            } else {
                app.submit(runtime, tokio);
            }
        }
        KeyCode::Backspace => {
            app.composer_backspace();
        }
        KeyCode::Left => app.composer_left(),
        KeyCode::Right => app.composer_right(),
        KeyCode::Delete => {
            let cursor = app.composer_cursor.min(app.composer.len());
            if let Some((offset, _)) = app.composer[cursor..].char_indices().next() {
                let end = cursor + offset;
                if let Some((next, _)) = app.composer[end..].char_indices().nth(1) {
                    app.composer.replace_range(end..end + next, "");
                } else {
                    app.composer.truncate(end);
                }
            }
        }
        KeyCode::Home => {
            let start = app.composer[..app.composer_cursor.min(app.composer.len())]
                .rfind('\n')
                .map_or(0, |at| at + 1);
            app.composer_cursor = start;
        }
        KeyCode::End => {
            let cursor = app.composer_cursor.min(app.composer.len());
            app.composer_cursor = app.composer[cursor..]
                .find('\n')
                .map_or(app.composer.len(), |offset| cursor + offset);
        }
        KeyCode::Esc => {
            // Esc is the way *out* of the app's modes and the way *in* to
            // picking. Interrupting is what it means when a turn is running,
            // because that is the only thing worth stopping right then.
            if app.running() {
                app.interrupt(runtime, tokio);
            } else if let Err(err) = app.begin_pick() {
                app.rows.push(Row::Notice { text: err });
            }
        }
        KeyCode::Tab => app.show_sessions(runtime),
        KeyCode::Up if app.composer.is_empty() || app.prompt_history_index.is_some() => {
            app.history_move(-1)
        }
        KeyCode::Down if app.prompt_history_index.is_some() => app.history_move(1),
        KeyCode::Up => app.scroll_by(-1),
        KeyCode::Down => app.scroll_by(1),
        KeyCode::PageUp => app.scroll_by(-10),
        KeyCode::PageDown => app.scroll_by(10),
        KeyCode::Char('n') if ctrl => app.new_session(runtime, tokio),
        KeyCode::Char(':') | KeyCode::Char('/') => app.show_palette(),
        KeyCode::Char('@') if !ctrl => app.begin_files(runtime),
        KeyCode::Char(c) if !ctrl => app.insert_composer(&c.to_string()),
        _ => {}
    }
}

fn handle_settings_key(
    app: &mut App,
    runtime: &UiRuntime,
    tokio: &tokio::runtime::Handle,
    key: KeyEvent,
) {
    if let Some(input) = &mut app.settings_input {
        match key.code {
            KeyCode::Esc => app.settings_input = None,
            KeyCode::Backspace => {
                input.pop();
            }
            KeyCode::Char(c) if !ctrl(key) => input.push(c),
            KeyCode::Enter => {
                let value = input.clone();
                let key = if app.settings_index == 0 { "model" } else { "default_agent" };
                match persist_config_setting(
                    app,
                    runtime,
                    tokio,
                    key,
                    serde_json::Value::String(value),
                ) {
                    Ok(()) => {
                        app.settings_input = None;
                        app.settings_notice =
                            "Saved · the new default applies to new runs after restart".into();
                    }
                    Err(error) => app.settings_notice = format!("Save failed: {error}"),
                }
            }
            _ => {}
        }
        return;
    }
    match key.code {
        KeyCode::Esc => app.close_mode(),
        KeyCode::Tab => {
            app.settings_area = match app.settings_area {
                crate::config_model::ConfigArea::Global => crate::config_model::ConfigArea::Project,
                crate::config_model::ConfigArea::Project => crate::config_model::ConfigArea::Global,
                crate::config_model::ConfigArea::System => crate::config_model::ConfigArea::Global,
            };
            app.settings_path_scroll = 0;
        }
        KeyCode::Left => app.settings_path_scroll = app.settings_path_scroll.saturating_sub(8),
        KeyCode::Right => {
            let path_len = runtime
                .config_walk
                .lock()
                .ok()
                .map(|walk| {
                    walk.target_for(app.settings_area).display().to_string().chars().count()
                })
                .unwrap_or(0);
            app.settings_path_scroll = app.settings_path_scroll.saturating_add(8).min(path_len);
        }
        KeyCode::Up | KeyCode::Char('k') => {
            app.settings_index = app.settings_index.saturating_sub(1)
        }
        KeyCode::Down | KeyCode::Char('j') => app.settings_index = (app.settings_index + 1).min(10),
        KeyCode::Enter | KeyCode::Char(' ') => {
            use crate::config_model::ConfigArea;
            use serde_json::json;
            if app.settings_index < 2 {
                let name = if app.settings_index == 0 { "model" } else { "default_agent" };
                app.settings_input = Some(
                    runtime
                        .config_walk
                        .lock()
                        .ok()
                        .and_then(|walk| {
                            walk.tree.get(name).and_then(toml::Value::as_str).map(str::to_owned)
                        })
                        .unwrap_or_default(),
                );
                app.settings_notice = "Type a value · Enter save · Esc cancel".into();
                return;
            }
            if app.settings_index == 10 {
                app.provider_setup = crate::tui::providers::SetupState::default();
                app.enter(crate::tui::state::Mode::ProviderSetup);
                return;
            }
            let previous_settings = app.settings.clone();
            let previous_theme = app.theme;
            let (key, value) = match app.settings_index {
                2 => {
                    app.theme = app.theme.next();
                    app.settings.theme = app.theme;
                    ("extensions.picogent.tui.theme_mode", json!(app.theme.name()))
                }
                3 => {
                    app.settings.mouse = !app.settings.mouse;
                    ("extensions.picogent.tui.mouse", json!(app.settings.mouse))
                }
                4 => {
                    app.settings.sidebar = if app.settings.sidebar == crate::settings::Sidebar::Auto
                    {
                        crate::settings::Sidebar::Hidden
                    } else {
                        crate::settings::Sidebar::Auto
                    };
                    (
                        "extensions.picogent.tui.sidebar",
                        json!(if app.settings.sidebar == crate::settings::Sidebar::Auto {
                            "auto"
                        } else {
                            "hidden"
                        }),
                    )
                }
                5 => {
                    app.settings.diff_view = match app.settings.diff_view {
                        crate::settings::DiffView::Auto => crate::settings::DiffView::Unified,
                        crate::settings::DiffView::Unified => crate::settings::DiffView::Split,
                        crate::settings::DiffView::Split => crate::settings::DiffView::Auto,
                    };
                    (
                        "extensions.picogent.tui.diff_view",
                        json!(match app.settings.diff_view {
                            crate::settings::DiffView::Auto => "auto",
                            crate::settings::DiffView::Unified => "unified",
                            crate::settings::DiffView::Split => "split",
                        }),
                    )
                }
                6 => {
                    app.settings.show_thinking = !app.settings.show_thinking;
                    ("extensions.picogent.tui.show_thinking", json!(app.settings.show_thinking))
                }
                7 => {
                    app.settings.thinking_expanded = !app.settings.thinking_expanded;
                    (
                        "extensions.picogent.tui.thinking_expanded",
                        json!(app.settings.thinking_expanded),
                    )
                }
                8 => {
                    app.settings.animations = !app.settings.animations;
                    ("extensions.picogent.tui.animations", json!(app.settings.animations))
                }
                _ => {
                    app.settings.sessions =
                        if app.settings.sessions >= 100 { 1 } else { app.settings.sessions + 1 };
                    ("extensions.picogent.tui.sessions", json!(app.settings.sessions))
                }
            };
            let result = persist_config_setting(app, runtime, tokio, key, value);
            match result {
                Ok(()) => {
                    if key == "extensions.picogent.tui.thinking_expanded" {
                        for row in &mut app.rows {
                            if let Row::Reasoning { expanded, .. } = row {
                                *expanded = app.settings.thinking_expanded;
                            }
                        }
                    }
                    app.settings_notice = format!(
                        "Saved to {} · theme and view preferences apply now; restart for mouse capture and session limit",
                        if app.settings_area == ConfigArea::Global {
                            "global config"
                        } else {
                            "project config"
                        }
                    )
                }
                Err(error) => {
                    app.settings = previous_settings;
                    app.theme = previous_theme;
                    app.settings_notice = format!("Save failed: {error}");
                }
            }
        }
        _ => {}
    }
}

fn handle_prompts_key(
    app: &mut App,
    runtime: &UiRuntime,
    tokio: &tokio::runtime::Handle,
    key: KeyEvent,
) {
    if let Some(input) = &mut app.prompts_input {
        match key.code {
            KeyCode::Esc => app.prompts_input = None,
            KeyCode::Backspace => {
                input.pop();
            }
            KeyCode::Enter if key.modifiers.contains(KeyModifiers::SHIFT) => input.push('\n'),
            KeyCode::Enter => app.save_prompt_editor(runtime, tokio),
            KeyCode::Char(c) if !ctrl(key) => input.push(c),
            _ => {}
        }
        return;
    }
    match key.code {
        KeyCode::Esc => app.close_mode(),
        KeyCode::Tab | KeyCode::Char('s') => {
            app.prompts_area = match app.prompts_area {
                crate::config_model::ConfigArea::Global => crate::config_model::ConfigArea::Project,
                crate::config_model::ConfigArea::Project => crate::config_model::ConfigArea::Global,
                crate::config_model::ConfigArea::System => crate::config_model::ConfigArea::Global,
            };
            app.prompts_notice.clear();
        }
        KeyCode::Char('u') => app.prompts_area = crate::config_model::ConfigArea::Global,
        KeyCode::Char('w') => app.prompts_area = crate::config_model::ConfigArea::Project,
        KeyCode::Up | KeyCode::Char('k') => app.prompts_index = app.prompts_index.saturating_sub(1),
        KeyCode::Down | KeyCode::Char('j') => {
            app.prompts_index =
                (app.prompts_index + 1).min(app.prompt_editor_keys().len().saturating_sub(1));
        }
        KeyCode::Char('d') => app.prompts_diff = !app.prompts_diff,
        KeyCode::Char('e') | KeyCode::Enter => {
            if let Some(key) = app.prompt_editor_selected_key() {
                app.prompts_input = Some(
                    app.prompt_editor_layer_value(
                        match app.prompts_area {
                            crate::config_model::ConfigArea::Global => "user",
                            crate::config_model::ConfigArea::Project => "workspace",
                            crate::config_model::ConfigArea::System => "administrator",
                        },
                        &key,
                    )
                    .unwrap_or_default(),
                );
                app.prompts_notice = "edit text · Enter save · Esc cancel".into();
            }
        }
        KeyCode::Char('r') => app.reset_prompt_editor(runtime, tokio),
        _ => {}
    }
}

fn handle_provider_setup_key(
    app: &mut App,
    runtime: &UiRuntime,
    tokio: &tokio::runtime::Handle,
    key: KeyEvent,
) {
    use crate::tui::providers::{Choice, DIALECTS, SetupState, TEMPLATES};
    use crate::tui::state::Mode;

    if app.provider_setup.form {
        if let Some(input) = &mut app.provider_setup.input {
            match key.code {
                KeyCode::Esc => app.provider_setup.input = None,
                KeyCode::Backspace => {
                    input.pop();
                }
                KeyCode::Char('u') if ctrl(key) => input.clear(),
                KeyCode::Char(c) if !ctrl(key) => input.push(c),
                KeyCode::Enter => {
                    let field = app.provider_setup.field;
                    let value = app.provider_setup.input.take().unwrap_or_default();
                    *app.provider_setup.draft.field_mut(field) = value;
                    app.provider_setup.notice = "Updated locally · save to write the config".into();
                }
                _ => {}
            }
            return;
        }

        match key.code {
            KeyCode::Esc => {
                app.provider_setup.form = false;
                app.provider_setup.notice.clear();
            }
            KeyCode::Up | KeyCode::Char('k') => {
                app.provider_setup.field = app.provider_setup.field.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                app.provider_setup.field =
                    (app.provider_setup.field + 1).min(crate::tui::providers::FIELDS.len() - 1);
            }
            KeyCode::Left | KeyCode::Right if matches!(app.provider_setup.field, 2 | 8) => {
                if app.provider_setup.field == 2 {
                    let current = DIALECTS
                        .iter()
                        .position(|dialect| *dialect == app.provider_setup.draft.api)
                        .unwrap_or(0);
                    let next = if matches!(key.code, KeyCode::Left) {
                        current.saturating_sub(1)
                    } else {
                        (current + 1).min(DIALECTS.len() - 1)
                    };
                    app.provider_setup.draft.api = DIALECTS[next].into();
                } else {
                    app.provider_setup.draft.enabled = !app.provider_setup.draft.enabled;
                }
            }
            KeyCode::Enter | KeyCode::Char(' ') => {
                let field = app.provider_setup.field;
                if field == crate::tui::providers::FIELDS.len() - 1 {
                    let draft = app.provider_setup.draft.clone();
                    let value = match draft.to_value() {
                        Ok(value) => value,
                        Err(error) => {
                            app.provider_setup.notice = error;
                            return;
                        }
                    };
                    let secrets = match draft.secret_updates() {
                        Ok(secrets) => secrets,
                        Err(error) => {
                            app.provider_setup.notice = error;
                            return;
                        }
                    };
                    let key = format!("provider.{}", draft.id.trim());
                    match persist_config_setting(app, runtime, tokio, &key, value) {
                        Ok(()) => {
                            if !draft.default_model.trim().is_empty() {
                                let prefix = format!("{}/", draft.id.trim());
                                let model = draft.default_model.trim();
                                let model = if model.starts_with(&prefix) {
                                    model.to_string()
                                } else {
                                    format!("{prefix}{model}")
                                };
                                match persist_config_setting(
                                    app,
                                    runtime,
                                    tokio,
                                    "model",
                                    serde_json::Value::String(model),
                                ) {
                                    Ok(()) => {}
                                    Err(error) => {
                                        app.provider_setup.notice = format!(
                                            "Provider saved, but default model failed: {error}"
                                        );
                                        return;
                                    }
                                }
                            }
                            if !secrets.is_empty() {
                                match persist_provider_secrets(
                                    app,
                                    runtime,
                                    tokio,
                                    draft.id.trim(),
                                    &secrets,
                                ) {
                                    Ok(()) => {}
                                    Err(error) => {
                                        app.provider_setup.notice = format!(
                                            "Provider profile saved, but credentials failed: {error}"
                                        );
                                        return;
                                    }
                                }
                            }
                            app.provider_setup.form = false;
                            app.provider_setup.notice.clear();
                            app.settings_notice = format!(
                                "Provider `{}`{} saved and reloaded in {}",
                                draft.id.trim(),
                                if draft.default_model.trim().is_empty() {
                                    ""
                                } else {
                                    " and set as default"
                                },
                                if app.settings_area == crate::config_model::ConfigArea::Global {
                                    "global config"
                                } else {
                                    "project config"
                                },
                            );
                            app.enter(Mode::Settings);
                        }
                        Err(error) => app.provider_setup.notice = format!("Save failed: {error}"),
                    }
                } else if field == 2 {
                    app.provider_setup.notice = "Use ←/→ to choose the API dialect".into();
                } else if field == 8 {
                    app.provider_setup.draft.enabled = !app.provider_setup.draft.enabled;
                } else {
                    app.provider_setup.input =
                        Some(app.provider_setup.draft.field(field).to_string());
                    app.provider_setup.notice = match field {
                        4 => "API key is hidden · Ctrl+U clears it · Enter accepts · Esc cancels".into(),
                        5 => "Full Authorization value, e.g. Bearer <key> · stored as a secret header".into(),
                        7 => "Headers as TOML inline table, e.g. { X-Team = \"alpha\" } · Enter accepts · Esc cancels".into(),
                        9 => "Model id only, without the provider prefix · blank leaves the current default".into(),
                        _ => "Type value · Ctrl+U clears · Enter accepts · Esc cancels".into(),
                    };
                }
            }
            _ => {}
        }
        return;
    }

    if matches!(key.code, KeyCode::Esc | KeyCode::Tab) {
        app.enter(Mode::Settings);
        return;
    }
    let (config, scoped_config) = runtime
        .config_walk
        .lock()
        .ok()
        .map(|walk| {
            let target = walk.target_for(app.settings_area);
            let scoped = walk
                .layers
                .iter()
                .find(|layer| layer.path == target)
                .map(|layer| crate::config_model::toml_json_value(&layer.values))
                .unwrap_or(serde_json::Value::Null);
            (crate::config_model::toml_json_value(&walk.tree), scoped)
        })
        .unwrap_or((serde_json::Value::Null, serde_json::Value::Null));
    let choices = crate::tui::providers::choices(&config, &scoped_config);
    match key.code {
        KeyCode::Up | KeyCode::Char('k') => {
            app.provider_setup.index = app.provider_setup.index.saturating_sub(1)
        }
        KeyCode::Down | KeyCode::Char('j') => {
            app.provider_setup.index =
                (app.provider_setup.index + 1).min(choices.len().saturating_sub(1));
        }
        KeyCode::Enter => {
            let Some((choice, _)) = choices.get(app.provider_setup.index) else { return };
            if let crate::tui::providers::Choice::Delete(id) = choice {
                let profile_name = scoped_config
                    .get("provider")
                    .and_then(|providers| providers.get(id))
                    .and_then(|provider| provider.get("name"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(id);
                app.enter(Mode::Confirm(Box::new(crate::tui::state::Confirm {
                    kind: crate::tui::state::ConfirmKind::DeleteProviderProfile {
                        id: id.clone(),
                        name: profile_name.to_string(),
                        area: app.settings_area,
                    },
                    preview: "Only the configured entry in this file will be removed; provider templates are untouched.".into(),
                    removed_messages: 0,
                    removed_parts: 0,
                    choice: 0,
                })));
                return;
            }
            let draft = match choice {
                Choice::Template(index) => TEMPLATES
                    .get(*index)
                    .copied()
                    .map(crate::tui::providers::ProviderDraft::from_template),
                Choice::Custom(api) => Some(crate::tui::providers::ProviderDraft::custom(api)),
                Choice::Existing(id) => {
                    Some(crate::tui::providers::ProviderDraft::from_config(id, &config))
                }
                Choice::Delete(_) => None,
            };
            let Some(draft) = draft else { return };
            let notice = if draft.api_key_configured
                || draft.authorization_configured
                || draft.other_secret_headers_configured
            {
                let configured = [
                    draft.api_key_configured.then_some("API key"),
                    draft.authorization_configured.then_some("Authorization header"),
                    draft.other_secret_headers_configured.then_some("sensitive header"),
                ]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(", ");
                format!(
                    "{configured}; leave secret fields blank to keep them · ↑/↓ fields · save at bottom"
                )
            } else {
                "Enter edits · ↑/↓ fields · ←/→ dialect and enabled · save at bottom".into()
            };
            app.provider_setup = SetupState { form: true, draft, notice, ..SetupState::default() };
        }
        _ => {}
    }
}

fn persist_config_setting(
    app: &mut App,
    runtime: &UiRuntime,
    tokio: &tokio::runtime::Handle,
    key: &str,
    value: serde_json::Value,
) -> Result<(), String> {
    let result =
        tokio.block_on(runtime.workspace_client().set_config(app.settings_area, key, value))?;
    let snapshot: crate::config_model::ConfigSnapshot = serde_json::from_value(
        result.get("snapshot").cloned().ok_or("daemon omitted config snapshot")?,
    )
    .map_err(|error| error.to_string())?;
    let _snapshot = snapshot;
    let config_walk =
        crate::config_model::ConfigWalk::load_client(&runtime.identity, &runtime.cwd)?;
    app.settings = crate::settings::Settings::from_config(&config_walk.structured).0;
    app.theme = app.settings.theme;
    *runtime.config_walk.lock().map_err(|_| "config lock is unavailable".to_string())? =
        config_walk;
    Ok(())
}

fn persist_provider_secrets(
    app: &mut App,
    runtime: &UiRuntime,
    tokio: &tokio::runtime::Handle,
    provider: &str,
    secrets: &[(String, String)],
) -> Result<(), String> {
    let result = tokio.block_on(runtime.workspace_client().set_provider_secrets(
        app.settings_area,
        provider,
        secrets,
    ))?;
    let snapshot: crate::config_model::ConfigSnapshot = serde_json::from_value(
        result.get("snapshot").cloned().ok_or("daemon omitted config snapshot")?,
    )
    .map_err(|error| error.to_string())?;
    let _snapshot = snapshot;
    let config_walk =
        crate::config_model::ConfigWalk::load_client(&runtime.identity, &runtime.cwd)?;
    app.settings = crate::settings::Settings::from_config(&config_walk.structured).0;
    app.theme = app.settings.theme;
    *runtime.config_walk.lock().map_err(|_| "config lock is unavailable".to_string())? =
        config_walk;
    Ok(())
}

fn handle_config_recovery_key(
    app: &mut App,
    runtime: &UiRuntime,
    tokio: &tokio::runtime::Handle,
    key: KeyEvent,
) {
    match key.code {
        KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => {
            app.pending_config_edit = None;
            app.settings_notice = "Restore cancelled; the missing file was not recreated".into();
            app.enter(crate::tui::state::Mode::Settings);
        }
        KeyCode::Char('y') | KeyCode::Char('Y') => {
            let Some(edit) = app.pending_config_edit.clone() else { return };
            let result = tokio.block_on(runtime.workspace_client().restore_config(
                edit.area,
                &edit.key,
                edit.value.clone(),
            ));
            match result {
                Ok(response) => {
                    let refreshed = (|| {
                        let snapshot: crate::config_model::ConfigSnapshot =
                            serde_json::from_value(response.get("snapshot")?.clone()).ok()?;
                        let walk = crate::config_model::ConfigWalk::from_snapshot(
                            snapshot,
                            &runtime.identity,
                            &runtime.cwd,
                        )
                        .ok()?;
                        Some(walk)
                    })();
                    if let Some(walk) = refreshed {
                        app.settings = crate::settings::Settings::from_config(&walk.structured).0;
                        app.theme = app.settings.theme;
                        if let Ok(mut current) = runtime.config_walk.lock() {
                            *current = walk;
                        }
                        app.pending_config_edit = None;
                        app.settings_notice =
                            "Restored the startup copy and applied the requested config change"
                                .into();
                        app.enter(crate::tui::state::Mode::Settings);
                    } else {
                        app.settings_notice =
                            "Config was updated, but its snapshot could not be refreshed".into();
                    }
                }
                Err(error) => {
                    app.settings_notice = format!("Restore failed: {error} · y retries, n cancels")
                }
            }
        }
        _ => {}
    }
}

/// Keys while a command's output is on screen.
///
/// Scrolling and stopping only. Nothing here types: the log is being read, not
/// edited, and a viewer that swallowed half the alphabet would be surprising in
/// the one place the user is trying to watch something work.
fn handle_output_key(
    app: &mut App,
    runtime: &UiRuntime,
    tokio: &tokio::runtime::Handle,
    key: KeyEvent,
) {
    // Read the view out before matching: scrolling it borrows the mode, and
    // closing it needs `&mut App`.
    let Some(view) = app.output_mut() else { return };
    match key.code {
        KeyCode::Up | KeyCode::Char('k') => view.scroll_by(-1),
        KeyCode::Down | KeyCode::Char('j') => view.scroll_by(1),
        KeyCode::PageUp => view.scroll_by(-10),
        KeyCode::PageDown => view.scroll_by(10),
        // `End` reattaches, which is what a log viewer is expected to do and is
        // the only way back to live output.
        KeyCode::End => view.follow(),
        _ => {}
    }
    match key.code {
        KeyCode::Esc | KeyCode::Char('q') => app.close_output(),
        // `s`, not `k`: the arrows and `j`/`k` are scroll everywhere else in the
        // app, and taking `k` for stop would make one key mean two things
        // depending on which mode is open.
        KeyCode::Char('s') => app.stop_job(runtime, tokio),
        _ => {}
    }
}

/// Keys for a question the model asked.
/// Two modes, because the model may offer suggestions *or* ask something open.
/// `Tab` moves between them rather than making the user guess: a list you can
/// only pick from is not a question, and a text box that hides the options
/// discards the recommendation the model made.
///
/// Typing goes to the text field unless a modifier says otherwise, because the
/// overwhelmingly common action is to type an answer and a `y` keystroke eaten
/// as a character would be indefensible.
fn handle_question_key(
    app: &mut App,
    runtime: &UiRuntime,
    tokio: &tokio::runtime::Handle,
    key: KeyEvent,
) {
    let Some(form) = app.question.as_ref() else { return };
    let typing = form.typing;
    let has_options =
        form.questions.get(form.current).is_some_and(|field| !field.options.is_empty());
    let multiple = form.questions.get(form.current).is_some_and(|field| field.multiple);

    match key.code {
        // Ctrl+C is handled before this point, so it quits rather than typing a
        // control character. Esc closes the form without answering.
        KeyCode::Esc => app.cancel_question(runtime, tokio),

        KeyCode::Enter => app.submit_question(runtime, tokio),

        // Moving between options, or between options and the text field. Both
        // directions work whichever mode is active, so the user never has to
        // know which one they are in to get where they want to go.
        KeyCode::Tab | KeyCode::BackTab if has_options => app.toggle_question_typing(),
        KeyCode::Up => app.move_question_choice(-1),
        KeyCode::Down => app.move_question_choice(1),
        KeyCode::Char('j') if !typing && has_options => app.move_question_choice(1),
        KeyCode::Char('k') if !typing && has_options => app.move_question_choice(-1),

        // Space and Enter both take the highlighted option. Space because it is
        // the muscle memory for a list, Enter because it is the muscle memory
        // for a form.
        KeyCode::Char(' ') => app.toggle_question_choice(),
        KeyCode::Char('c') if ctrl(key) => app.toggle_question_choice(),

        KeyCode::Backspace if typing => {
            if let Some(form) = app.question.as_mut() {
                form.typed.pop();
            }
        }
        KeyCode::Char(c) if typing && !ctrl(key) => app.question_typed(&c.to_string()),
        KeyCode::Char(c) if !typing && !ctrl(key) => app.question_typed(&c.to_string()),

        _ => {}
    }
    // `multiple` is read to keep the decision visible at the call site: an
    // option on a multiple question toggles rather than replacing.
    let _ = multiple;
}

fn ctrl(key: KeyEvent) -> bool {
    key.modifiers.contains(KeyModifiers::CONTROL)
}

/// Keys for the confirm dialog.
///
/// `y` and `n` are the short paths, because a two-button dialog that makes you
/// arrow across and press Enter to say "yes, delete this" is a dialog people
/// answer wrong.
fn handle_confirm_key(
    app: &mut App,
    runtime: &UiRuntime,
    tokio: &tokio::runtime::Handle,
    key: KeyEvent,
) {
    match key.code {
        // Cancel is the default and the easy key. There is no key that deletes
        // history which is also the key you press while reading.
        KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => {
            app.answer_confirm(runtime, tokio, false)
        }
        KeyCode::Char('y') | KeyCode::Char('Y') => app.answer_confirm(runtime, tokio, true),
        KeyCode::Up | KeyCode::Left | KeyCode::Char('k') | KeyCode::Char('h') => {
            if let Some(confirm) = app.confirm_mut() {
                confirm.move_by(-1);
            }
        }
        KeyCode::Down | KeyCode::Right | KeyCode::Char('j') | KeyCode::Char('l') => {
            if let Some(confirm) = app.confirm_mut() {
                confirm.move_by(1);
            }
        }
        KeyCode::Enter => {
            let confirmed = app.confirm().is_some_and(Confirm::is_confirmed);
            app.answer_confirm(runtime, tokio, confirmed);
        }
        _ => {}
    }
}

/// Keys for the fork/revert menu.
fn handle_menu_key(
    app: &mut App,
    runtime: &UiRuntime,
    tokio: &tokio::runtime::Handle,
    key: KeyEvent,
) {
    match key.code {
        KeyCode::Esc => app.close_menu(),
        KeyCode::Up | KeyCode::Char('k') => {
            if let Some(menu) = app.menu_mut() {
                menu.move_by(-1);
            }
        }
        KeyCode::Down | KeyCode::Char('j') => {
            if let Some(menu) = app.menu_mut() {
                menu.move_by(1);
            }
        }
        KeyCode::Enter => {
            let action = app.menu().map(MessageMenu::selected);
            if let Some(action) = action {
                app.apply_menu(runtime, tokio, action);
            }
        }
        _ => {}
    }
}

fn handle_palette_key(
    app: &mut App,
    runtime: &UiRuntime,
    tokio: &tokio::runtime::Handle,
    key: KeyEvent,
) {
    match key.code {
        KeyCode::Esc => app.hide_palette(),
        KeyCode::Up => app.palette_index = app.palette_index.saturating_sub(1),
        KeyCode::Down => {
            let last = ui::command_palette_matches(&app.palette_filter).len().saturating_sub(1);
            app.palette_index = (app.palette_index + 1).min(last);
        }
        KeyCode::Backspace => {
            app.palette_filter.pop();
            app.palette_index = 0;
        }
        KeyCode::Enter => {
            // Indexed into the same list the renderer drew. They used to be
            // different lists: this filtered on the command's *name* and
            // `draw_palette` filtered on its *help text*, so a filter matching
            // only a description highlighted one row and ran another.
            let command = ui::command_palette_matches(&app.palette_filter)
                .get(app.palette_index)
                .map(|(name, _)| *name);
            if let Some(command) = command {
                let command = command.to_string();
                app.hide_palette();
                app.command(runtime, tokio, &command);
            }
        }
        KeyCode::Char(c) if !ctrl(key) => {
            app.palette_filter.push(c);
            app.palette_index = 0;
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn followed_event_preserves_durable_cursor_and_payload() {
        let value = serde_json::json!({
            "id": "evt_1",
            "created": 42,
            "type": "session.text.delta",
            "session_id": "ses_1",
            "data": {"text": "hello"},
            "seq": 9,
            "durable": true
        });
        let event = followed_event(&value).expect("valid event frame");
        assert_eq!(event.kind, "session.text.delta");
        assert_eq!(event.session_id.as_deref(), Some("ses_1"));
        assert_eq!(event.seq, Some(9));
        assert_eq!(event.data["text"], "hello");
    }

    #[test]
    fn malformed_followed_events_are_ignored() {
        assert!(followed_event(&serde_json::json!({"type": "session.text.delta"})).is_none());
    }

    #[test]
    fn follow_cursor_never_moves_backwards_and_duplicate_events_are_rejected() {
        let mut cursor = 7;
        advance_follow_cursor(&mut cursor, "attached", &serde_json::json!({"cursor": 7}));
        advance_follow_cursor(&mut cursor, "replay_event", &serde_json::json!({"seq": 9}));
        advance_follow_cursor(&mut cursor, "live_event", &serde_json::json!({"seq": 8}));
        assert_eq!(cursor, 9);

        let duplicate = neurust::bus::Event {
            id: "evt_old".into(),
            created: 0,
            kind: "session.text.delta".into(),
            session_id: Some("ses_1".into()),
            data: serde_json::Value::Null,
            seq: Some(9),
            durable: true,
        };
        assert!(!follow_event_is_new(cursor, &duplicate));
    }
}

// Commands live on `App::command`, so the palette's honesty test can compare
// the palette against the one dispatcher that actually implements it.
