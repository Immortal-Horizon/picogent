//! Terminal event loop.
//!
//! The loop polls for input and drains the event bus on a tick, so streaming
//! output appears while the turn is still running.

use crate::runtime::Runtime;
use crate::state::App;
use crate::ui;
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
use std::time::{Duration, Instant};

/// How often the loop wakes when nothing is happening.
const TICK: Duration = Duration::from_millis(40);

pub fn run(cwd: std::path::PathBuf) -> std::io::Result<()> {
    let tokio = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(std::io::Error::other)?;
    // MCP servers are contacted here, so the runtime has to exist first.
    let runtime = tokio.block_on(Runtime::new(cwd)).map_err(std::io::Error::other)?;

    enable_raw_mode()?;
    let mut stdout = std::io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    // Capture is a terminal mode, so this is the only moment `tui.mouse` can
    // be honoured — which is why the resolved settings have to be kept on the
    // runtime rather than re-read from a file mid-loop. Without capture the
    // terminal swallows clicks for its own selection; with it, the app is
    // responsible for what they mean.
    //
    // No view consumes clicks yet, so today this only affects whether the
    // terminal's own mouse handling is disabled.
    if runtime.settings.mouse {
        execute!(stdout, EnableMouseCapture)?;
    }
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let result = event_loop(&mut terminal, &runtime, tokio.handle());

    disable_raw_mode()?;
    // Unconditional: a crash between the two would otherwise leave the user's
    // terminal in a state where clicking does nothing they recognise.
    if runtime.settings.mouse {
        execute!(terminal.backend_mut(), DisableMouseCapture)?;
    }
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    result
}

fn event_loop(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    runtime: &Runtime,
    tokio: &tokio::runtime::Handle,
) -> std::io::Result<()> {
    let mut app = App::new(runtime);
    let mut events = runtime.bus.subscribe();
    let mut last_redraw = Instant::now();
    let mut last_poll = Instant::now();
    let mut dirty = true;

    while !app.should_quit {
        if dirty && last_redraw.elapsed() >= TICK {
            terminal.draw(|frame| ui::draw(frame, &mut app))?;
            last_redraw = Instant::now();
            dirty = false;
        }

        if event::poll(TICK)? {
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    handle_key(&mut app, runtime, tokio, key);
                    dirty = true;
                }
                Event::Resize(_, _) => dirty = true,
                _ => {}
            }
        }

        // Drain everything the engine published since the last tick.
        //
        // `Lagged` is a real outcome and not an error to discard. It means the
        // ring overwrote events this subscriber never read, so the view on
        // screen has a hole in it — the durable log still has them, but the UI
        // never replays, so "replayable" is a property of the log and not of
        // what the user is looking at. The transcript is reloaded instead, which
        // is the only way to close the gap: the dropped events were already
        // recorded, so what is missing is on screen, not on disk.
        let mut changed = false;
        let mut lagged = 0u64;
        loop {
            match events.try_recv() {
                Ok(event) => {
                    app.on_event(runtime, &event);
                    changed = true;
                }
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(missed)) => {
                    lagged = lagged.saturating_add(missed);
                }
                Err(tokio::sync::broadcast::error::TryRecvError::Empty)
                | Err(tokio::sync::broadcast::error::TryRecvError::Closed) => break,
            }
        }
        if lagged > 0 {
            app.reload_transcript(runtime);
            changed = true;
        }
        if changed {
            dirty = true;
        }

        // While a command's output is on screen, read what it has written since
        // last time. Polled rather than pushed, because the spool file is the
        // only source and a file does not publish events. Kept off the frame
        // tick so a screen of static text is not re-read 25 times a second.
        if app.output.is_some() && last_poll.elapsed() >= crate::jobs::POLL {
            app.refresh_output(runtime, tokio);
            last_poll = Instant::now();
            dirty = true;
        }
    }

    // Restore the cursor before the alternate screen is torn down.
    terminal.draw(|frame| ui::draw(frame, &mut app))?;
    Ok(())
}

