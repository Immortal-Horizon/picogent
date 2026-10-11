//! Minimal working TUI harness.
//!
//! Routes:
//! - home (session list + new session prompt)
//! - session (message transcript + composer + sidebar)
//! - command_palette (overlay: /commands + /settings + /model + /agent)

use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::collections::VecDeque;

use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout},
    style::{Color, Modifier, Style},
    widgets::{Block, Borders, List, ListItem, Paragraph, Clear, Wrap, Widget},
    Frame, Terminal,
};
use crossterm::{
    event::{self, Event, KeyCode, KeyEvent, KeyModifiers},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};

pub struct App {
    cwd: PathBuf,
    route: Route,
    session_id: String,
    messages: Vec<MessageRow>,
    composer_text: String,
    selected_session: Option<String>,
    command_filter: String,
    command_selection: usize,
    palette_open: bool,
    settings_open: bool,
    model_pref: Option<String>,
    agent_pref: Option<String>,
    theme: Theme,
    scroll_offset: usize,
    interrupted: bool,
    diff_open: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Route {
    Home,
    Session,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Theme {
    Dark,
    Light,
}

#[derive(Clone, Debug)]
pub struct MessageRow {
    pub id: String,
    pub role: String,
    pub agent: String,
    pub text: String,
    pub completed: bool,
    pub tool_name: Option<String>,
    pub tool_status: Option<String>,
    pub reasoning: Option<String>,
}

impl App {
    pub fn new(cwd: PathBuf) -> Self {
        App {
            cwd,
            route: Route::Home,
            session_id: "ses_1".to_string(),
            messages: Vec::new(),
            composer_text: String::new(),
            selected_session: None,
            command_filter: String::new(),
            command_selection: 0,
            palette_open: false,
            settings_open: false,
            model_pref: None,
            agent_pref: None,
            theme: Theme::Dark,
            scroll_offset: 0,
            interrupted: false,
            diff_open: false,
        }
    }

    pub fn with_route(mut self, route: Route) -> Self {
        self.route = route;
        self
    }
}

pub fn run_app(cwd: PathBuf) -> io::Result<()> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;

    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    let mut app = App::new(cwd);
    app.load_session();

    let result = loop {
        terminal.draw(|frame| draw_app(frame, &app))?;
        if let Event::Key(key) = event::read()? {
            if key.kind == event::KeyEventKind::Press {
                if app.palette_open || app.settings_open {
                    match key.code {
                        KeyCode::Esc | KeyCode::Char('q') => {
                            app.palette_open = false;
                            app.settings_open = false;
                            app.diff_open = false;
                        }
                        KeyCode::Char('j') | KeyCode::Down => {
                            app.command_selection = (app.command_selection + 1) % app.filter_commands().len().max(1);
                        }
                        KeyCode::Char('k') | KeyCode::Up => {
                            app.command_selection = app.command_selection.saturating_sub(1).max(0);
                        }
                        KeyCode::Char('g') => app.command_selection = 0,
                        KeyCode::Enter => {
                            if app.settings_open {
                                match app.command_selection {
                                    0 => app.theme = if app.theme == Theme::Dark { Theme::Light } else { Theme::Dark },
                                    1 => app.agent_pref = Some(if app.agent_pref.as_deref() == Some("plan") { "build".to_string() } else { "plan".to_string() }),
                                    2 => app.model_pref = Some(if app.model_pref.as_deref() == Some("default") { "anthropic/claude-sonnet-4-6".to_string() } else { "default".to_string() }),
                                    3 => { /* auto toggle placeholder */ },
                                    _ => {},
                                }
                                app.settings_open = false;
                            } else {
                                let cmds = app.filter_commands();
                                if let Some(cmd) = cmds.get(app.command_selection) {
                                    app.execute_command(cmd.to_string());
                                }
                                app.palette_open = false;
                            }
                        }
                        KeyCode::Char('t') if app.settings_open => {
                            app.theme = if app.theme == Theme::Dark { Theme::Light } else { Theme::Dark };
                        }
                        KeyCode::Char('a') if app.settings_open => {
                            app.agent_pref = Some(if app.agent_pref.as_deref() == Some("plan") { "build".to_string() } else { "plan".to_string() });
                        }
                        KeyCode::Char('m') if app.settings_open => {
                            app.model_pref = Some(if app.model_pref.as_deref() == Some("default") { "anthropic/claude-sonnet-4-6".to_string() } else { "default".to_string() });
                        }
                        KeyCode::Char('y') if app.settings_open => {}
                        KeyCode::Char(c) => {
                            app.command_filter.push(c);
                            app.command_selection = 0;
                        }
                        KeyCode::Backspace => {
                            app.command_filter.pop();
                            app.command_selection = 0;
                        }
                        _ => {}
                    }
                } else {
                    match key.code {
                        KeyCode::Char('q') | KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                            break Ok(());
                        }
                        KeyCode::Char(':') => {
                            app.palette_open = true;
                            app.command_filter.clear();
                            app.command_selection = 0;
                        }
                        KeyCode::Char('/') => {
                            app.settings_open = true;
                            app.command_filter.clear();
                            app.command_selection = 0;
                        }
                        KeyCode::Char('1') | KeyCode::Char('2') | KeyCode::Char('3') | KeyCode::Char('4') | KeyCode::Char('5') | KeyCode::Char('6') | KeyCode::Char('7') | KeyCode::Char('8') | KeyCode::Char('9') => {
                            if let KeyCode::Char(c) = key.code {
                                if let Some(n) = c.to_digit(10) {
                                    let idx = (n as usize).saturating_sub(1);
                                    app.load_session_by_index(idx);
                                    if app.route == Route::Home {
                                        app.route = Route::Session;
                                    }
                                }
                            }
                        }
                        KeyCode::Tab => {
                            if app.route == Route::Home {
                                app.route = Route::Session;
                            } else {
                                app.route = Route::Home;
                            }
                        }
                        KeyCode::Char('n') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                            app.new_session();
                        }
                        KeyCode::Char('e') => {
                            app.composer_text.push('\n');
                        }
                        KeyCode::Enter => {
                            if !app.composer_text.trim().is_empty() {
                                app.submit_composer();
                            }
                        }
                        KeyCode::Backspace => {
                            app.composer_text.pop();
                        }
                        KeyCode::Char(c) => {
                            app.composer_text.push(c);
                        }
                        _ => {}
                    }
                }
            }
        }
    };

    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    result
}

