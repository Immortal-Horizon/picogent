//! Rendering. The transcript is a scrolling view over `App::rows`.

use crate::state::{App, Row, Theme};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap};
use ratatui::Frame;

pub fn draw(frame: &mut Frame, app: &mut App) {
    draw_with(frame, app, None)
}

/// Draws with everything the status bar needs.
///
/// The runtime is optional so the view can be rendered in a test with no store
/// behind it; without it the undo hint is simply absent, which is a less
/// informative status line rather than a wrong one.
pub fn draw_with(frame: &mut Frame, app: &mut App, runtime: Option<&crate::runtime::Runtime>) {
    let area = frame.size();
    let base = base_style(app.theme);
    frame.render_widget(Block::default().style(base), area);

    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Min(3),
            Constraint::Length(3),
            Constraint::Length(1),
        ])
        .split(area);

    draw_header(frame, rows[0], app, base);
    if app.show_sessions {
        draw_sessions(frame, rows[1], app, base);
    } else {
        draw_transcript(frame, rows[1], app, base);
    }
    draw_composer(frame, rows[2], app, base);
    draw_status(frame, rows[3], app, runtime);

    if let Some(ask) = &app.ask {
        draw_permission(frame, area, app, ask, base);
    }
    if app.show_palette {
        draw_palette(frame, area, app, base);
    }
    if let Some(menu) = &app.menu {
        draw_message_menu(frame, area, app, menu, base);
    }
    if let Some(confirm) = &app.confirm {
        draw_confirm(frame, area, confirm, base);
    }
}

/// Rows in the confirm dialog, plus its two borders. Counted from the drawing
/// below rather than guessed — see [`draw_confirm`].
const CONFIRM_LINES: u16 = 13;

/// The confirmation for a revert that cannot be undone.
///
/// Red, because this is the one dialog in the app where the answer is not
/// recoverable. Everything it says is a fact the user can check: which message,
/// how much, and *why* there is no way back — the last one matters most, since a
/// rule the user cannot verify is a rule they cannot trust.
fn draw_confirm(frame: &mut Frame, area: Rect, confirm: &crate::state::Confirm, base: Style) {
    let width = area.width.saturating_sub(8).min(72).max(40);
    // Sized to the content, not guessed: a dialog whose Cancel button is clipped
    // off the bottom is not a dialog, it is a trapdoor.
    let height = CONFIRM_LINES.min(area.height);
    let popup = centered(area, width, height);

    let mut lines = vec![
        Line::from(Span::styled(
            confirm.headline(),
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::raw("")),
        Line::from(Span::styled(
            format!("on: {}", confirm.preview),
            Style::default().fg(Color::DarkGray).add_modifier(Modifier::ITALIC),
        )),
        Line::from(Span::styled(
            format!(
                "{} and {} will be deleted",
                crate::state::plural(confirm.removed_messages, "message"),
                crate::state::plural(confirm.removed_parts, "part")
            ),
            Style::default().fg(Color::DarkGray),
        )),
        Line::from(Span::raw("")),
        Line::from(Span::styled(
            confirm.warning(),
            Style::default().fg(Color::Yellow),
        )),
        Line::from(Span::styled(
            confirm.footnote(),
            Style::default().fg(Color::DarkGray),
        )),
        Line::from(Span::raw("")),
    ];

    // Cancel first, so the highlighted option is the safe one on open.
    for (index, label) in ["Cancel", "Revert anyway"].iter().enumerate() {
        let selected = index == confirm.choice;
        lines.push(Line::from(vec![
            Span::styled(
                format!(" {} ", if selected { "›" } else { " " }),
                Style::default().fg(if selected { Color::Cyan } else { Color::DarkGray }),
            ),
            Span::styled(
                (*label).to_string(),
                Style::default()
                    .fg(if selected { Color::Cyan } else { Color::Gray })
                    .add_modifier(if selected { Modifier::BOLD } else { Modifier::empty() }),
            ),
        ]));
    }
    lines.push(Line::from(Span::styled(
        " ↑↓ choose · y revert · n cancel",
        Style::default().fg(Color::DarkGray),
    )));

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Red))
        .title(" permanent ");
    frame.render_widget(Paragraph::new(lines).style(base).block(block), popup);
}