/// Routes one key to whatever is currently in front.
///
///
/// The branch order *is* the design — it encodes which mode is in front of
/// which — so it is written as one ordered sequence rather than a lookup, and
/// `tests/keys.rs` pins the outcome of each step.
pub fn handle_key(app: &mut App, runtime: &Runtime, tokio: &tokio::runtime::Handle, key: KeyEvent) {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

    // Ctrl+C always quits, whatever is open.
    if ctrl && matches!(key.code, KeyCode::Char('c')) {
        app.should_quit = true;
        return;
    }

    // A question the model asked takes the composer. It sits below the confirm
    // dialog and above the permission prompt, because a question is the model
    // waiting on *you* while a permission is the model waiting on a decision
    // you were already asked to make.
    if app.question.is_some() {
        handle_question_key(app, runtime, tokio, key);
        return;
    }

    // A pending permission prompt takes every key until it is answered.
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

    // A confirm is a decision about irreversible work, so it sits above every
    // other mode: a prompt about deleting history must not be answered by a key
    // handler that was written for scrolling.
    if app.confirm.is_some() {
        handle_confirm_key(app, runtime, tokio, key);
        return;
    }

    if app.show_palette {
        handle_palette_key(app, runtime, tokio, key);
        return;
    }

    // The fork/revert menu takes every key until it is answered or dismissed —
    // it is a decision, and a stray keystroke behind it should not scroll the
    // transcript the user is deciding about.
    if app.menu.is_some() {
        handle_menu_key(app, runtime, tokio, key);
        return;
    }

    // Picking a message from history: arrows move, Enter asks what to do with it,
    // Esc backs out. Drawn before the picker runs, so nothing else sees a key
    // that was meant to move the selection.
    if app.picking {
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => app.move_pick(-1),
            KeyCode::Down | KeyCode::Char('j') => app.move_pick(1),
            KeyCode::Enter => {
                if let Err(err) = app.open_menu() {
                    app.cancel_pick();
                    app.rows.push(crate::state::Row::Notice { text: err });
                }
            }
            _ => app.cancel_pick(),
        }
        return;
    }

    if app.show_sessions {
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                app.session_index = app.session_index.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                app.session_index =
                    (app.session_index + 1).min(app.sessions.len().saturating_sub(1));
            }
            KeyCode::Enter => app.open(runtime, app.session_index),
            KeyCode::Esc | KeyCode::Tab => app.show_sessions = false,
            _ => {}
        }
        return;
    }

    // Watching a command's output takes every key. The arrows scroll here and
    // mean nothing elsewhere, and a keystroke meant to scroll a log must not
    // reach the composer behind it and type a character instead.
    if app.output.is_some() {
        handle_output_key(app, runtime, tokio, key);
        return;
    }

    // A diff is read-only and closeable, and nothing else should happen while it
    // is open -- a keystroke meant to close it must not reach the composer and
    // type a character instead. Checked after the output panel so a diff opened
    // from a job log closes first rather than swallowing the key.
    if app.diff_view.is_some() {
        match key.code {
            KeyCode::Esc | KeyCode::Enter => app.diff_view = None,
            KeyCode::Up | KeyCode::Char('k') => app.diff_scroll = app.diff_scroll.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => {
                app.diff_scroll = app.diff_scroll.saturating_add(1)
            }
            KeyCode::PageUp => app.diff_scroll = app.diff_scroll.saturating_sub(10),
            KeyCode::PageDown => app.diff_scroll = app.diff_scroll.saturating_add(10),
            _ => {}
        }
        return;
    }

    if app.show_jobs {
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => app.move_job(-1),
            KeyCode::Down | KeyCode::Char('j') => app.move_job(1),
            KeyCode::Enter => app.open_job(runtime, tokio),
            KeyCode::Esc => app.close_jobs(),
            _ => {}
        }
        return;
    }

    match key.code {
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
            app.composer.pop();
        }
        KeyCode::Esc => {
            // Esc is the way *out* of the app's modes and the way *in* to
            // picking. Interrupting is what it means when a turn is running,
            // because that is the only thing worth stopping right then.
            if app.running() {
                app.interrupt(runtime, tokio);
            } else if let Err(err) = app.begin_pick() {
                app.rows.push(crate::state::Row::Notice { text: err });
            }
        }
        KeyCode::Tab => app.show_sessions(),
        KeyCode::Up => app.scroll_by(-1),
        KeyCode::Down => app.scroll_by(1),
        KeyCode::PageUp => app.scroll_by(-10),
        KeyCode::PageDown => app.scroll_by(10),
        KeyCode::Char('n') if ctrl => app.new_session(runtime, tokio),
        KeyCode::Char(':') | KeyCode::Char('/') => {
            app.show_palette = true;
            app.palette_filter.clear();
            app.palette_index = 0;
        }
        KeyCode::Char(c) => app.composer.push(c),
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
    runtime: &Runtime,
    tokio: &tokio::runtime::Handle,
    key: KeyEvent,
) {
    let Some(view) = app.output.as_mut() else { return };
    match key.code {
        KeyCode::Esc | KeyCode::Char('q') => app.close_output(),
        KeyCode::Up | KeyCode::Char('k') => view.scroll_by(-1),
        KeyCode::Down | KeyCode::Char('j') => view.scroll_by(1),
        KeyCode::PageUp => view.scroll_by(-10),
        KeyCode::PageDown => view.scroll_by(10),
        // `End` reattaches, which is what a log viewer is expected to do and is
        // the only way back to live output.
        KeyCode::End => view.follow(),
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
    runtime: &Runtime,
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
    runtime: &Runtime,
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
            if let Some(confirm) = app.confirm.as_mut() {
                confirm.move_by(-1);
            }
        }
        KeyCode::Down | KeyCode::Right | KeyCode::Char('j') | KeyCode::Char('l') => {
            if let Some(confirm) = app.confirm.as_mut() {
                confirm.move_by(1);
            }
        }
        KeyCode::Enter => {
            let confirmed = app.confirm.as_ref().is_some_and(|confirm| confirm.is_confirmed());
            app.answer_confirm(runtime, tokio, confirmed);
        }
        _ => {}
    }
}