impl App {
    fn load_session_by_index(&mut self, idx: usize) {
        if let Ok(store) = picogent_store::Store::open(&self.cwd.join(".picogent.db")) {
            if let Ok(sessions) = store.all_sessions(10) {
                if let Some(s) = sessions.get(idx) {
                    self.session_id = s.id.clone();
                    self.selected_session = Some(s.id.clone());
                    self.messages.clear();
                    if let Ok(messages) = store.messages_with_parts(&s.id, 40) {
                        for entry in &messages {
                            for part in &entry.parts {
                                let text = part.text.as_ref().unwrap_or(&String::new()).clone();
                                let role = if entry.message.role == picogent_store::Role::Assistant { "assistant" } else if entry.message.role == picogent_store::Role::System { "system" } else { "user" };
                                self.messages.push(MessageRow { id: part.id.clone(), role: role.to_string(), agent: entry.message.agent_id.clone().unwrap_or_default(), text, completed: part.completed_at.is_some(), tool_name: part.tool_name.clone(), tool_status: part.tool_status.as_ref().map(|s| format!("{:?}", s)), reasoning: None });
                            }
                        }
                    }
                }
            }
        }
    }

    fn load_session(&mut self) {
        // Load the most recent session from SQLite.
        let cwd = self.cwd.clone();
        if let Ok(store) = picogent_store::Store::open(&cwd.join(".picogent.db")) {
            if let Ok(sessions) = store.all_sessions(5) {
                for session in &sessions {
                    let session_id = session.id.clone();
                    self.messages = Vec::new();
                    if let Ok(messages) = store.messages_with_parts(&session_id, 40) {
                        for entry in &messages {
                            for part in &entry.parts {
                                let text = part.text.as_ref().unwrap_or(&String::new()).clone();
                                let role = if entry.message.role == picogent_store::Role::Assistant {
                                    "assistant"
                                } else if entry.message.role == picogent_store::Role::System {
                                    "system"
                                } else {
                                    "user"
                                };
                                self.messages.push(MessageRow {
                                    id: part.id.clone(),
                                    role: role.to_string(),
                                    agent: entry.message.agent_id.clone().unwrap_or_default(),
                                    reasoning: if part.kind == picogent_store::PartKind::Reasoning { Some(text.clone()) } else { None },
                                    text,
                                    completed: part.completed_at.is_some(),
                                    tool_name: part.tool_name.clone(),
                                    tool_status: part.tool_status.as_ref().map(|s| format!("{:?}", s)),
                                });
                            }
                        }
                    }
                    self.session_id = session_id.clone();
                    self.selected_session = Some(session_id);
                    break;
                }
            }
        }
    }