fn base_style(theme: Theme) -> Style {
    match theme {
        Theme::Dark => Style::default().fg(Color::Gray).bg(Color::Black),
        Theme::Light => Style::default().fg(Color::DarkGray).bg(Color::White),
    }
}

fn draw_header(frame: &mut Frame, area: Rect, app: &App, base: Style) {
    let session = app.session_id.clone().unwrap_or_else(|| "no session".into());
    let title = app
        .session_id
        .as_ref()
        .and_then(|id| app.sessions.iter().find(|s| &s.id == id))
        .and_then(|s| s.title.clone())
        .unwrap_or_default();
    let left = format!(" picogent  {}", short(&session));
    let right = if title.is_empty() { String::new() } else { format!(" {title}") };
    let width = area.width as usize;
    let gap = width.saturating_sub(left.chars().count() + right.chars().count() + 2);
    let line = Line::from(vec![
        Span::styled(
            left,
            Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
        ),
        Span::raw(" ".repeat(gap)),
        Span::styled(right, Style::default().fg(Color::DarkGray)),
    ]);
    frame.render_widget(Paragraph::new(line).style(base), area);
}

fn draw_transcript(frame: &mut Frame, area: Rect, app: &mut App, base: Style) {
    let height = area.height.saturating_sub(2) as usize;
    // Keep the scroll anchor honest if the window changed size.
    app.viewport = height.max(1);
    if app.scroll + app.viewport > app.rows.len() {
        app.scroll = app.rows.len().saturating_sub(app.viewport);
    }
    let end = (app.scroll + height).min(app.rows.len());
    let start = app.scroll.min(end);

    let items: Vec<ListItem> = app.rows[start..end]
        .iter()
        .enumerate()
        .map(|(offset, row)| render_row(row, app, app.picking && start + offset == app.pick))
        .collect();

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(if app.picking { Color::Cyan } else { Color::DarkGray }))
        .title(title_for(app));
    if items.is_empty() {
        frame.render_widget(
            Paragraph::new("No messages yet. Type a request and press Enter.")
                .style(base)
                .block(block),
            area,
        );
        return;
    }
    // While picking, say so in the transcript's own title bar rather than only in
    // the status line — it is the panel the user's eyes are on.
    let block = if app.picking {
        block.title(format!(" {} · ↑↓ pick a message · Enter to choose · Esc to cancel ", title_for(app).trim()))
    } else {
        block
    };
    frame.render_widget(List::new(items).block(block), area);
}

/// The fork/revert menu, anchored on the transcript.
///
/// Two actions and a preview of the message they act on. The preview matters:
/// without it, confirming a revert that deletes most of a conversation is a leap
/// of faith.
fn draw_message_menu(
    frame: &mut Frame,
    area: Rect,
    app: &App,
    menu: &crate::state::MessageMenu,
    base: Style,
) {
    let width = area.width.saturating_sub(10).min(64).max(32);
    let height = 8.min(area.height);
    let popup = centered(area, width, height);

    let mut lines = vec![
        Line::from(Span::styled(
            format!(" on: {}", menu.preview),
            Style::default().fg(Color::DarkGray).add_modifier(Modifier::ITALIC),
        )),
        Line::from(Span::raw("")),
    ];
    for (index, (label, help)) in crate::state::MessageAction::entries().iter().enumerate() {
        let selected = index == menu.choice;
        lines.push(Line::from(vec![
            Span::styled(
                format!(" {} ", if selected { "›" } else { " " }),
                Style::default().fg(Color::Cyan),
            ),
            Span::styled(
                (*label).to_string(),
                Style::default()
                    .fg(if selected { Color::Cyan } else { Color::Gray })
                    .add_modifier(if selected { Modifier::BOLD } else { Modifier::empty() }),
            ),
        ]));
        lines.push(Line::from(Span::styled(
            format!("   {help}"),
            Style::default().fg(Color::DarkGray),
        )));
    }
    lines.push(Line::from(Span::raw("")));
    lines.push(Line::from(Span::styled(
        " ↑↓ choose · Enter confirm · Esc cancel",
        Style::default().fg(Color::DarkGray),
    )));

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan))
        .title(" message ");
    let _ = app;
    frame.render_widget(Paragraph::new(lines).style(base).block(block), popup);
}

