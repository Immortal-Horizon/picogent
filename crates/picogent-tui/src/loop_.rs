//! Terminal event loop.
//!
//! The loop polls for input and drains the event bus on a tick, so streaming
//! output appears while the turn is still running.

use crate::runtime::Runtime;
use crate::state::{App, Row, Theme};
use crate::ui;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;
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
    let runtime = tokio
        .block_on(Runtime::new(cwd))
        .map_err(std::io::Error::other)?;

    enable_raw_mode()?;
    let mut stdout = std::io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let result = event_loop(&mut terminal, &runtime, tokio.handle());

    disable_raw_mode()?;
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
        let mut changed = false;
        while let Ok(event) = events.try_recv() {
            app.on_event(runtime, &event);
            changed = true;
        }
        if changed {
            dirty = true;
        }
    }

    // Restore the cursor before the alternate screen is torn down.
    terminal.draw(|frame| ui::draw(frame, &mut app))?;
    Ok(())
}

fn handle_key(
    app: &mut App,
    runtime: &Runtime,
    tokio: &tokio::runtime::Handle,
    key: KeyEvent,
) {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

    // Ctrl+C always quits, whatever is open.
    if ctrl && matches!(key.code, KeyCode::Char('c')) {
        app.should_quit = true;
        return;
    }

    // A pending permission prompt takes every key until it is answered.
    if app.ask.is_some() {
        match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => app.reply_permission(runtime, tokio, "once"),
            KeyCode::Char('a') | KeyCode::Char('A') => app.reply_permission(runtime, tokio, "always"),
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                app.reply_permission(runtime, tokio, "reject")
            }
            _ => {}
        }
        return;
    }

    if app.show_palette {
        handle_palette_key(app, runtime, tokio, key);
        return;
    }

    if app.show_sessions {
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                app.session_index = app.session_index.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                app.session_index = (app.session_index + 1).min(app.sessions.len().saturating_sub(1));
            }
            KeyCode::Enter => app.open(runtime, app.session_index),
            KeyCode::Esc | KeyCode::Tab => app.show_sessions = false,
            _ => {}
        }
        return;
    }

    match key.code {
        KeyCode::Enter => {
            let text = app.composer.trim().to_string();
            if text.starts_with('/') {
                app.composer.clear();
                run_command(app, runtime, tokio, &text);
            } else {
                app.submit(runtime, tokio);
            }
        }
        KeyCode::Backspace => {
            app.composer.pop();
        }
        KeyCode::Esc => {
            if app.running {
                app.interrupt(runtime, tokio);
            }
        }
        KeyCode::Tab => app.show_sessions = true,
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
                run_command(app, runtime, tokio, &command);
            }
        }
        KeyCode::Char(c) => {
            app.palette_filter.push(c);
            app.palette_index = 0;
        }
        _ => {}
    }
}

/// Commands are real: every one of these does what it says.
fn run_command(
    app: &mut App,
    runtime: &Runtime,
    tokio: &tokio::runtime::Handle,
    text: &str,
) {
    let command = text.split_whitespace().next().unwrap_or_default().to_lowercase();
    match command.as_str() {
        "/new" => app.new_session(runtime, tokio),
        "/interrupt" => {
            if !app.running {
                app.rows.push(Row::Notice { text: "nothing is running".into() });
            } else {
                app.interrupt(runtime, tokio);
            }
        }
        "/sessions" => app.show_sessions = true,
        "/reload" => {
            // Re-registers config and MCP servers. Without this a server that
            // failed to start stays broken for the whole process, and editing
            // config means restarting.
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
                        app.rows.push(Row::Notice { text: line });
                    }
                }
                Err(err) => {
                    app.rows.push(Row::Notice { text: format!("reload failed: {err}") });
                }
            }
        }
        "/theme" => {
            app.theme = match app.theme {
                Theme::Dark => Theme::Light,
                Theme::Light => Theme::Dark,
            }
        }
        "/quit" | "/exit" => app.should_quit = true,
        "" => {}
        other => {
            app.rows.push(Row::Notice { text: format!("unknown command `{other}`") });
        }
    }
}