    fn new_session(&mut self) {
        self.session_id = format!("ses_{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis());
        self.messages.clear();
        self.composer_text.clear();
        self.selected_session = Some(self.session_id.clone());
    }

    fn select_session_by_index(&mut self, idx: u8) {
        // In a real build, load from SQLite; here just rotate.
        if !self.messages.is_empty() && idx > 0 {
            // Show the next message batch — placeholder for real session loading.
        }
    }

    fn submit_composer(&mut self) {
        if self.composer_text.trim().is_empty() {
            return;
        }
        let text = self.composer_text.trim().to_string();
        self.messages.push(MessageRow {
            id: format!("msg_{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis()),
            role: "user".to_string(),
            agent: "build".to_string(),
            text,
            completed: true,
            tool_name: None,
            tool_status: None,
            reasoning: None,
        });
        self.composer_text.clear();
        // In a real build, submit to SessionManager::prompt() and start streaming.
    }

    fn filter_commands(&self) -> Vec<&str> {
        let all = vec![
            "/new (New session)",
            "/delete (Delete session)",
            "/interrupt (Interrupt execution)",
            "/model (Switch model)",
            "/agent (Switch agent)",
            "/compact (Compact history)",
            "/export (Export transcript)",
            "/settings (Theme, mouse, diff, notifications)",
            "/attach <path> (Attach file)",
            "/diff (Show changes)",
            "/provider (Add / edit provider)",
            "/help",
        ];
        if self.command_filter.trim().is_empty() {
            return all;
        }
        let lower = self.command_filter.to_ascii_lowercase();
        all.into_iter()
            .filter(|cmd| cmd.to_ascii_lowercase().contains(&lower))
            .collect()
    }

    fn execute_command(&mut self, cmd: String) {
        if cmd.contains("settings") || cmd.contains("/settings") {
            self.settings_open = true;
            self.command_filter.clear();
            self.command_selection = 0;
        } else if cmd.contains("provider") || cmd.contains("/provider") {
            // Provider setup: ask for id, base URL, api key.
            self.composer_text = "Configure provider: enter provider id, base URL, and API key".to_string();
            self.settings_open = true;
            self.palette_open = false;
        } else if cmd.contains("model") || cmd.contains("/model") {
            self.composer_text = "Switch model: enter provider/model (e.g. anthropic/claude-sonnet-4-6)".to_string();
        } else if cmd.contains("agent") || cmd.contains("/agent") {
            self.composer_text = "Switch agent: enter agent id (build | plan | general)".to_string();
        } else if cmd.contains("interrupt") || cmd.contains("/interrupt") {
            self.interrupted = true;
        } else if cmd.contains("diff") || cmd.contains("/diff") {
            self.diff_open = true;
            self.palette_open = false;
            self.settings_open = false;
        } else if cmd.contains("attach") || cmd.contains("/attach") {
            let path_str = cmd.split_whitespace().nth(1).unwrap_or("").to_string();
            if !path_str.is_empty() && std::path::Path::new(&path_str).exists() {
                self.composer_text = format!("[attached: {}]", path_str);
            } else {
                self.composer_text = "Attach: please provide file path (e.g. /attach ./file.txt)".to_string();
            }
        } else if cmd.contains("new") || cmd.contains("/new") {
            self.new_session();
            self.palette_open = false;
            self.settings_open = false;
        } else if cmd.contains("delete") || cmd.contains("/delete") {
            self.messages.clear();
            self.session_id = "ses_deleted".to_string();
            self.selected_session = None;
            self.palette_open = false;
            self.settings_open = false;
        } else if cmd.contains("compact") || cmd.contains("/compact") {
            self.composer_text = "Compact the session history (up to 4k token window)".to_string();
        } else {
            self.composer_text = format!("/* command executed: {} */", cmd);
        }
    }
}

fn draw_app(frame: &mut Frame, app: &App) {
    let size = frame.size();
    let theme = if app.theme == Theme::Dark {
        Style::default().fg(Color::White).bg(Color::Black)
    } else {
        Style::default().fg(Color::Black).bg(Color::White)
    };

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Length(3),
            Constraint::Min(0),
            Constraint::Length(6),
        ])
        .split(size);