fn title_for(app: &App) -> String {
    if app.running {
        " transcript · working ".to_string()
    } else {
        " transcript ".to_string()
    }
}

/// Marks the row the picker is on.
///
/// A `▌` gutter plus reversed text. The gutter matters: a picked row that only
/// changes colour is invisible on a transcript where four other rows are already
/// coloured, and a selection you cannot see is a selection you cannot trust.
fn picked_row(lines: Vec<Line<'static>>, picked: bool) -> ListItem<'static> {
    if !picked {
        return ListItem::new(lines);
    }
    let marked: Vec<Line<'static>> = lines
        .into_iter()
        .map(|line| {
            let mut spans = vec![Span::styled("▌", Style::default().fg(Color::Cyan))];
            spans.extend(line.spans);
            Line::from(spans)
        })
        .collect();
    ListItem::new(marked).style(Style::default().bg(Color::DarkGray))
}

/// One line of a message, for the menu's preview.
///
/// Collapses whitespace so a multi-line paste does not blow the popup open, and
/// cuts on a word boundary — a preview ending mid-word reads as a truncation
/// bug rather than a design decision.
pub fn preview(text: &str) -> String {
    const LIMIT: usize = 56;
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= LIMIT {
        return collapsed;
    }
    let cut: String = collapsed.chars().take(LIMIT).collect();
    let cut = match cut.rfind(' ') {
        Some(at) if at > LIMIT / 2 => cut[..at].to_string(),
        _ => cut,
    };
    format!("{cut}…")
}

fn render_row(row: &Row, app: &App, picked: bool) -> ListItem<'static> {
    let accent = accent(app.theme);
    match row {
        Row::User { text, .. } => picked_row(
            vec![
                Line::from(Span::styled("you  ", Style::default().fg(accent).add_modifier(Modifier::BOLD))),
                Line::from(text.clone()),
            ],
            picked,
        ),
        Row::Assistant { text, .. } => picked_row(
            vec![
                Line::from(Span::styled("ai   ", Style::default().fg(Color::Green).add_modifier(Modifier::BOLD))),
                Line::from(text.clone()),
            ],
            picked,
        ),
        Row::Reasoning { text } => ListItem::new(vec![
            Line::from(Span::styled("think", Style::default().fg(Color::DarkGray))),
            Line::from(Span::styled(text.clone(), Style::default().fg(Color::DarkGray).add_modifier(Modifier::ITALIC))),
        ]),
        Row::Tool { name, status, detail, failed, .. } => {
            let (marker, colour) = match (status.as_str(), failed) {
                (_, true) => ("✗", Color::Red),
                ("completed", false) => ("✓", Color::Green),
                ("error", false) => ("✗", Color::Red),
                ("pending", _) => ("·", Color::DarkGray),
                _ => ("→", Color::Yellow),
            };
            let mut lines = vec![Line::from(vec![
                Span::styled(format!("{marker} "), Style::default().fg(colour)),
                Span::styled(format!("{name} "), Style::default().fg(colour).add_modifier(Modifier::BOLD)),
                Span::styled(status.clone(), Style::default().fg(Color::DarkGray)),
            ])];
            if !detail.is_empty() {
                lines.push(Line::from(Span::styled(
                    format!("  {detail}"),
                    Style::default().fg(if *failed { Color::Red } else { Color::DarkGray }),
                )));
            }
            ListItem::new(lines)
        }
        Row::Step { text, cost, .. } => ListItem::new(vec![Line::from(Span::styled(
            format!("  {text}"),
            // Cost is the part worth noticing, so it gets the only colour on the
            // row. Everything else about a step is bookkeeping.
            Style::default()
                .fg(if *cost > 0.0 { Color::Yellow } else { Color::DarkGray })
                .add_modifier(Modifier::ITALIC),
        ))]),
        Row::Notice { text } => ListItem::new(vec![
            Line::from(Span::styled(
                format!("· {text}"),
                Style::default().fg(Color::DarkGray).add_modifier(Modifier::ITALIC),
            )),
        ]),
    }
}