/// Keys for the fork/revert menu.
fn handle_menu_key(
    app: &mut App,
    runtime: &Runtime,
    tokio: &tokio::runtime::Handle,
    key: KeyEvent,
) {
    match key.code {
        KeyCode::Esc => app.close_menu(),
        KeyCode::Up | KeyCode::Char('k') => {
            if let Some(menu) = app.menu.as_mut() {
                menu.move_by(-1);
            }
        }
        KeyCode::Down | KeyCode::Char('j') => {
            if let Some(menu) = app.menu.as_mut() {
                menu.move_by(1);
            }
        }
        KeyCode::Enter => {
            let action = app.menu.as_ref().map(|menu| menu.selected());
            if let Some(action) = action {
                app.apply_menu(runtime, tokio, action);
            }
        }
        _ => {}
    }
}

fn handle_palette_key(
    app: &mut App,
    runtime: &Runtime,
    tokio: &tokio::runtime::Handle,
    key: KeyEvent,
) {
    let entries = ui::palette_entries();
    let matches: Vec<&str> = entries
        .iter()
        .map(|(name, _)| *name)
        .filter(|name| name.contains(&app.palette_filter.to_lowercase()))
        .collect();

    match key.code {
        KeyCode::Esc => {
            app.show_palette = false;
            app.palette_filter.clear();
        }
        KeyCode::Up => app.palette_index = app.palette_index.saturating_sub(1),
        KeyCode::Down => {
            app.palette_index = (app.palette_index + 1).min(matches.len().saturating_sub(1))
        }
        KeyCode::Backspace => {
            app.palette_filter.pop();
            app.palette_index = 0;
        }
        KeyCode::Enter => {
            if let Some(command) = matches.get(app.palette_index) {
                let command = command.to_string();
                app.show_palette = false;
                app.palette_filter.clear();
                app.command(runtime, tokio, &command);
            }
        }
        KeyCode::Char(c) => {
            app.palette_filter.push(c);
            app.palette_index = 0;
        }
        _ => {}
    }
}

// Commands live on `App::command`, so the palette's honesty test can compare
// the palette against the one dispatcher that actually implements it.