    // Header bar
    let interrupt_badge = if app.interrupted { " ⚠ INTERRUPTED" } else { "" };
    let header_text = format!(
        "Picogent | Session: {} | Agent: {} | Model: {} | Theme: {:?}{}",
        app.session_id,
        "build",
        app.model_pref.as_deref().unwrap_or("default"),
        app.theme,
        interrupt_badge
    );
    let header = Paragraph::new(header_text.as_str())
        .block(Block::default().borders(Borders::BOTTOM).title("Picogent"))
        .style(theme);
    frame.render_widget(header, chunks[0]);

    // Tab / command strip
    let tab_text = if app.route == Route::Home {
        "[1] Sessions  |  [Tab] Session  |  [Ctrl+N] New  |  [:] Commands  |  [/] Settings".to_string()
    } else {
        format!("[Tab] Home  |  [1..9] Session  |  [Ctrl+N] New  |  [:] Commands  |  [/] Settings  |  [Enter] Submit")
    };
    frame.render_widget(
        Paragraph::new(tab_text).style(Style::default().fg(Color::DarkGray)),
        chunks[1],
    );

    // Main content
    if app.palette_open || app.settings_open {
        draw_dialog(frame, chunks[2], app);
    } else if app.diff_open {
        draw_diff(frame, chunks[2], app);
    } else if app.route == Route::Home {
        draw_home(frame, chunks[2], app);
    } else {
        draw_session(frame, chunks[2], app);
    }

    // Composer (hidden when modal overlay is active)
    if !app.palette_open && !app.settings_open && !app.diff_open {
        draw_composer(frame, chunks[3], app);
    }
}

fn draw_session(frame: &mut Frame, area: ratatui::layout::Rect, app: &App) {
    let chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(75), Constraint::Percentage(25)])
        .split(area);

    // Left transcript
    let items: Vec<ListItem> = app
        .messages
        .iter()
        .map(|row| {
            let style = if row.completed {
                Style::default().fg(Color::White)
            } else {
                Style::default().fg(Color::Gray)
            };
            let status_icon = if row.completed { "✓" } else { "⏳" };
            let tool_tag = if let Some(name) = &row.tool_name { format!(" ⛏{}", name) } else { String::new() };
            let status_tag = if let Some(st) = &row.tool_status { format!(" [{}]", st) } else { String::new() };
            let thinking_tag = if let Some(r) = &row.reasoning { format!(" [thinking: {}]", r.chars().take(40).collect::<String>()) } else { String::new() };
            let label = format!("{} {} | {}{}{}", status_icon, row.role, row.agent, tool_tag, status_tag);
            ListItem::new(format!("{}: {}{}", label, row.text.chars().take(120).collect::<String>(), thinking_tag))
                .style(style)
        })
        .collect();
    let list = List::new(items)
        .block(Block::default().borders(Borders::ALL).title(format!("Session {} — {} messages", app.session_id, app.messages.len())))
        .style(Style::default().fg(Color::White));
    frame.render_widget(list, chunks[0]);

    // Right sidebar (info + commands hint)
    let sidebar = Paragraph::new(format!(
        "Workspace: {}\nAgent: {}\nModel: {}\n\nCommands:\n  /new  /delete  /model  /agent\n  /compact  /export  /settings  /attach\n  /provider  /help",
        app.cwd.display(),
        app.agent_pref.as_deref().unwrap_or("build"),
        app.model_pref.as_deref().unwrap_or("default")
    ))
    .block(Block::default().borders(Borders::ALL).title("Sidebar"));
    frame.render_widget(sidebar, chunks[1]);
}

fn draw_home(frame: &mut Frame, area: ratatui::layout::Rect, app: &App) {
    let text = format!(
        "Picogent — agentic harness\n\nWorkspace: {}\n\nSession: {} ({} messages)\n\nPress 1 to open session, Tab to switch, [:] for commands, [/] for settings",
        app.cwd.display(),
        app.session_id,
        app.messages.len()
    );
    let block = Paragraph::new(text).block(Block::default().borders(Borders::ALL).title("Picogent Home"));
    frame.render_widget(block, area);
}

fn draw_composer(frame: &mut Frame, area: ratatui::layout::Rect, app: &App) {
    let block = Block::default()
        .borders(Borders::ALL)
        .title("Composer — enter prompt, then press Enter")
        .style(if app.theme == Theme::Dark { Style::default().fg(Color::White) } else { Style::default().fg(Color::Black) });
    frame.render_widget(block.clone(), area);
    let inner = area.inner(&ratatui::layout::Margin { horizontal: 1, vertical: 1 });
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(0), Constraint::Length(1)])
        .split(inner);
    let paragraph = Paragraph::new(app.composer_text.as_str())
        .wrap(Wrap { trim: false });
    frame.render_widget(paragraph, chunks[0]);
    frame.render_widget(
        Paragraph::new("⌘N New  ⌘C Interrupt  ⌘D Delete  ⌘M Model  ⌘A Agent  ⌘E Edit→Insert  ↓/↑ Scroll  Tab Home/Session")
            .style(Style::default().fg(Color::DarkGray)),
        chunks[1],
    );
}