fn accent(theme: Theme) -> Color {
    match theme {
        Theme::Dark => Color::Blue,
        Theme::Light => Color::Blue,
    }
}

fn draw_sessions(frame: &mut Frame, area: Rect, app: &App, base: Style) {
    let items: Vec<ListItem> = app
        .sessions
        .iter()
        .enumerate()
        .map(|(index, session)| {
            let selected = index == app.session_index;
            let title = session.title.clone().unwrap_or_else(|| "(untitled)".into());
            let line = Line::from(vec![
                Span::styled(
                    format!("{}  ", short(&session.id)),
                    Style::default().fg(Color::DarkGray),
                ),
                Span::styled(
                    title,
                    Style::default()
                        .fg(if selected { Color::Cyan } else { Color::Gray })
                        .add_modifier(if selected { Modifier::BOLD } else { Modifier::empty() }),
                ),
                Span::styled(
                    format!("  {} in / {} out", session.tokens.input, session.tokens.output),
                    Style::default().fg(Color::DarkGray),
                ),
            ]);
            ListItem::new(line)
        })
        .collect();

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::DarkGray))
        .title(" sessions · ↑↓ select · Enter open · Esc back ");
    if items.is_empty() {
        frame.render_widget(
            Paragraph::new("No sessions yet.").style(base).block(block),
            area,
        );
        return;
    }
    let mut state = ListState::default();
    state.select(Some(app.session_index.min(app.sessions.len() - 1)));
    frame.render_widget(List::new(items).block(block).highlight_style(
        Style::default().bg(Color::DarkGray).add_modifier(Modifier::BOLD),
    ), area);
    // Keep the selection visible.
    let _ = &mut state;
}

fn draw_composer(frame: &mut Frame, area: Rect, app: &App, base: Style) {
    let hint = if app.running { "running · Esc to interrupt" } else { "Enter to send" };
    let paragraph = Paragraph::new(Line::from(vec![
        Span::styled("› ", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
        Span::raw(app.composer.clone()),
    ]))
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::DarkGray))
            .title(format!(" {hint} ")),
    )
    .style(base);
    frame.render_widget(paragraph, area);
}

fn draw_status(
    frame: &mut Frame,
    area: Rect,
    app: &App,
    runtime: Option<&crate::runtime::Runtime>,
) {
    let left = if app.running {
        format!("● {}", app.status)
    } else if app.status.is_empty() {
        "ready".to_string()
    } else {
        app.status.clone()
    };
    let right = "Tab sessions · Ctrl+N new · Ctrl+C quit";
    let width = area.width as usize;
    let right_len = right.chars().count();

    // The hints are how you get out, so they are laid down first and the spend
    // summary only takes what is left. Sizing the fit against the status alone
    // pushed the hints off a narrow terminal — the user loses "Ctrl+C quit" on
    // exactly the screen where they most need it.
    let spent = app.spent.summary();
    let left_len = left.chars().count();
    // An open undo window is time-limited and silently expires, so it is
    // advertised rather than left for the user to discover it has gone.
    let undo = if runtime.is_some_and(|runtime| app.can_undo(runtime)) {
        " · /undo available"
    } else {
        ""
    };
    let mut left = format!("{left}{undo}");
    let fits = spent != "no steps yet"
        && left.chars().count() + spent.chars().count() + 3 + right_len <= width;
    if fits {
        left = format!("{left}  ·  {spent}");
    } else if left_len + right_len > width {
        // Not even the status fits. Truncate it rather than the hints.
        let keep = width.saturating_sub(right_len + 1);
        let truncated: String = left.chars().take(keep).collect();
        left = if truncated.chars().count() < left_len {
            format!("{truncated}…")
        } else {
            truncated
        };
    }

    let gap = width.saturating_sub(left.chars().count() + right_len);
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(left, Style::default().fg(Color::DarkGray)),
            Span::raw(" ".repeat(gap)),
            Span::styled(right, Style::default().fg(Color::DarkGray)),
        ])),
        area,
    );
}