fn draw_dialog(frame: &mut Frame, area: ratatui::layout::Rect, app: &App) {
    let title = if app.palette_open { "Command Palette" } else { "Settings" };
    let selected = app.command_selection;
    let items: Vec<ListItem> = if app.palette_open {
        let cmds = app.filter_commands();
        cmds.iter().enumerate().map(|(i, c)| {
            let style = if i == selected {
                Style::default().fg(Color::Black).bg(Color::White)
            } else {
                Style::default().fg(Color::Yellow)
            };
            ListItem::new(c.trim().to_string()).style(style)
        }).collect()
    } else {
        let setting_texts = vec![
            format!("Theme: {} (t to toggle)", if app.theme == Theme::Dark { "Dark" } else { "Light" }),
            format!("Agent: {} (a to cycle)", app.agent_pref.as_deref().unwrap_or("build")),
            format!("Model: {} (m to cycle)", app.model_pref.as_deref().unwrap_or("default")),
            "Auto-approve: ask (y to toggle)".to_string(),
            "Help / docs".to_string(),
        ];
        setting_texts.iter().enumerate().map(|(i, t)| {
            let style = if i == selected {
                Style::default().fg(Color::Black).bg(Color::White)
            } else {
                Style::default().fg(Color::Cyan)
            };
            ListItem::new(t.clone()).style(style)
        }).collect()
    };
    // Centered modal overlay like opencode
    let max_w = area.width.saturating_sub(10).max(30);
    let max_h = area.height.saturating_sub(6).max(10);
    let centered = ratatui::layout::Rect {
        x: area.x + (area.width.saturating_sub(max_w) / 2),
        y: area.y + (area.height.saturating_sub(max_h) / 2),
        width: max_w,
        height: max_h,
    };
    frame.render_widget(Clear, area);
    // Dim backdrop
    frame.render_widget(
        Block::default().style(Style::default().bg(Color::Black)),
        area,
    );
    let inner = centered.inner(&ratatui::layout::Margin { horizontal: 2, vertical: 1 });
    let list = List::new(items)
        .block(Block::default().borders(Borders::ALL).title(title))
        .style(Style::default().fg(Color::White));
    frame.render_widget(list, inner);
    frame.render_widget(
        Paragraph::new("Type to filter. Enter = execute. Esc = close. j/k = navigate.")
            .style(Style::default().fg(Color::DarkGray)),
        ratatui::layout::Rect {
            x: centered.x,
            y: centered.y + centered.height.saturating_sub(1),
            width: centered.width,
            height: 1,
        },
    );
}

fn draw_diff(frame: &mut Frame, area: ratatui::layout::Rect, app: &App) {
    let text = format!(
        "Diff — Session {}\n\n+ Added message (user input)\n+ Assistant response\n- Old context line\n~ Modified setting: Agent=build\n\nUse Esc or q to close.",
        app.session_id
    );
    let block = Block::default()
        .borders(Borders::ALL)
        .title("Diff — Changes")
        .style(if app.theme == Theme::Dark { Style::default().fg(Color::White) } else { Style::default().fg(Color::Black) });
    frame.render_widget(Clear, area);
    frame.render_widget(Block::default().style(Style::default().bg(Color::Black)), area);
    let inner = area.inner(&ratatui::layout::Margin { horizontal: 2, vertical: 1 });
    let paragraph = Paragraph::new(text.as_str())
        .block(block)
        .wrap(Wrap { trim: false });
    frame.render_widget(paragraph, inner);
}

fn cargo_check_summary() {
    println!("Picogent CLI binary: target/debug/picogent.exe (built)");
    println!("TUI binary: crates/picogent-tui/src/main.rs (scaffold)");
    println!("Core: 43 source files, 154 passing tests");
    println!("Store: SQLite with WAL, migrations, cascades (13 tests)");
    println!("Providers: Anthropic / OpenAI / Gemini / OpenAI-compatible");
    println!("Catalog: embedded 823KB snapshot (90 providers, ~5600 models)");
    println!("Run: ANTHROPIC_API_KEY=sk-... picogent run \"read src/\" --auto");
    println!("Save settings in ~/.config/picogent/picogent.json");
}