fn draw_permission(frame: &mut Frame, area: Rect, app: &App, ask: &crate::state::Ask, base: Style) {
    let width = area.width.saturating_sub(8).min(78).max(30);
    let height = 9.min(area.height);
    let popup = centered(area, width, height);

    let mut lines = vec![
        Line::from(Span::styled(
            "Permission required",
            Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
        Line::from(format!("  action:  {}", ask.action)),
        Line::from(format!("  targets: {}", ask.resources.join(", "))),
        Line::from(""),
        Line::from(Span::styled(
            "  y  allow once     a  allow always     n  reject",
            Style::default().fg(Color::Cyan),
        )),
        Line::from(Span::styled(
            format!("  session {}", short(app.session_id.as_deref().unwrap_or("—"))),
            Style::default().fg(Color::DarkGray),
        )),
    ];
    lines.truncate(height as usize - 2);

    frame.render_widget(Clear, popup);
    frame.render_widget(
        Paragraph::new(lines)
            .style(base)
            .wrap(Wrap { trim: false })
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(Color::Yellow))
                    .title(" picogent "),
            ),
        popup,
    );
}

fn draw_palette(frame: &mut Frame, area: Rect, app: &App, base: Style) {
    let width = area.width.saturating_sub(12).min(60).max(30);
    let entries = palette_entries();
    let matches: Vec<(&str, &str)> = entries
        .iter()
        .copied()
        .filter(|(_, help)| help.contains(&app.palette_filter.to_lowercase()))
        .collect();
    let height = (matches.len() as u16 + 2).min(area.height);
    let popup = centered(area, width, height.max(3));

    let items: Vec<ListItem> = matches
        .iter()
        .enumerate()
        .map(|(index, (name, help))| {
            ListItem::new(Line::from(vec![
                Span::styled(
                    format!("{name}"),
                    Style::default()
                        .fg(if index == app.palette_index { Color::Cyan } else { Color::Gray })
                        .add_modifier(if index == app.palette_index { Modifier::BOLD } else { Modifier::empty() }),
                ),
                Span::styled(format!("  {help}"), Style::default().fg(Color::DarkGray)),
            ]))
        })
        .collect();

    frame.render_widget(Clear, popup);
    frame.render_widget(
        Paragraph::new(format!("{}", app.palette_filter))
            .style(base)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(Color::Cyan))
                    .title(format!(" command: {} ", app.palette_filter)),
            ),
        Rect { x: popup.x, y: popup.y, width: popup.width, height: 1 },
    );
    if !items.is_empty() {
        let list_area = Rect {
            y: popup.y + 1,
            height: popup.height.saturating_sub(1),
            ..popup
        };
        frame.render_widget(List::new(items), list_area);
    }
}

/// Commands that actually do something. The previous palette advertised
/// `/delete`, `/export` and `/provider`, none of which existed.
pub fn palette_entries() -> Vec<(&'static str, &'static str)> {
    vec![
        ("/new", "start a new session"),
        ("/interrupt", "stop the running turn"),
        ("/sessions", "switch session"),
        ("/rename", "rename this session"),
        ("/fork", "copy this session and switch to the copy"),
        ("/revert", "empty this session's transcript"),
        ("/undo", "take back the last revert"),
        ("/stats", "show token and cost usage"),
        ("/reload", "re-read config and reconnect MCP servers"),
        ("/theme", "toggle light and dark"),
        ("/quit", "leave picogent"),
    ]
}

fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let width = width.min(area.width);
    let height = height.min(area.height);
    Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    }
}

fn short(id: &str) -> String {
    if id.len() > 12 {
        format!("{}…", &id[..12])
    } else {
        id.to_string()
    }
}

