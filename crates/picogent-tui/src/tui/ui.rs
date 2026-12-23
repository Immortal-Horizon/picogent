//! Rendering. The transcript is a scrolling view over `App::rows`.

use crate::tui::layout::{Bands, footer, overlay_area, sized_popup};
use crate::tui::motion;
use crate::tui::palette::Palette;
use crate::tui::state::{App, ModeKind, Row};
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Borders, Clear, List, ListItem, ListState, Padding, Paragraph, Wrap,
};
use std::fmt::Write;

pub fn draw(frame: &mut Frame, app: &mut App) {
    draw_with(frame, app, None)
}

/// Draws with everything the status bar needs.
///
/// The runtime is optional so the view can be rendered in a test with no store
/// behind it; without it the undo hint is simply absent, which is a less
/// informative status line rather than a wrong one.
pub fn draw_with(frame: &mut Frame, app: &mut App, runtime: Option<&crate::runtime::UiRuntime>) {
    let area = frame.size();
    let palette = Palette::of(app.theme);
    frame.render_widget(Block::default().style(palette.base()), area);

    // Every rectangle on this frame comes from here. It used to be one
    // `rows[0..4]` split inline, with the *meaning* of each row living at the
    // call site — so nothing stopped a caller drawing the transcript into the
    // status band, and the widths of five dialogs were five separate guesses.
    let bands = Bands::with_composer(area, app.composer_height(area.width));

    draw_header(frame, bands.header, app, &palette);
    let panel_mode = matches!(
        app.mode(),
        ModeKind::Sessions
            | ModeKind::Jobs
            | ModeKind::Skills
            | ModeKind::Files
            | ModeKind::Plan
            | ModeKind::Checkpoints
    );
    let split_panel = panel_mode && bands.body.width >= 90;
    let split_inspector =
        app.inspector_open && app.mode().types_into_composer() && bands.body.width >= 90;
    if split_panel || split_inspector {
        let panel_width = if split_panel { 38 } else { 32 };
        let columns = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Min(48), Constraint::Length(panel_width)])
            .split(bands.body);
        draw_transcript(frame, columns[0], app, &palette);
        if split_panel {
            draw_navigation_panel(frame, columns[1], app, &palette);
        } else {
            draw_inspector(frame, columns[1], app, &palette, false);
        }
    } else {
        draw_transcript(frame, bands.body, app, &palette);
        if panel_mode {
            let panel = sized_popup(bands.body, bands.body.height.saturating_sub(2), 8, 30);
            frame.render_widget(Clear, panel);
            draw_navigation_panel(frame, panel, app, &palette);
        } else if app.inspector_open && app.mode().types_into_composer() {
            let panel = sized_popup(bands.body, bands.body.height.saturating_sub(2), 4, 30);
            draw_inspector(frame, panel, app, &palette, true);
        }
    }
    draw_composer(frame, bands.composer, app, runtime, &palette);
    draw_status(frame, bands.status, app, runtime, &palette);

    // Modes that replace the shared work surface are drawn last. Sessions, jobs,
    // and skills are handled above as navigation panels, leaving the transcript
    // visible beside them.
    let whole = overlay_area(&bands, app.mode().is_full_screen());
    match app.mode() {
        ModeKind::Jobs
        | ModeKind::Skills
        | ModeKind::Sessions
        | ModeKind::Files
        | ModeKind::Plan
        | ModeKind::Checkpoints => {}
        // Full screen, and `Clear`ed inside: a half-covered transcript behind a
        // log invites the reader to think the log ends where the panel does.
        ModeKind::Output => draw_output(frame, whole, app, &palette),
        ModeKind::Diff => draw_diff(frame, whole, app, &palette),
        ModeKind::Review => draw_review(frame, whole, app, &palette),
        ModeKind::Palette => draw_command_palette(frame, whole, app, &palette),
        ModeKind::Settings => draw_settings(frame, whole, app, runtime, &palette),
        ModeKind::Prompts => draw_prompts(frame, whole, app, &palette),
        ModeKind::ProviderSetup => draw_provider_setup(frame, whole, app, runtime, &palette),
        ModeKind::ConfigRecovery => draw_config_recovery(frame, whole, app, &palette),
        ModeKind::Menu => {
            if let Some(menu) = app.menu() {
                draw_message_menu(frame, whole, app, menu, &palette);
            }
        }
        ModeKind::Confirm => {
            if let Some(confirm) = app.confirm() {
                draw_confirm(frame, whole, confirm, &palette);
            }
        }
        ModeKind::Transcript | ModeKind::Picking => {}
    }

    // Above every mode, in this order. These are the only two things that can be
    // open at once, and they are what the turn waits *for*: an overlay over either
    // is a hang with no cause on screen. The question is on top because the key
    // handler reads it first: a question is the model asking, a permission is a
    // decision already asked for, so answering the permission strands the question.
    if let Some(ask) = &app.ask {
        draw_permission(frame, area, app, ask, &palette);
    }
    if let Some(question) = &app.question {
        draw_question(frame, area, question, &palette);
    }
}

/// The form for a question the model asked.
///
/// Laid out to make one thing obvious: what was asked, and what the model
/// suggested. The recommendation stays marked, because the model was asked to
/// put its own preference first and a list that hides which one that was throws
/// away the reason the ordering mattered.
///
/// The free-text field is always shown, even when there are options. Options are
/// suggestions — the tool description says so, and a form that only offers them
/// would make the model's narrowing look like a decision the user already made.
fn draw_question(
    frame: &mut Frame,
    area: Rect,
    form: &crate::tui::state::QuestionForm,
    palette: &Palette,
) {
    let Some(field) = form.questions.get(form.current) else { return };
    // Measured from what is about to be drawn rather than guessed. A fixed
    // height here was a clipping bug waiting for the next field to be added,
    // and `CONFIRM_LINES` already showed that lesson twice.
    let height = (3 + field.options.len() + 6).min(area.height as usize) as u16;
    let popup = sized_popup(area, height, 6, 24);

    let mut lines = Vec::new();
    if form.questions.len() > 1 {
        lines.push(Line::from(Span::styled(
            format!("question {} of {}", form.current + 1, form.questions.len()),
            Style::default().fg(palette.muted),
        )));
    }
    if let Some(header) = &field.header {
        lines.push(Line::from(Span::styled(
            header.clone(),
            Style::default().fg(palette.accent).add_modifier(Modifier::BOLD),
        )));
    }
    lines.push(Line::from(Span::styled(
        field.question.clone(),
        Style::default().add_modifier(Modifier::BOLD),
    )));
    lines.push(Line::from(""));

    for (index, option) in field.options.iter().enumerate() {
        let selected = index == form.choice;
        let ticked = field.picked.contains(&index);
        let marker = if field.multiple {
            if ticked { "[x]" } else { "[ ]" }
        } else if selected {
            "\u{203A}"
        } else {
            " "
        };
        lines.push(Line::from(vec![
            Span::styled(
                format!(" {marker} "),
                Style::default().fg(if selected || ticked {
                    palette.accent
                } else {
                    palette.muted
                }),
            ),
            Span::styled(
                option.clone(),
                Style::default()
                    .fg(if selected { palette.accent } else { palette.text })
                    .add_modifier(if selected { Modifier::BOLD } else { Modifier::empty() }),
            ),
        ]));
    }

    if !field.options.is_empty() {
        lines.push(Line::from(""));
    }
    // The text field carries a cursor only while it is the one receiving keys.
    // Two fields on one form with no focus indicator is a form you type an
    // answer into and then wonder why nothing happened.
    let caret = if form.typing { "\u{258F}" } else { " " };
    let field_style = if form.typing {
        Style::default().fg(palette.text)
    } else {
        Style::default().fg(palette.muted)
    };
    lines.push(Line::from(Span::styled(format!(" {caret} {}", form.typed), field_style)));
    lines.push(Line::from(Span::styled(
        if form.typing {
            "   typing - Tab to pick from the list"
        } else {
            "   picking - Tab to type instead"
        },
        Style::default().fg(palette.muted),
    )));
    lines.push(Line::from(Span::styled(
        " Enter answer · ↑↓ choose · Tab type · Esc dismiss",
        Style::default().fg(palette.muted),
    )));

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(palette.accent))
        .title(" the model asked ");
    frame.render_widget(Clear, popup);
    frame.render_widget(Paragraph::new(lines).style(palette.base()).block(block), popup);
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
fn draw_confirm(
    frame: &mut Frame,
    area: Rect,
    confirm: &crate::tui::state::Confirm,
    palette: &Palette,
) {
    // Sized to the content, not guessed: a dialog whose Cancel button is clipped
    // off the bottom is not a dialog, it is a trapdoor.
    let popup = sized_popup(area, CONFIRM_LINES, 8, 40);

    let mut lines = vec![
        Line::from(Span::styled(
            confirm.headline(),
            Style::default().fg(palette.danger).add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::raw("")),
        Line::from(Span::styled(
            format!("on: {}", confirm.preview),
            Style::default().fg(palette.muted).add_modifier(Modifier::ITALIC),
        )),
        Line::from(Span::styled(
            match &confirm.kind {
                crate::tui::state::ConfirmKind::RevertFrom { .. } => format!(
                    "{} and {} will be removed",
                    crate::tui::state::plural(confirm.removed_messages, "message"),
                    crate::tui::state::plural(confirm.removed_parts, "part")
                ),
                crate::tui::state::ConfirmKind::DeleteSession { .. } => {
                    "The session and its transcript will be deleted".to_owned()
                }
                crate::tui::state::ConfirmKind::RestoreReviewChanges { changes, .. } => {
                    format!("{} workspace file(s) will be restored", changes.len())
                }
                _ => "No transcript messages will be changed".to_owned(),
            },
            Style::default().fg(palette.muted),
        )),
        Line::from(Span::raw("")),
        Line::from(Span::styled(confirm.warning(), Style::default().fg(palette.warn))),
        Line::from(Span::styled(confirm.footnote(), Style::default().fg(palette.muted))),
        Line::from(Span::raw("")),
    ];

    // Cancel first, so the highlighted option is the safe one on open.
    for (index, label) in ["Cancel", "Revert anyway"].iter().enumerate() {
        let selected = index == confirm.choice;
        lines.push(Line::from(vec![
            Span::styled(
                format!(" {} ", if selected { "›" } else { " " }),
                Style::default().fg(if selected { palette.accent } else { palette.muted }),
            ),
            Span::styled(
                (*label).to_string(),
                Style::default()
                    .fg(if selected { palette.accent } else { palette.text })
                    .add_modifier(if selected { Modifier::BOLD } else { Modifier::empty() }),
            ),
        ]));
    }
    lines.push(Line::from(Span::styled(
        " ↑↓ choose · y revert · n cancel",
        Style::default().fg(palette.muted),
    )));

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(palette.danger))
        .title_style(Style::default().fg(palette.danger))
        .title(" permanent ");
    frame.render_widget(Paragraph::new(lines).style(palette.base()).block(block), popup);
}

/// The top line: the program name, and the sessions you could be in.
///
/// One session gets the plain header it always had. A tab bar of one is chrome
/// with nothing to do, and the title already says where you are.
fn draw_header(frame: &mut Frame, area: Rect, app: &App, palette: &Palette) {
    const BRAND: &str = " picogent ";
    let brand = Span::styled(
        BRAND.to_string(),
        Style::default().fg(palette.accent).add_modifier(Modifier::BOLD),
    );

    if app.sessions.len() < 2 {
        let session = app.session_id.clone().unwrap_or_else(|| "no session".into());
        let title = app
            .session_id
            .as_ref()
            .and_then(|id| app.sessions.iter().find(|s| &s.id == id))
            .and_then(|s| s.title.clone())
            .unwrap_or_default();
        let left = format!("{BRAND} {}", short(&session));
        let right = if title.is_empty() { String::new() } else { format!(" {title}") };
        let width = area.width as usize;
        let gap = width.saturating_sub(left.chars().count() + right.chars().count() + 2);
        let line = Line::from(vec![
            Span::styled(left, Style::default().fg(palette.accent).add_modifier(Modifier::BOLD)),
            Span::raw(" ".repeat(gap)),
            Span::styled(right, Style::default().fg(palette.muted)),
        ]);
        frame.render_widget(Paragraph::new(line).style(palette.base()), Rect { height: 1, ..area });
        draw_session_context(frame, area, app, palette);
        return;
    }

    // The strip exists for one reason: the event filter drops everything for a
    // session you are not in, so a turn you left running is otherwise invisible.
    // There is no way to know you left one.
    let width = area.width as usize;
    let mut spans = vec![brand];
    let mut used = BRAND.chars().count();

    let current = app.session_id.as_deref().and_then(|id| app.sessions.iter().find(|s| s.id == id));

    // The open session goes first and in full. It is the one you have to be able
    // to read at any width; the others are context, and context is what gets
    // truncated when the terminal is narrow.
    if let Some(session) = current {
        let cell = tab_cell(session, app);
        let take = (width.saturating_sub(used)).min(cell.chars().count());
        if take >= 2 {
            used += push_tab(&mut spans, &truncate(&cell, take), true, palette);
        }
    }

    let mut hidden = 0usize;
    // Room for the "+N more" is reserved *before* the tabs are laid out, so a
    // terminal too narrow for both drops the notice rather than a tab. It is
    // nine columns at its widest; eleven leaves room for the number to grow.
    const MORE: usize = 11;
    let room = width.saturating_sub(MORE);
    for session in &app.sessions {
        if current.is_some_and(|open| open.id == session.id) {
            continue;
        }
        let cell = tab_cell(session, app);
        if used + cell.chars().count() < room {
            used += push_tab(&mut spans, &cell, false, palette) + 1;
        } else {
            hidden += 1;
        }
    }

    if hidden > 0 {
        spans.push(Span::styled(format!("+{hidden} more "), Style::default().fg(palette.border)));
    }
    frame.render_widget(
        Paragraph::new(Line::from(spans)).style(palette.base()),
        Rect { height: 1, ..area },
    );
    draw_session_context(frame, area, app, palette);
}

fn draw_session_context(frame: &mut Frame, area: Rect, app: &App, palette: &Palette) {
    if area.height < 2 {
        return;
    }
    let session = app
        .session_id
        .as_deref()
        .and_then(|id| app.sessions.iter().find(|session| session.id == id));
    let agent = session.and_then(|session| session.agent_id.as_deref()).unwrap_or("default agent");
    let model = session.and_then(|session| session.model_ref.as_deref()).unwrap_or("default model");
    let state = if app.running() { "working" } else { "ready" };
    let details = truncate(&format!(" {agent} · {model} · {state}"), area.width as usize);
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(details, Style::default().fg(palette.muted))))
            .style(palette.base()),
        Rect { y: area.y + 1, height: 1, ..area },
    );
}

fn draw_inspector(frame: &mut Frame, area: Rect, app: &App, palette: &Palette, overlay: bool) {
    let borders = if overlay { Borders::ALL } else { Borders::LEFT };
    let block = Block::default()
        .borders(borders)
        .border_style(Style::default().fg(palette.border))
        .title_style(Style::default().fg(palette.muted))
        .title(" activity ");
    let inner = block.inner(area);
    if overlay {
        frame.render_widget(Clear, area);
    }
    frame.render_widget(block, area);

    let mut lines = Vec::new();
    lines.push(Line::from(Span::styled(
        if app.running() { "Turn · working" } else { "Turn · ready" },
        Style::default()
            .fg(if app.running() { palette.warn } else { palette.ok })
            .add_modifier(Modifier::BOLD),
    )));
    if app.running() {
        let elapsed = app.running_for(std::time::Instant::now());
        lines.push(Line::from(Span::styled(
            format!("  {} elapsed", elapsed_text(elapsed)),
            Style::default().fg(palette.muted),
        )));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "Current operation",
        Style::default().add_modifier(Modifier::BOLD),
    )));
    let active_tool = app.rows.iter().rev().find_map(|row| {
        if let Row::Tool { name, status, detail, .. } = row {
            (status == "running").then_some((name, detail))
        } else {
            None
        }
    });
    if let Some((name, detail)) = active_tool {
        lines.push(Line::from(Span::styled(
            format!("  {}", truncate(name, inner.width.saturating_sub(3) as usize)),
            Style::default().fg(palette.warn),
        )));
        if !detail.is_empty() {
            lines.push(Line::from(Span::styled(
                format!("  {}", truncate(detail, inner.width.saturating_sub(3) as usize)),
                Style::default().fg(palette.muted),
            )));
        }
    } else {
        lines.push(Line::from(Span::styled(
            if app.running() { "  Waiting for next action" } else { "  Idle" },
            Style::default().fg(palette.muted),
        )));
    }

    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "Recent activity",
        Style::default().add_modifier(Modifier::BOLD),
    )));
    let recent_tools: Vec<_> = app
        .rows
        .iter()
        .rev()
        .filter_map(|row| {
            if let Row::Tool { name, status, failed, .. } = row {
                Some((name, status, failed))
            } else {
                None
            }
        })
        .take(5)
        .collect();
    if recent_tools.is_empty() {
        lines.push(Line::from(Span::styled(
            "  No tool calls yet",
            Style::default().fg(palette.muted),
        )));
    } else {
        for (name, status, failed) in recent_tools.iter().rev() {
            let color = if **failed {
                palette.danger
            } else if status.as_str() == "completed" {
                palette.ok
            } else {
                palette.warn
            };
            lines.push(Line::from(vec![
                Span::styled(
                    if **failed {
                        "× "
                    } else if status.as_str() == "completed" {
                        "✓ "
                    } else {
                        "· "
                    },
                    Style::default().fg(color),
                ),
                Span::styled(
                    truncate(name, inner.width.saturating_sub(4) as usize),
                    Style::default().fg(palette.text),
                ),
            ]));
        }
    }

    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "Changed files",
        Style::default().add_modifier(Modifier::BOLD),
    )));
    let mut files = Vec::new();
    for row in app.rows.iter().rev() {
        if let Row::Tool { diff_path: Some(path), .. } = row {
            if !files.iter().any(|existing: &String| existing == path) {
                files.push(path.clone());
            }
            if files.len() == 4 {
                break;
            }
        }
    }
    if files.is_empty() {
        lines.push(Line::from(Span::styled("  No edits yet", Style::default().fg(palette.muted))));
    } else {
        for path in files.iter().rev() {
            lines.push(Line::from(Span::styled(
                format!("  {}", truncate(path, inner.width.saturating_sub(3) as usize)),
                Style::default().fg(palette.text),
            )));
        }
    }

    if !app.jobs.is_empty() {
        lines.push(Line::from(""));
        let active = app.jobs.iter().filter(|job| job.running()).count();
        lines.push(Line::from(Span::styled(
            "Background jobs",
            Style::default().add_modifier(Modifier::BOLD),
        )));
        lines.push(Line::from(Span::styled(
            format!("  {active} running · {} total", app.jobs.len()),
            Style::default().fg(if active > 0 { palette.warn } else { palette.muted }),
        )));
    }

    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "Session usage",
        Style::default().add_modifier(Modifier::BOLD),
    )));
    for line in app.spent.summary().split(" · ") {
        lines.push(Line::from(Span::styled(
            format!("  {line}"),
            Style::default().fg(palette.muted),
        )));
    }

    let content = Paragraph::new(lines).style(palette.base()).wrap(Wrap { trim: true });
    frame.render_widget(content, inner);
}

fn elapsed_text(duration: std::time::Duration) -> String {
    let seconds = duration.as_secs();
    if seconds >= 60 {
        format!("{}m {:02}s", seconds / 60, seconds % 60)
    } else {
        format!("{seconds}s")
    }
}

/// ` title `, plus a marker when the session has a turn in flight.
///
/// The marker marks a real state — it is read from the running set, not drawn by
/// habit — and it is the only glyph in the strip, so a `●` on screen means
/// something is actually working.
fn tab_cell(session: &picogent_client::protocol::SessionSummary, app: &App) -> String {
    let name = session
        .title
        .clone()
        .filter(|t| !t.trim().is_empty())
        .unwrap_or_else(|| short(&session.id));
    if app.is_running(&session.id) { format!(" {name} ● ") } else { format!(" {name} ") }
}

/// Returns the width it used.
fn push_tab(spans: &mut Vec<Span<'static>>, cell: &str, open: bool, palette: &Palette) -> usize {
    let style = if open {
        Style::default().fg(palette.accent).add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(palette.muted)
    };
    let len = cell.chars().count();
    spans.push(Span::styled(cell.to_string(), style));
    len
}

/// Cuts to `limit` columns, ending in `…` when anything was removed.
fn truncate(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    if limit <= 1 {
        return " ".repeat(limit);
    }
    let cut: String = text.chars().take(limit - 1).collect();
    format!("{cut} ")
}

fn draw_transcript(frame: &mut Frame, area: Rect, app: &mut App, palette: &Palette) {
    let outer = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(if app.pick_at().is_some() {
            palette.accent
        } else {
            palette.border
        }))
        .title_style(Style::default().fg(palette.muted))
        .title(if app.pick_at().is_some() {
            format!("{} · ↑↓ select · Enter expand thinking or choose · Esc back", title_for(app))
        } else {
            title_for(app)
        });
    let inner = outer.inner(area);
    frame.render_widget(outer, area);

    app.viewport = inner.height.max(1) as usize;
    let mut prepared = Vec::with_capacity(app.rows.len());
    let mut offsets = Vec::with_capacity(app.rows.len());
    let mut total = 0usize;
    for (index, row) in app.rows.iter().enumerate() {
        let (mut lines, _) = render_row_lines(row, palette, false);
        if let Row::Reasoning { text, expanded, .. } = row {
            let count = text.lines().count().max(1);
            lines = vec![Line::from(Span::styled(
                if *expanded {
                    format!("thinking · {count} lines · Enter to collapse")
                } else {
                    format!("thinking · {count} lines · Enter to expand")
                },
                Style::default().fg(palette.muted).add_modifier(Modifier::ITALIC),
            ))];
            if *expanded {
                lines.extend(split_styled_text(
                    text,
                    Style::default().fg(palette.muted).add_modifier(Modifier::ITALIC),
                ));
            }
            if Some(index) == app.pick_at() {
                lines = picked_lines(lines, true, palette).0;
            }
        }
        lines = split_embedded_newlines(lines);
        let arrived = app
            .row_age(index, std::time::Instant::now())
            .and_then(|age| motion::arrival_step(age, app.animations()));
        lines = mark_arrival(lines, arrived, palette);
        let content_width = inner.width.saturating_sub(4).max(1);
        let height = wrapped_height(&lines, content_width as usize);
        let start = total;
        total = total.saturating_add(height);
        offsets.push((start, total));
        total = total.saturating_add(1);
        prepared.push((lines, height));
    }
    app.transcript_height = total.saturating_sub(usize::from(!app.rows.is_empty()));
    app.transcript_row_offsets = offsets;
    if app.follow_bottom {
        app.scroll = app.scroll_max();
    } else {
        app.scroll = app.scroll.min(app.scroll_max());
    }
    let view_start = app.scroll;
    let view_end = view_start.saturating_add(inner.height as usize);
    let picking = app.pick_at();
    let mut y = 0usize;
    for (index, (lines, height)) in prepared.into_iter().enumerate() {
        let row_start = y;
        let row_end = row_start.saturating_add(height);
        y = row_end.saturating_add(1);
        if row_end <= view_start || row_start >= view_end {
            continue;
        }
        let visible_start = row_start.max(view_start);
        let visible_end = row_end.min(view_end);
        let rect = Rect {
            x: inner.x,
            y: inner.y.saturating_add((visible_start - view_start) as u16),
            width: inner.width,
            height: (visible_end - visible_start) as u16,
        };
        let selected = Some(index) == picking;
        let block = Block::default()
            .borders(Borders::LEFT | Borders::RIGHT)
            .border_style(Style::default().fg(if selected {
                palette.accent
            } else {
                palette.border
            }))
            .padding(Padding::horizontal(1))
            .style(Style::default().bg(palette.popup).fg(palette.text));
        let skip = (visible_start - row_start) as u16;
        frame.render_widget(
            Paragraph::new(lines)
                .wrap(Wrap { trim: true })
                .scroll((skip, 0))
                .style(
                    Style::default()
                        .bg(if selected { palette.picked } else { palette.popup })
                        .fg(palette.text),
                )
                .block(block),
            rect,
        );
    }

    if app.rows.is_empty() {
        frame.render_widget(
            Paragraph::new("No messages yet. Type a request and press Enter.")
                .style(palette.base()),
            inner,
        );
    }
}

fn split_styled_text(text: &str, style: Style) -> Vec<Line<'static>> {
    text.split('\n').map(|line| Line::from(Span::styled(line.to_owned(), style))).collect()
}

fn wrapped_height(lines: &[Line<'static>], width: usize) -> usize {
    use unicode_segmentation::UnicodeSegmentation;
    use unicode_width::UnicodeWidthStr;
    let width = width.max(1);
    lines
        .iter()
        .map(|line| {
            let text = line.spans.iter().map(|span| span.content.as_ref()).collect::<String>();
            let graphemes: Vec<&str> = text.graphemes(true).collect();
            let mut wrapped = 0usize;
            let mut current = 0usize;
            let mut index = 0usize;
            while index < graphemes.len() {
                let mut whitespace = 0usize;
                while index < graphemes.len() && wrap_whitespace(graphemes[index]) {
                    let glyph_width = UnicodeWidthStr::width(graphemes[index]);
                    if glyph_width <= width {
                        whitespace += glyph_width;
                    }
                    index += 1;
                }
                let start = index;
                let mut word_width = 0usize;
                while index < graphemes.len() && !wrap_whitespace(graphemes[index]) {
                    let glyph_width = UnicodeWidthStr::width(graphemes[index]);
                    if glyph_width <= width {
                        word_width += glyph_width;
                    }
                    index += 1;
                }
                if start == index {
                    break;
                }

                if word_width <= width && current > 0 && current + whitespace + word_width <= width
                {
                    current += whitespace + word_width;
                    continue;
                }
                if current > 0 {
                    wrapped += 1;
                    current = 0;
                }
                for grapheme in &graphemes[start..index] {
                    let glyph_width = UnicodeWidthStr::width(*grapheme);
                    if glyph_width == 0 || glyph_width > width {
                        continue;
                    }
                    if current > 0 && current + glyph_width > width {
                        wrapped += 1;
                        current = 0;
                    }
                    current += glyph_width;
                }
            }
            (wrapped
                + usize::from(
                    current > 0
                        || graphemes.is_empty()
                        || graphemes.iter().all(|g| wrap_whitespace(g)),
                ))
            .max(1)
        })
        .sum::<usize>()
        .max(1)
}

fn wrap_whitespace(grapheme: &str) -> bool {
    grapheme == "\u{200b}" || (grapheme != "\u{00a0}" && grapheme.chars().all(char::is_whitespace))
}

fn split_embedded_newlines(lines: Vec<Line<'static>>) -> Vec<Line<'static>> {
    let mut result = Vec::new();
    for line in lines {
        let mut parts: Vec<Vec<Span<'static>>> = vec![Vec::new()];
        for span in line.spans {
            let pieces: Vec<&str> = span.content.split('\n').collect();
            for (index, piece) in pieces.iter().enumerate() {
                if index > 0 {
                    parts.push(Vec::new());
                }
                parts
                    .last_mut()
                    .expect("line exists")
                    .push(Span::styled((*piece).to_owned(), span.style));
            }
        }
        result.extend(parts.into_iter().map(Line::from));
    }
    result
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
    menu: &crate::tui::state::MessageMenu,
    palette: &Palette,
) {
    let popup = sized_popup(area, 8, 10, 32);

    let mut lines = vec![
        Line::from(Span::styled(
            format!(" on: {}", menu.preview),
            Style::default().fg(palette.muted).add_modifier(Modifier::ITALIC),
        )),
        Line::from(Span::raw("")),
    ];
    for (index, (label, help)) in crate::tui::state::MessageAction::entries().iter().enumerate() {
        let selected = index == menu.choice;
        lines.push(Line::from(vec![
            Span::styled(
                format!(" {} ", if selected { "›" } else { " " }),
                Style::default().fg(palette.accent),
            ),
            Span::styled(
                (*label).to_string(),
                Style::default()
                    .fg(if selected { palette.accent } else { palette.text })
                    .add_modifier(if selected { Modifier::BOLD } else { Modifier::empty() }),
            ),
        ]));
        lines.push(Line::from(Span::styled(
            format!("   {help}"),
            Style::default().fg(palette.muted),
        )));
    }
    lines.push(Line::from(Span::raw("")));
    lines.push(Line::from(Span::styled(
        " ↑↓ choose · Enter confirm · Esc cancel",
        Style::default().fg(palette.muted),
    )));

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(palette.accent))
        .title_style(Style::default().fg(palette.muted))
        .title(" message ");
    let _ = app;
    frame.render_widget(Paragraph::new(lines).style(palette.base()).block(block), popup);
}

fn title_for(app: &App) -> String {
    if app.running() { " transcript · working ".to_string() } else { " transcript ".to_string() }
}

/// Marks the row the picker is on.
///
/// A `▌` gutter plus a raised surface. The gutter matters: a picked row that
/// only changes colour is invisible on a transcript where four other rows are
/// already coloured, and a selection you cannot see is a selection you cannot
/// trust.
///
/// Muted text is lifted to body on a picked row. Selection is meant to make a
/// row more legible, and painting a background *under* it does the opposite for
/// anything dim: the contrast drops the moment you select the row you were
/// reading. `tests/theme.rs` measures this rather than assuming it.
fn picked_lines(
    lines: Vec<Line<'static>>,
    picked: bool,
    palette: &Palette,
) -> (Vec<Line<'static>>, Option<Style>) {
    if !picked {
        return (lines, None);
    }
    let marked: Vec<Line<'static>> = lines
        .into_iter()
        .map(|line| {
            let mut spans = vec![Span::styled("▌", Style::default().fg(palette.accent))];
            spans.extend(line.spans.into_iter().map(|span| lift_muted(span, palette)));
            Line::from(spans)
        })
        .collect();
    (marked, Some(Style::default().bg(palette.picked)))
}

/// Repaints a row's spans to say it has just arrived.
///
/// A terminal has no alpha channel, so a fade cannot be a fade — it has to be a
/// change of colour between a few states. This is three: the row's own colours,
/// then the palette's `arriving`, then `arriving` and bold.
///
/// A span that already names a colour keeps it, because that colour is a
/// statement about what the text *is* - a failed tool, a cost, the user's own
/// voice - and a row that has just failed should still read as *failed*.
///
/// The exception is `muted`, which is the *absence* of a statement rather than
/// one: notices, row labels, book-keeping. Replacing it says nothing false, and
/// without the exception the mark was nearly invisible, because most of the
/// transcript is muted and "keep the colour" meant "change nothing".
fn mark_arrival(
    lines: Vec<Line<'static>>,
    step: Option<u8>,
    palette: &Palette,
) -> Vec<Line<'static>> {
    let Some(step) = step else { return lines };
    lines
        .into_iter()
        .map(|line| {
            let spans = line
                .spans
                .into_iter()
                .map(|span| Span::styled(span.content, arrival_style(step, span.style, palette)))
                .collect::<Vec<_>>();
            Line::from(spans).style(line.style)
        })
        .collect()
}

fn arrival_style(step: u8, base: Style, palette: &Palette) -> Style {
    let bold = if step == 3 { Modifier::BOLD } else { Modifier::empty() };
    // `muted` is the *absence* of a statement — notices, labels, bookkeepping —
    // so replacing it says nothing false. Every other colour is a statement
    // about what the text is: a failure, a cost, the user's own voice. Those keep
    // their colour and gain only the weight.
    //
    // Without this distinction the mark was almost invisible: a notice row is
    // muted on every variant, so "keep the colour" meant "change nothing" for
    // most of the transcript.
    match base.fg {
        None => base.fg(palette.arriving).add_modifier(bold),
        Some(color) if color == palette.muted => base.fg(palette.arriving).add_modifier(bold),
        _ => base.add_modifier(bold),
    }
}

/// Rewrites `muted` as `text`, leaving everything else alone.
///
/// Deliberately narrow: the point is to recover contrast on a raised surface,
/// not to restyle the row. Any other transformation would be the selection
/// deciding how the content looks, which is not a selection's business.
fn lift_muted(span: Span<'static>, palette: &Palette) -> Span<'static> {
    if span.style.fg != Some(palette.muted) {
        return span;
    }
    Span::styled(span.content, span.style.fg(palette.text))
}

/// One line of a message, for the menu's preview.
///
/// Collapses whitespace so a multi-line paste does not blow the popup open, and
/// cuts on a word boundary — a preview ending mid-word reads as a truncation
/// bug rather than a design decision.
#[must_use]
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

/// The lines of one row, and the item-level style it needs.
fn render_row_lines(
    row: &Row,
    palette: &Palette,
    picked: bool,
) -> (Vec<Line<'static>>, Option<Style>) {
    match row {
        Row::User { text, .. } => picked_lines(
            vec![
                Line::from(Span::styled(
                    "you  ",
                    Style::default().fg(palette.accent).add_modifier(Modifier::BOLD),
                )),
                Line::from(text.clone()),
            ],
            picked,
            palette,
        ),
        Row::Assistant { text, .. } => picked_lines(
            vec![
                // Muted, not green. It used to be green, which made green mean
                // both "the machine talking" and "this tool succeeded"; two
                // meanings and one colour, so the reader had to guess which. The
                // label already says `ai` in letters.
                Line::from(Span::styled(
                    "ai   ",
                    Style::default().fg(palette.muted).add_modifier(Modifier::BOLD),
                )),
                Line::from(text.clone()),
            ],
            picked,
            palette,
        ),
        Row::Reasoning { text, .. } => (
            vec![
                Line::from(Span::styled("think", Style::default().fg(palette.muted))),
                Line::from(Span::styled(
                    text.clone(),
                    Style::default().fg(palette.muted).add_modifier(Modifier::ITALIC),
                )),
            ],
            None,
        ),
        Row::Tool { name, status, detail, failed, diff, diff_path, .. } => {
            let (marker, colour) = match (status.as_str(), failed) {
                (_, true) => ("✗", palette.danger),
                ("completed", false) => ("✓", palette.ok),
                ("error", false) => ("✗", palette.danger),
                ("pending", _) => ("·", palette.muted),
                _ => ("→", palette.warn),
            };
            let mut lines = vec![Line::from(vec![
                Span::styled(format!("{marker} "), Style::default().fg(colour)),
                Span::styled(
                    format!("{name} "),
                    Style::default().fg(colour).add_modifier(Modifier::BOLD),
                ),
                Span::styled(status.clone(), Style::default().fg(palette.muted)),
            ])];
            if !detail.is_empty() {
                lines.push(Line::from(Span::styled(
                    format!(
                        "  {}",
                        detail.lines().find(|line| !line.trim().is_empty()).unwrap_or("")
                    ),
                    Style::default().fg(if *failed { palette.danger } else { palette.muted }),
                )));
            }
            // What the call changed, for `edit` and `write`. Both record
            // `before` and `after` in their metadata and the part carries it
            // durably, so the transcript could always have shown this and did
            // not: a file edit reported as "Updated src/main.rs (4 bytes)".
            //
            // Collapsed to a header line here; the full diff is what `/diff`
            // opens. Inlining a full patch under every tool call would bury the
            // conversation.
            if let Some(diff) = diff {
                let label = diff_path.as_deref().filter(|p| !p.is_empty()).unwrap_or("file");
                lines.push(Line::from(Span::styled(
                    format!("  {label} — {} changed, /diff to read", diff.lines().count()),
                    Style::default().fg(palette.muted),
                )));
            }
            (lines, None)
        }
        Row::Step { text, cost, .. } => (
            vec![Line::from(Span::styled(
                format!("  {text}"),
                // Cost is the part worth noticing, so it gets the only colour on
                // the row. Everything else about a step is bookkeeping.
                Style::default()
                    .fg(if *cost > 0.0 { palette.warn } else { palette.muted })
                    .add_modifier(Modifier::ITALIC),
            ))],
            None,
        ),
        Row::Notice { text } => {
            // Split on newlines rather than embedding them in one `Line`.
            //
            // A `Span` holds a `String` and ratatui paints it as characters, so a
            // `\n` in the middle is a control character in a cell, not a line
            // break. `/stats` put a total and a breakdown in one notice, and it
            // rendered as mojibake. The split belongs here rather than in each
            // caller.
            let style = Style::default().fg(palette.muted).add_modifier(Modifier::ITALIC);
            let lines: Vec<Line> = text
                .lines()
                .enumerate()
                .map(|(index, line)| {
                    // The marker goes on the first line only, so a continuation
                    // reads as belonging to the notice above it rather than as a
                    // notice of its own.
                    // Non-breaking spaces preserve the continuation indent
                    // through Paragraph's `Wrap { trim: true }` processing.
                    let prefix = if index == 0 { "· " } else { "\u{00a0}\u{00a0}" };
                    Line::from(Span::styled(format!("{prefix}{line}"), style))
                })
                .collect();
            (lines, None)
        }
    }
}

/// The open diff: what a file looked like before and after the session touched it.
///
/// `Clear`ed, and drawn last of the passive overlays, for the reason every other
/// full-screen panel here is: a half-covered transcript invites the reader to
/// think the panel ends where the window does.
fn draw_diff(frame: &mut Frame, area: Rect, app: &App, palette: &Palette) {
    let Some(open) = app.diff() else { return };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(palette.accent))
        .title(format!(" {} ", open.path));
    let inner = block.inner(area);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);

    let lines: Vec<Line> = open.body.lines().map(|line| diff_line(line, palette)).collect();
    // Clamped to the content rather than trusted: `diff_scroll` survives a
    // resize, and a taller diff on the next frame would otherwise start below
    // its own end.
    let max_scroll = lines.len().saturating_sub(inner.height as usize);
    let scroll = app.diff_scroll.min(max_scroll);
    let visible: Vec<Line> = lines.into_iter().skip(scroll).take(inner.height as usize).collect();
    frame.render_widget(List::new(visible), inner);

    // The close hint sits in the bottom border rather than taking a row from
    // the diff, which is the content the user came to read.
    frame.render_widget(
        Paragraph::new(Span::styled(" esc to close", Style::default().fg(palette.muted))),
        footer(area, 1),
    );
}

fn draw_review(frame: &mut Frame, area: Rect, app: &App, palette: &Palette) {
    let Some(review) = app.review() else { return };
    let Some(turn) = review.turns.get(review.selected_turn) else { return };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(palette.accent))
        .title(
            " turn review · [ ] turn · ↑↓ file · Enter inspect · r restore file · R restore turn · Esc close ",
        );
    let inner = block.inner(area);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);

    let mut lines = vec![Line::from(Span::styled(
        format!("Turn {}/{} · {}", review.selected_turn + 1, review.turns.len(), turn.prompt),
        Style::default().fg(palette.accent).add_modifier(Modifier::BOLD),
    ))];
    lines.push(Line::from(Span::styled(
        format!("Tool results ({})", turn.results.len()),
        Style::default().fg(palette.accent).add_modifier(Modifier::BOLD),
    )));
    if turn.results.is_empty() {
        lines.push(Line::from(Span::styled("  none", Style::default().fg(palette.muted))));
    } else {
        for result in &turn.results {
            let marker = if result.failed { "✗" } else { "✓" };
            let style =
                Style::default().fg(if result.failed { palette.danger } else { palette.ok });
            lines.push(Line::from(vec![
                Span::styled(format!("  {marker} "), style),
                Span::styled(result.name.clone(), style.add_modifier(Modifier::BOLD)),
                Span::styled(format!(" · {}", result.status), Style::default().fg(palette.muted)),
            ]));
            for line in result.detail.lines().take(8) {
                lines.push(Line::from(Span::styled(
                    format!("    {line}"),
                    Style::default().fg(if result.failed { palette.danger } else { palette.text }),
                )));
            }
            if result.detail.lines().count() > 8 {
                lines.push(Line::from(Span::styled(
                    "    … remaining output is omitted from this view",
                    Style::default().fg(palette.muted),
                )));
            }
        }
    }
    lines.push(Line::from(Span::styled(
        format!("Changed files ({})", turn.changes.len()),
        Style::default().fg(palette.accent).add_modifier(Modifier::BOLD),
    )));
    if turn.changes.is_empty() {
        lines.push(Line::from(Span::styled("  none", Style::default().fg(palette.muted))));
    } else {
        lines.extend(turn.changes.iter().enumerate().map(|(index, change)| {
            let selected = index == review.selected;
            let before = change.before.as_deref().unwrap_or_default();
            let after = change.after.as_deref().unwrap_or_default();
            let before_lines = before.lines().count();
            let after_lines = after.lines().count();
            let additions = after_lines.saturating_sub(before_lines);
            Line::from(vec![
                Span::styled(
                    if selected { "› " } else { "  " },
                    Style::default().fg(palette.accent),
                ),
                Span::styled(
                    change.path.clone(),
                    Style::default()
                        .fg(if selected { palette.accent } else { palette.text })
                        .add_modifier(if selected { Modifier::BOLD } else { Modifier::empty() }),
                ),
                Span::styled(
                    format!("  {} → {} lines", before_lines, after_lines),
                    Style::default().fg(if additions > 0 { palette.ok } else { palette.muted }),
                ),
            ])
        }));
    }
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}

/// Colours a diff line by its gutter, and nothing else.
///
/// The colour has to come from the line's own first character rather than from
/// the text: a deleted line of source can contain the word "error", and colouring
/// by content would mark it as something it is not.
fn diff_line(line: &str, palette: &Palette) -> Line<'static> {
    let (style, body) = match line.get(..2) {
        Some("+ ") | Some("++") => (Style::default().fg(palette.ok), line),
        Some("- ") | Some("--") => (Style::default().fg(palette.danger), line),
        Some("@@") => (Style::default().fg(palette.accent), line),
        Some("| ") => (Style::default().fg(palette.muted), line),
        _ => (Style::default().fg(palette.text), line),
    };
    Line::from(Span::styled(body.to_string(), style))
}

fn draw_navigation_panel(frame: &mut Frame, area: Rect, app: &App, palette: &Palette) {
    match app.mode() {
        ModeKind::Sessions => draw_sessions(frame, area, app, palette),
        ModeKind::Jobs => draw_jobs(frame, area, app, palette),
        ModeKind::Skills => draw_skills(frame, area, app, palette),
        ModeKind::Files => draw_files(frame, area, app, palette),
        ModeKind::Plan => draw_plan(frame, area, app, palette),
        ModeKind::Checkpoints => draw_checkpoints(frame, area, app, palette),
        _ => {}
    }
}

fn draw_files(frame: &mut Frame, area: Rect, app: &App, palette: &Palette) {
    let matching = app.matching_files();
    if matching.is_empty() {
        let title = format!(" @ files · {} ", app.file_filter);
        frame.render_widget(
            Paragraph::new("No matching files · Esc close · type to filter")
                .style(palette.base())
                .block(Block::default().borders(Borders::ALL).title(title)),
            area,
        );
        return;
    }
    let items = matching
        .iter()
        .filter_map(|index| app.file_candidates.get(*index))
        .enumerate()
        .map(|(index, path)| {
            let selected = index == app.file_index;
            ListItem::new(Line::from(vec![
                Span::styled(
                    if selected { "› " } else { "  " },
                    Style::default().fg(palette.accent),
                ),
                Span::styled(
                    path.clone(),
                    Style::default()
                        .fg(if selected { palette.accent } else { palette.text })
                        .add_modifier(if selected { Modifier::BOLD } else { Modifier::empty() }),
                ),
            ]))
        })
        .collect::<Vec<_>>();
    let mut state = ListState::default();
    state.select(Some(app.file_index.min(items.len().saturating_sub(1))));
    frame.render_stateful_widget(
        List::new(items)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(palette.border))
                    .title_style(Style::default().fg(palette.muted))
                    .title(format!(" @ files · {} · Enter attach · type filter ", app.file_filter)),
            )
            .highlight_style(Style::default().bg(palette.picked).add_modifier(Modifier::BOLD)),
        area,
        &mut state,
    );
}

fn draw_plan(frame: &mut Frame, area: Rect, app: &App, palette: &Palette) {
    let complete = app.plan_steps.iter().filter(|step| step.complete).count();
    let status = if app.plan_approved { "approved" } else { "draft" };
    let title = format!(" Plan · {status} · {complete}/{} done ", app.plan_steps.len());
    if app.plan_steps.is_empty() {
        frame.render_widget(
            Paragraph::new("No plan yet · use /plan <task>")
                .style(palette.base())
                .block(Block::default().borders(Borders::ALL).title(title)),
            area,
        );
        return;
    }
    let items = app
        .plan_steps
        .iter()
        .enumerate()
        .map(|(index, step)| {
            let selected = index == app.plan_index;
            let marker = if step.complete { "[x]" } else { "[ ]" };
            let dependency_label = if step.depends_on.is_empty() {
                String::new()
            } else {
                format!(
                    " ← #{}",
                    step.depends_on.iter().map(usize::to_string).collect::<Vec<_>>().join(", #")
                )
            };
            ListItem::new(Line::from(vec![
                Span::styled(
                    if selected { "› " } else { "  " },
                    Style::default().fg(palette.accent),
                ),
                Span::styled(
                    format!("{marker} "),
                    Style::default().fg(if step.complete { palette.ok } else { palette.muted }),
                ),
                Span::styled(
                    format!("{}{}", step.text, dependency_label),
                    Style::default()
                        .fg(if selected { palette.accent } else { palette.text })
                        .add_modifier(if selected { Modifier::BOLD } else { Modifier::empty() }),
                ),
            ]))
        })
        .collect::<Vec<_>>();
    let mut state = ListState::default();
    state.select(Some(app.plan_index.min(items.len().saturating_sub(1))));
    frame.render_stateful_widget(
        List::new(items)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(palette.border))
                    .title_style(Style::default().fg(palette.muted))
                    .title(format!(
                        "{title} · Space toggle · /implement approves and runs · Esc close"
                    )),
            )
            .highlight_style(Style::default().bg(palette.picked).add_modifier(Modifier::BOLD)),
        area,
        &mut state,
    );
}

fn draw_checkpoints(frame: &mut Frame, area: Rect, app: &App, palette: &Palette) {
    let items = app
        .checkpoints
        .iter()
        .enumerate()
        .map(|(index, checkpoint)| {
            let selected = index == app.checkpoint_index;
            ListItem::new(vec![
                Line::from(vec![
                    Span::styled(
                        if selected { "› " } else { "  " },
                        Style::default().fg(palette.accent),
                    ),
                    Span::styled(
                        checkpoint.name.clone(),
                        Style::default()
                            .fg(if selected { palette.accent } else { palette.text })
                            .add_modifier(if selected {
                                Modifier::BOLD
                            } else {
                                Modifier::empty()
                            }),
                    ),
                ]),
                Line::from(Span::styled(
                    format!(
                        "  {} tracked · {} untracked file(s)",
                        if checkpoint.commit.is_some() { "includes" } else { "no" },
                        checkpoint.files.len()
                    ),
                    Style::default().fg(palette.muted),
                )),
            ])
        })
        .collect::<Vec<_>>();
    if items.is_empty() {
        frame.render_widget(
            Paragraph::new("No checkpoints yet · /checkpoint [name]")
                .style(palette.base())
                .block(Block::default().borders(Borders::ALL).title(" Checkpoints ")),
            area,
        );
        return;
    }
    let mut state = ListState::default();
    state.select(Some(app.checkpoint_index.min(items.len().saturating_sub(1))));
    frame.render_stateful_widget(
        List::new(items)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(palette.border))
                    .title_style(Style::default().fg(palette.muted))
                    .title(" Checkpoints · Enter apply · changes merge into worktree "),
            )
            .highlight_style(Style::default().bg(palette.picked).add_modifier(Modifier::BOLD)),
        area,
        &mut state,
    );
}

fn draw_sessions(frame: &mut Frame, area: Rect, app: &App, palette: &Palette) {
    let compact = area.width < 52;
    let visible = app.visible_session_entries();
    let items: Vec<ListItem> = visible
        .iter()
        .enumerate()
        .map(|(index, (source_index, depth))| {
            let session = &app.sessions[*source_index];
            let selected = index == app.session_index;
            let title = session.title.clone().unwrap_or_else(|| "(untitled)".into());
            let tree_prefix = if app.session_tree {
                format!("{}↳ ", "  ".repeat((*depth).min(8)))
            } else {
                String::new()
            };
            let pin_prefix = if session.pinned { "★ " } else { "" };
            let title_style = Style::default()
                .fg(if selected { palette.accent } else { palette.text })
                .add_modifier(if selected { Modifier::BOLD } else { Modifier::empty() });
            if compact {
                let running = app.is_running(&session.id);
                ListItem::new(vec![
                    Line::from(vec![
                        Span::styled(
                            if selected { "› " } else { "  " },
                            Style::default().fg(palette.accent),
                        ),
                        Span::styled(
                            truncate(
                                &format!("{tree_prefix}{pin_prefix}{title}"),
                                area.width.saturating_sub(5) as usize,
                            ),
                            title_style,
                        ),
                        Span::styled(
                            if running { " ●" } else { "" },
                            Style::default().fg(palette.warn),
                        ),
                    ]),
                    Line::from(Span::styled(
                        format!(
                            "  {} · {} in / {} out",
                            short(&session.id),
                            session.tokens.input,
                            session.tokens.output
                        ),
                        Style::default().fg(palette.muted),
                    )),
                ])
            } else {
                ListItem::new(Line::from(vec![
                    Span::styled(
                        format!("{}  ", short(&session.id)),
                        Style::default().fg(palette.muted),
                    ),
                    Span::styled(format!("{tree_prefix}{pin_prefix}{title}"), title_style),
                    Span::styled(
                        format!("  {} in / {} out", session.tokens.input, session.tokens.output),
                        Style::default().fg(palette.muted),
                    ),
                ]))
            }
        })
        .collect();

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(palette.border))
        .title_style(Style::default().fg(palette.muted))
        .title(format!(
            " {}{}{} · ↑↓ select · / filter · t tree/list · Enter open · Esc back ",
            if app.session_tree { "session tree" } else { "sessions" },
            if app.session_filtering { "filter: " } else { "" },
            app.session_filter
        ));
    if items.is_empty() {
        frame.render_widget(
            Paragraph::new(if app.sessions.is_empty() {
                "No sessions yet.".to_string()
            } else {
                "No sessions match this filter.".to_string()
            })
            .style(palette.base())
            .block(block),
            area,
        );
        return;
    }
    let mut state = ListState::default();
    state.select(Some(app.session_index.min(items.len() - 1)));
    frame.render_stateful_widget(
        List::new(items)
            .block(block)
            .highlight_style(Style::default().bg(palette.picked).add_modifier(Modifier::BOLD)),
        area,
        &mut state,
    );
}

fn draw_composer(
    frame: &mut Frame,
    area: Rect,
    app: &App,
    runtime: Option<&crate::runtime::UiRuntime>,
    palette: &Palette,
) {
    let hint = if app.running() {
        "working · Ctrl+X stop · Enter queue · Shift+Enter newline · @ files · Ctrl+V image · Alt+Backspace remove"
    } else {
        "Enter send · Esc history · Shift+Enter newline · @ files · Ctrl+V image · Alt+Backspace remove · ↑ history"
    };
    let context = app.context_hint(runtime).map(|hint| format!(" · {hint}")).unwrap_or_default();
    let vision = runtime
        .map(
            |runtime| {
                if app.model_supports_images(runtime) { " · vision" } else { " · text only" }
            },
        )
        .unwrap_or("");
    let voice = app.voice.status_text().map(|status| format!(" · {status}")).unwrap_or_default();
    let title = format!(" {hint}{context}{vision}{voice} ");
    let mut lines =
        app.composer.split('\n').map(|line| Line::from(line.to_string())).collect::<Vec<_>>();
    if lines.is_empty() {
        lines.push(Line::from(""));
    }
    let first = lines.remove(0);
    let mut first_spans =
        vec![Span::styled("› ", Style::default().fg(palette.accent).add_modifier(Modifier::BOLD))];
    first_spans.extend(first.spans);
    lines.insert(0, Line::from(first_spans));
    if !app.attachments.is_empty() {
        let labels = app
            .attachments
            .iter()
            .map(|attachment| {
                let kind = if attachment.kind == neurust::session::AttachmentKind::Image {
                    "image"
                } else {
                    "file"
                };
                format!("{kind}: {}", attachment.name.as_deref().unwrap_or("attachment"))
            })
            .collect::<Vec<_>>()
            .join(" · ");
        lines.push(Line::from(vec![
            Span::styled("+ ", Style::default().fg(palette.accent).add_modifier(Modifier::BOLD)),
            Span::styled(labels, Style::default().fg(palette.text)),
        ]));
    }
    let paragraph = Paragraph::new(lines)
        .wrap(Wrap { trim: false })
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(palette.border))
                .title_style(Style::default().fg(palette.muted))
                .title(title),
        )
        .style(palette.base());
    frame.render_widget(paragraph, area);
    let width = usize::from(area.width.saturating_sub(2).max(1));
    let cursor = app.composer_cursor.min(app.composer.len());
    let prefix = app.composer[..cursor].to_string();
    let (mut row, mut column) = (0usize, 2usize);
    for ch in prefix.chars() {
        if ch == '\n' {
            row += 1;
            column = 0;
        } else {
            column += 1;
            if column >= width {
                row += 1;
                column = 0;
            }
        }
    }
    if row < usize::from(area.height.saturating_sub(2)) {
        frame.set_cursor(area.x + 1 + column as u16, area.y + 1 + row as u16);
    }
}

/// The list of background commands.
///
/// Says how each one is doing, because a list that only showed the commands
/// would make the user open each in turn to find out which finished — and the
/// answer to "is my build still going" is the thing being looked for.
/// The skill picker.
///
/// The description is shown, not just the name, because the name is what the
/// model will decide on and this list is where a user writes or corrects it.
/// An entry with an empty description renders as the name alone rather than
/// trailing whitespace.
fn draw_skills(frame: &mut Frame, area: Rect, app: &App, palette: &Palette) {
    let width = app.skills.iter().map(|skill| skill.name.len()).max().unwrap_or(0);
    let compact = area.width < 60;
    let items: Vec<ListItem> = app
        .skills
        .iter()
        .enumerate()
        .map(|(index, skill)| {
            let selected = index == app.skill_index;
            let name_style = Style::default()
                .fg(if selected { palette.accent } else { palette.text })
                .add_modifier(if selected { Modifier::BOLD } else { Modifier::empty() });
            if compact {
                let description = skill.description.trim();
                ListItem::new(vec![
                    Line::from(vec![
                        Span::styled(
                            if selected { "› " } else { "  " },
                            Style::default().fg(palette.accent),
                        ),
                        Span::styled(
                            truncate(&skill.name, area.width.saturating_sub(4) as usize),
                            name_style,
                        ),
                    ]),
                    Line::from(Span::styled(
                        format!(
                            "  {}",
                            truncate(description, area.width.saturating_sub(4) as usize)
                        ),
                        Style::default().fg(palette.muted),
                    )),
                ])
            } else {
                let mut spans = vec![Span::styled(format!("{:<width$}  ", skill.name), name_style)];
                if !skill.description.trim().is_empty() {
                    spans.push(Span::styled(
                        skill.description.clone(),
                        Style::default().fg(palette.muted),
                    ));
                }
                ListItem::new(Line::from(spans))
            }
        })
        .collect();

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(palette.border))
        .title_style(Style::default().fg(palette.muted))
        .title(" skills · ↑↓ select · Enter name it · Esc back ");
    let mut state = ListState::default();
    if !app.skills.is_empty() {
        state.select(Some(app.skill_index.min(app.skills.len() - 1)));
    }
    frame.render_stateful_widget(
        List::new(items)
            .block(block)
            .highlight_style(Style::default().bg(palette.picked).add_modifier(Modifier::BOLD)),
        area,
        &mut state,
    );
}

fn draw_jobs(frame: &mut Frame, area: Rect, app: &App, palette: &Palette) {
    let compact = area.width < 60;
    let items: Vec<ListItem> = app
        .jobs
        .iter()
        .enumerate()
        .map(|(index, job)| {
            let selected = index == app.jobs_index;
            let (state, colour) = match job.outcome {
                neurust::shell::Outcome::Running => ("running", palette.accent),
                neurust::shell::Outcome::Exited(0) => ("ok", palette.ok),
                neurust::shell::Outcome::Exited(_) => ("failed", palette.danger),
                neurust::shell::Outcome::Killed => ("stopped", palette.warn),
                neurust::shell::Outcome::Interrupted => ("interrupted", palette.warn),
            };
            let command_style = Style::default()
                .fg(if selected { palette.accent } else { palette.text })
                .add_modifier(if selected { Modifier::BOLD } else { Modifier::empty() });
            if compact {
                ListItem::new(vec![
                    Line::from(vec![
                        Span::styled(
                            if selected { "› " } else { "  " },
                            Style::default().fg(palette.accent),
                        ),
                        Span::styled(
                            truncate(&job.command, area.width.saturating_sub(4) as usize),
                            command_style,
                        ),
                    ]),
                    Line::from(Span::styled(
                        format!("  {} · {state}", short(&job.id)),
                        Style::default().fg(colour),
                    )),
                ])
            } else {
                ListItem::new(Line::from(vec![
                    Span::styled(
                        format!("{}  ", short(&job.id)),
                        Style::default().fg(palette.muted),
                    ),
                    Span::styled(job.command.clone(), command_style),
                    Span::styled(format!("  {state}"), Style::default().fg(colour)),
                ]))
            }
        })
        .collect();

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(palette.border))
        .title_style(Style::default().fg(palette.muted))
        .title(" background commands · ↑↓ select · Enter watch · Esc back ");
    if items.is_empty() {
        frame.render_widget(
            Paragraph::new("Nothing running in the background.").style(palette.base()).block(block),
            area,
        );
        return;
    }
    let mut state = ListState::default();
    state.select(Some(app.jobs_index.min(app.jobs.len().saturating_sub(1))));
    frame.render_stateful_widget(
        List::new(items)
            .block(block)
            .highlight_style(Style::default().bg(palette.picked).add_modifier(Modifier::BOLD)),
        area,
        &mut state,
    );
}

/// One command's output, live.
///
/// Full-screen, because a build log is longer than any panel and reading a
/// truncated one is the whole problem. The header carries the state, so the
/// answer to "is it done" is not something you have to scroll to the bottom to
/// find.
fn draw_output(frame: &mut Frame, area: Rect, app: &mut App, palette: &Palette) {
    let Some(view) = app.output_mut() else { return };
    // Two rows of border, one of which is the footer.
    view.viewport = area.height.saturating_sub(3).max(1) as usize;

    let outcome = match view.outcome {
        None => "running".to_string(),
        Some(neurust::shell::Outcome::Exited(0)) => "finished".to_string(),
        Some(neurust::shell::Outcome::Exited(code)) => format!("exit {code}"),
        Some(neurust::shell::Outcome::Killed) => "stopped".to_string(),
        Some(neurust::shell::Outcome::Interrupted) => "interrupted".to_string(),
        Some(neurust::shell::Outcome::Running) => "running".to_string(),
    };

    let mut title = format!(" {} · {} · {outcome} ", view.command, short(&view.id));
    if view.dropped() > 0 {
        // Said out loud, because a log missing its start looks complete.
        write!(title, "· {} earlier lines dropped ", view.dropped()).ok();
    }
    if view.behind > 0 {
        write!(title, "· {} unread ", view.behind).ok();
    }

    let lines: Vec<Line> = view
        .visible()
        .iter()
        .map(|line| Line::from(Span::styled(line.clone(), Style::default().fg(palette.text))))
        .collect();
    let footer = if view.following() {
        " ↓ following · s stop · Esc back "
    } else {
        " ↑↓ scroll · End follow · s stop · Esc back "
    };

    // `Clear` first. A block's style paints its borders, not its interior, so
    // without this the transcript shows through the middle of the log and a
    // short piece of output reads as if that were all of it.
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(lines)
            .style(palette.base())
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(palette.border))
                    .title_style(Style::default().fg(palette.muted))
                    .title(title)
                    .title_bottom(Line::from(Span::styled(
                        footer,
                        Style::default().fg(palette.muted),
                    ))),
            )
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn draw_status(
    frame: &mut Frame,
    area: Rect,
    app: &App,
    runtime: Option<&crate::runtime::UiRuntime>,
    palette: &Palette,
) {
    let now = std::time::Instant::now();
    let animated = app.animations();

    // The working indicator. A spinner rather than the static dot it was, because
    // the rotation is what says the app is still awake — a terminal over SSH looks
    // identical to a hung one otherwise, and the loop only redraws when something
    // is dirty, so "nothing changed" and "nothing happened" are the same picture.
    let working = if app.running() {
        let mark = motion::spinner_frame(app.running_for(now), animated).unwrap_or('\u{25cf}');
        format!("{mark} ")
    } else {
        String::new()
    };

    // A toast outranks the working indicator: it is the one thing published to
    // say "this happened and you did not ask for it", so the spinner must not
    // push it out of the row it was given.
    //
    // It does not expire. A status line that clears itself destroys a message the
    // user may have been reading, and a terminal has no notification area to put
    // it in instead — the next message replaces it, which is what a status line
    // is for.
    let left = if app.status_is_notice {
        format!("· {} · ", app.status)
    } else if app.status.is_empty() && !app.running() {
        "ready".to_string()
    } else {
        format!("{working}{}", app.status)
    };
    let right = if app.running() {
        "Ctrl+X stop · Tab sessions · Ctrl+C quit"
    } else {
        "Tab sessions · Ctrl+N new · Ctrl+C quit"
    };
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
    // Background work is only advertised while it is running. A build that says
    // nothing for ten minutes is indistinguishable from a hang, and the fix is
    // one keystroke away from being unknown.
    let jobs = app.jobs_hint().map(|hint| format!(" · {hint}")).unwrap_or_default();
    let mut left = format!("{left}{undo}{jobs}");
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
            Span::styled(left, Style::default().fg(palette.muted)),
            Span::raw(" ".repeat(gap)),
            Span::styled(right, Style::default().fg(palette.muted)),
        ])),
        area,
    );
}

fn draw_permission(
    frame: &mut Frame,
    area: Rect,
    app: &App,
    ask: &crate::tui::state::Ask,
    palette: &Palette,
) {
    let capability = permission_capability(ask);
    let sandbox = permission_boundary_metadata(ask)
        .and_then(|metadata| metadata.get("sandbox_mode"))
        .and_then(serde_json::Value::as_str);
    let network = permission_boundary_metadata(ask)
        .and_then(|metadata| metadata.get("network_scope"))
        .and_then(serde_json::Value::as_str);
    let policy_line = permission_policy_line(ask, capability.as_deref(), sandbox, network);
    let popup = sized_popup(area, if ask.message.is_some() { 14 } else { 11 }, 8, 30);
    let height = popup.height;

    let mut lines = vec![
        Line::from(Span::styled(
            "Permission required",
            Style::default().fg(palette.warn).add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
        Line::from(format!("  action:  {}", ask.action)),
        Line::from(format!("  targets: {}", ask.resources.join(", "))),
        Line::from(policy_line),
        Line::from(ask.message.as_deref().unwrap_or("")),
        Line::from(""),
        Line::from(Span::styled(
            "  y  allow once     a  allow always     n  reject",
            Style::default().fg(palette.accent),
        )),
        Line::from(Span::styled(
            format!("  session {}", short(app.session_id.as_deref().unwrap_or("—"))),
            Style::default().fg(palette.muted),
        )),
    ];
    lines.truncate(height as usize - 2);

    frame.render_widget(Clear, popup);
    frame.render_widget(
        Paragraph::new(lines).style(palette.base()).wrap(Wrap { trim: false }).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(palette.warn))
                .title_style(Style::default().fg(palette.warn))
                .title(" picogent "),
        ),
        popup,
    );
}

fn permission_policy_line(
    ask: &crate::tui::state::Ask,
    capability: Option<&str>,
    metadata_sandbox: Option<&str>,
    metadata_network: Option<&str>,
) -> String {
    let Some(capability) = capability else {
        return "  policy:    use /policy for the full session boundary".to_string();
    };
    let selection = ask.policy.as_ref().and_then(|policy| {
        let capability = match capability {
            "workspace_fs" => crate::security_policy::SandboxCapability::WorkspaceFs,
            "shell" => crate::security_policy::SandboxCapability::Shell,
            "mcp" => crate::security_policy::SandboxCapability::Mcp,
            "browser" => crate::security_policy::SandboxCapability::Browser,
            "webfetch" => crate::security_policy::SandboxCapability::Webfetch,
            "websearch" => crate::security_policy::SandboxCapability::Websearch,
            "container" => crate::security_policy::SandboxCapability::Container,
            "lsp" => crate::security_policy::SandboxCapability::Lsp,
            _ => return None,
        };
        policy.sandbox_modes.get(&capability).copied()
    });
    let sandbox = metadata_sandbox
        .map(str::to_owned)
        .or_else(|| selection.map(|item| item.mode.as_key().to_owned()));
    let network = metadata_network.map(str::to_owned).or_else(|| {
        selection.and_then(|item| item.network_scope).map(|scope| scope.as_key().to_owned())
    });
    let has_boundary = sandbox.is_some() || network.is_some();
    let mut line = format!("  policy:    {capability}");
    if let Some(sandbox) = &sandbox {
        line.push_str(&format!(" · sandbox {sandbox}"));
    }
    if let Some(network) = &network {
        line.push_str(&format!(" · network {network}"));
    }
    let destinations = permission_metadata_destinations(ask).or_else(|| {
        if capability != "shell" {
            return None;
        }
        ask.policy.as_ref().and_then(|policy| {
            (!policy.shell_egress.is_empty()).then(|| {
                policy
                    .shell_egress
                    .iter()
                    .map(|destination| {
                        format_destination(&destination.host, destination.port.into())
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            })
        })
    });
    if let Some(destinations) = destinations {
        line.push_str(&format!(" · egress {destinations}"));
    }
    if !has_boundary {
        line.push_str(" · use /policy for the full session boundary");
    }
    line
}

fn permission_metadata_destinations(ask: &crate::tui::state::Ask) -> Option<String> {
    let metadata = permission_boundary_metadata(ask)?;
    let mut destinations = Vec::new();
    for key in ["session_egress_allowlist", "declared_network"] {
        let Some(value) = metadata.get(key) else { continue };
        if key == "declared_network" {
            if let Some(items) = value.get("destinations").and_then(serde_json::Value::as_array) {
                for item in items {
                    if let (Some(host), Some(port)) = (
                        item.get("host").and_then(serde_json::Value::as_str),
                        item.get("port").and_then(serde_json::Value::as_u64),
                    ) {
                        destinations.push(format_destination(host, port));
                    }
                }
            }
            continue;
        }
        if let Some(items) = value.as_array() {
            for item in items {
                if let (Some(host), Some(port)) = (
                    item.get("host").and_then(serde_json::Value::as_str),
                    item.get("port").and_then(serde_json::Value::as_u64),
                ) {
                    destinations.push(format_destination(host, port));
                }
            }
        }
    }
    if let Some(grants) = metadata.get("task_egress_grants").and_then(serde_json::Value::as_array) {
        for grant in grants {
            let Some(host) = grant.get("host").and_then(serde_json::Value::as_str) else {
                continue;
            };
            if let Some(ports) = grant.get("ports").and_then(serde_json::Value::as_array) {
                for port in ports.iter().filter_map(serde_json::Value::as_u64) {
                    destinations.push(format_destination(host, port));
                }
            }
        }
    }
    destinations.sort();
    destinations.dedup();
    (!destinations.is_empty()).then(|| destinations.join(", "))
}

fn permission_boundary_metadata(ask: &crate::tui::state::Ask) -> Option<&serde_json::Value> {
    ask.metadata.as_ref().filter(|metadata| {
        metadata.get("schema").and_then(serde_json::Value::as_str)
            == Some(neurust::permission::PERMISSION_REQUEST_METADATA_SCHEMA)
    })
}

fn format_destination(host: &str, port: u64) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn permission_capability(ask: &crate::tui::state::Ask) -> Option<String> {
    permission_boundary_metadata(ask)
        .and_then(|metadata| metadata.get("capability"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
        .or_else(|| match ask.action.as_str() {
            "shell" | "command" | "check" => Some("shell".to_owned()),
            "read" | "write" | "edit" | "patch" | "glob" | "grep" => {
                Some("workspace_fs".to_owned())
            }
            "browser" => Some("browser".to_owned()),
            "webfetch" => Some("webfetch".to_owned()),
            "websearch" => Some("websearch".to_owned()),
            "mcp" | "mcp_tool" | "mcp_resource" | "mcp_prompt" => Some("mcp".to_owned()),
            "sandbox" | "container" => Some("container".to_owned()),
            "lsp" => Some("lsp".to_owned()),
            _ => None,
        })
}

fn draw_command_palette(frame: &mut Frame, area: Rect, app: &App, palette: &Palette) {
    // The same list `handle_palette_key` indexes. See `palette_matches`.
    let matches = command_palette_matches(&app.palette_filter);
    let popup = sized_popup(area, (matches.len() as u16 + 3).max(5), 12, 40);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(palette.accent))
        .title_style(Style::default().fg(palette.accent).add_modifier(Modifier::BOLD))
        .title(" command palette ")
        .title_bottom(Line::from(Span::styled(
            " ↑↓ move · Enter run · Esc close ",
            Style::default().fg(palette.muted).bg(palette.popup),
        )))
        .style(Style::default().bg(palette.popup));
    let inner = block.inner(popup);
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(0)])
        .split(inner);

    let items: Vec<ListItem> = matches
        .iter()
        .enumerate()
        .map(|(index, (name, help))| {
            let selected = index == app.palette_index;
            ListItem::new(Line::from(vec![
                Span::styled(
                    if selected { "› " } else { "  " },
                    Style::default().fg(palette.accent),
                ),
                Span::styled(
                    name.to_string(),
                    Style::default()
                        .fg(if selected { palette.accent } else { palette.text })
                        .add_modifier(if selected { Modifier::BOLD } else { Modifier::empty() }),
                ),
                Span::styled(format!("  {help}"), Style::default().fg(palette.muted)),
            ]))
            .style(Style::default().bg(palette.popup))
        })
        .collect();

    frame.render_widget(Clear, popup);
    frame.render_widget(block, popup);
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled("› ", Style::default().fg(palette.accent).bg(palette.popup)),
            Span::styled(
                app.palette_filter.clone(),
                Style::default().fg(palette.text).bg(palette.popup),
            ),
        ]))
        .style(Style::default().fg(palette.text).bg(palette.popup)),
        rows[0],
    );
    if !items.is_empty() && !rows[1].is_empty() {
        let mut state = ListState::default();
        state.select(Some(app.palette_index.min(items.len() - 1)));
        frame.render_stateful_widget(
            List::new(items)
                .style(Style::default().fg(palette.text).bg(palette.popup))
                .highlight_style(Style::default().bg(palette.picked).add_modifier(Modifier::BOLD)),
            rows[1],
            &mut state,
        );
    } else if rows[1].height > 0 {
        frame.render_widget(
            Paragraph::new(Span::styled(
                " No matching commands",
                Style::default().fg(palette.muted).bg(palette.popup),
            ))
            .style(Style::default().fg(palette.muted).bg(palette.popup)),
            rows[1],
        );
    }
}

/// The command palette entries that survive `filter`.
///
/// One function, because the key handler and the renderer both need this list
/// and they disagreed: the handler filtered on the command *name* while the
/// renderer filtered on its *help text*. A filter matching only a description
/// then highlighted one row and ran another — `Enter` executed something other
/// than what the user was looking at, which is the worst class of bug a picker
/// can have.
///
/// Matches on both, case-insensitively. Descriptions are how a user remembers
/// a command they cannot name, so ignoring them would make the help text
/// decorative.
#[must_use]
pub fn command_palette_matches(filter: &str) -> Vec<(&'static str, &'static str)> {
    let needle = filter.trim().to_lowercase();
    palette_entries()
        .into_iter()
        .filter(|(name, help)| {
            needle.is_empty() || name.contains(&needle) || help.contains(&needle)
        })
        .collect()
}

/// Commands that actually do something. The previous palette advertised
/// `/delete`, `/export` and `/provider`, none of which existed.
#[must_use]
pub fn palette_entries() -> Vec<(&'static str, &'static str)> {
    vec![
        ("/new", "start a new session"),
        ("/interrupt", "stop the running turn"),
        ("/jobs", "watch a background command's output"),
        ("/skills", "name a skill to use it on the next message"),
        ("/plan", "ask the read-only planning agent, then track checklist progress"),
        ("/tasks", "manage persistent coding tasks, graphs, and the dashboard"),
        ("/schedule", "inspect scheduled AI tasks or reload tasks.toml"),
        ("/extensions", "install, inspect, or enable/disable extension bundles"),
        ("/delegations", "inspect, collect, stop, or dashboard delegated sessions"),
        (
            "/implement",
            "approve the saved plan and send its remaining steps to the implementation agent",
        ),
        ("/commands", "list the commands you have defined"),
        ("/sessions", "switch session; press / in the picker to filter by title, ID, or agent"),
        ("/open", "open a durable session directly by ID"),
        ("/tree", "browse sessions grouped by their fork lineage"),
        ("/search", "search message text and tool output across workspace sessions"),
        ("/check", "run a workspace check command through this session's shell policy"),
        ("/export", "write the current session transcript as Markdown or JSON"),
        ("/share", "write a redacted local HTML share artifact; use json for JSON"),
        ("/copy", "copy the latest assistant response to the system clipboard"),
        (
            "/voice",
            "show or change dictation/full voice mode; use the CLI for --verify diagnostics",
        ),
        ("/shell-egress", "view or set this session's interactive shell host:port allowlist"),
        ("/sandbox-mode", "view or set this session's sandbox mode per capability"),
        ("/policy", "show the session capability, network, and daemon policy summary"),
        ("/browser-network-mode", "set this session's browser network scope"),
        ("/rename", "rename this session"),
        ("/pin", "pin or unpin this session in the session list"),
        ("/fork", "copy this session and switch to the copy"),
        ("/checkpoint", "save tracked edits and untracked files as a workspace snapshot"),
        ("/checkpoints", "browse or apply a saved workspace snapshot"),
        ("/revert", "empty this session's transcript"),
        ("/undo", "take back the last revert"),
        ("/delete", "delete this session, after asking"),
        ("/compact", "summarise the transcript now"),
        (
            "/context",
            "estimate context, inspect the project manifest, previews, ignores, or instructions",
        ),
        ("/agents", "list and switch agents; create profiles and edit scoped permission rules"),
        ("/model", "switch models or manage saved /model profile aliases"),
        ("/models", "search catalog; refresh it or list configured local models"),
        ("/queue", "what is waiting to be said"),
        ("/stats", "show token categories, cache use, cost by model, and recent daily usage"),
        ("/diff", "read the last file this session changed"),
        (
            "/review",
            "review changes by turn, or run `/review agent` for a read-only subagent review",
        ),
        ("/mcp", "review MCP grants, revoke a saved grant, or reconnect a server"),
        ("/lsp", "show persistent language-server worker health"),
        ("/credentials", "manage ChatGPT Plan sign-in and scheduled-use consent"),
        ("/reload", "re-read config and reconnect MCP servers"),
        ("/theme", "cycle through the color themes"),
        ("/settings", "edit global or project configuration"),
        ("/prompts", "inspect and edit layered system and tool prompts"),
        ("/quit", "leave picogent"),
    ]
}

fn draw_settings(
    frame: &mut Frame,
    area: Rect,
    app: &App,
    runtime: Option<&crate::runtime::UiRuntime>,
    palette: &Palette,
) {
    let popup = sized_popup(area, 26, 10, 76);
    frame.render_widget(Clear, popup);
    let block = Block::default()
        .title(" Settings · config walk ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(palette.accent))
        .style(Style::default().bg(palette.popup).fg(palette.text));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    let area_name = match app.settings_area {
        crate::config_model::ConfigArea::System => "System (read-only)",
        crate::config_model::ConfigArea::Global => "User",
        crate::config_model::ConfigArea::Project => "Project",
    };
    let target = runtime
        .and_then(|r| {
            r.config_walk
                .lock()
                .ok()
                .map(|walk| walk.target_for(app.settings_area).display().to_string())
        })
        .unwrap_or_else(|| "config unavailable".into());
    let (model, agent) = runtime
        .and_then(|r| {
            r.config_walk.lock().ok().map(|walk| {
                (
                    walk.tree
                        .get("model")
                        .and_then(toml::Value::as_str)
                        .unwrap_or("(unset)")
                        .to_owned(),
                    walk.tree
                        .get("default_agent")
                        .and_then(toml::Value::as_str)
                        .unwrap_or("(unset)")
                        .to_owned(),
                )
            })
        })
        .unwrap_or_else(|| ("(unset)".into(), "(unset)".into()));
    let labels = [
        "Default model",
        "Default agent",
        "Theme",
        "Mouse capture",
        "Session sidebar",
        "Diff view",
        "Show reasoning",
        "Thinking expanded",
        "Animations",
        "Recent sessions",
        "Provider setup",
    ];
    let values = [
        model,
        agent,
        app.settings.theme.label().to_string(),
        on_off(app.settings.mouse).to_string(),
        (if app.settings.sidebar == crate::settings::Sidebar::Auto { "auto" } else { "hidden" })
            .to_string(),
        (match app.settings.diff_view {
            crate::settings::DiffView::Auto => "auto",
            crate::settings::DiffView::Unified => "unified",
            crate::settings::DiffView::Split => "split",
        })
        .to_string(),
        on_off(app.settings.show_thinking).to_string(),
        if app.settings.thinking_expanded { "expanded".into() } else { "collapsed".into() },
        on_off(app.settings.animations).to_string(),
        app.settings.sessions.to_string(),
        runtime
            .and_then(|runtime| {
                runtime.config_walk.lock().ok().map(|walk| {
                    walk.tree
                        .get("provider")
                        .and_then(toml::Value::as_table)
                        .map_or(0, toml::map::Map::len)
                        .to_string()
                        + " configured"
                })
            })
            .unwrap_or_else(|| "manage keys and endpoints".into()),
    ];
    let keys = [
        "model",
        "default_agent",
        "extensions.picogent.tui.theme_mode",
        "extensions.picogent.tui.mouse",
        "extensions.picogent.tui.sidebar",
        "extensions.picogent.tui.diff_view",
        "extensions.picogent.tui.show_thinking",
        "extensions.picogent.tui.thinking_expanded",
        "extensions.picogent.tui.animations",
        "extensions.picogent.tui.sessions",
        "provider",
    ];
    let items: Vec<ListItem> = labels
        .iter()
        .zip(values.iter())
        .zip(keys.iter())
        .enumerate()
        .map(|(index, ((label, value), key))| {
            let source = runtime
                .and_then(|r| {
                    r.config_walk
                        .lock()
                        .ok()
                        .and_then(|walk| walk.source_for(key).map(|p| p.display().to_string()))
                })
                .unwrap_or_else(|| "default".into());
            let marker = if index == app.settings_index { "›" } else { " " };
            ListItem::new(Line::from(vec![
                Span::styled(
                    format!("{marker} {label:<20}"),
                    Style::default()
                        .fg(if index == app.settings_index { palette.accent } else { palette.text })
                        .add_modifier(if index == app.settings_index {
                            Modifier::BOLD
                        } else {
                            Modifier::empty()
                        }),
                ),
                Span::styled(format!("{value:<12}"), Style::default().fg(palette.ok)),
                Span::styled(source.to_string(), Style::default().fg(palette.muted)),
            ]))
        })
        .collect();
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(12),
            Constraint::Min(2),
        ])
        .split(inner);
    frame.render_widget(
        Paragraph::new(format!("Area: {area_name}  ·  target config path (←/→ to scroll)"))
            .style(Style::default().fg(palette.text)),
        chunks[0],
    );
    let max_path_scroll = target.chars().count().saturating_sub(chunks[1].width as usize);
    frame.render_widget(
        Paragraph::new(target).style(Style::default().fg(palette.muted)).scroll((
            0,
            app.settings_path_scroll.min(max_path_scroll).min(u16::MAX as usize) as u16,
        )),
        chunks[1],
    );
    frame.render_widget(
        List::new(items).style(Style::default().bg(palette.popup).fg(palette.text)),
        chunks[2],
    );
    let help = if let Some(input) = &app.settings_input {
        format!("Value: {input} · Enter save · Esc cancel")
    } else if app.settings_notice.is_empty() {
        "↑↓ select · Enter edit · ←→ path · Tab scope · Esc close".to_string()
    } else {
        app.settings_notice.clone()
    };
    frame.render_widget(
        Paragraph::new(help)
            .style(Style::default().fg(if app.settings_notice.starts_with("Saved") {
                palette.ok
            } else {
                palette.muted
            }))
            .wrap(Wrap { trim: true }),
        chunks[3],
    );
}

fn draw_prompts(frame: &mut Frame, area: Rect, app: &App, palette: &Palette) {
    let popup = sized_popup(area, area.height.saturating_sub(2), 8, area.width.saturating_sub(6));
    frame.render_widget(Clear, popup);
    let block = Block::default()
        .title(" Prompts · effective layers ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(palette.accent))
        .style(Style::default().bg(palette.popup).fg(palette.text));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    let columns = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Length(30), Constraint::Min(40)])
        .split(inner);

    let keys = app.prompt_editor_keys();
    let items = keys
        .iter()
        .enumerate()
        .map(|(index, key)| {
            let marker = if index == app.prompts_index { "›" } else { " " };
            let label = if key == "system_overlay" {
                "system overlay".to_string()
            } else {
                key.strip_prefix("tool_overlays.").unwrap_or(key).to_string()
            };
            let source = ["administrator", "host", "user", "workspace"]
                .iter()
                .find(|layer| app.prompt_editor_layer_value(layer, key).is_some())
                .copied()
                .unwrap_or("default");
            ListItem::new(Line::from(vec![
                Span::styled(
                    format!("{marker} {label}"),
                    Style::default()
                        .fg(if index == app.prompts_index { palette.accent } else { palette.text })
                        .add_modifier(if index == app.prompts_index {
                            Modifier::BOLD
                        } else {
                            Modifier::empty()
                        }),
                ),
                Span::styled(format!("  {source}"), Style::default().fg(palette.muted)),
            ]))
        })
        .collect::<Vec<_>>();
    let list_block = Block::default().title(" Keys ").borders(Borders::RIGHT);
    frame.render_widget(List::new(items).block(list_block), columns[0]);

    let key = app.prompt_editor_selected_key().unwrap_or_else(|| "(none)".into());
    let scope = match app.prompts_area {
        crate::config_model::ConfigArea::Global => "user",
        crate::config_model::ConfigArea::Project => "workspace",
        crate::config_model::ConfigArea::System => "administrator",
    };
    let mut lines = vec![Line::from(vec![
        Span::styled(key.clone(), Style::default().fg(palette.accent).add_modifier(Modifier::BOLD)),
        Span::styled(format!("  edit scope: {scope}"), Style::default().fg(palette.muted)),
    ])];
    if let Some(input) = &app.prompts_input {
        lines.push(Line::from(Span::styled("Editing", Style::default().fg(palette.warn))));
        lines.extend(input.lines().map(|line| Line::from(format!("> {line}"))));
    } else if app.prompts_diff {
        lines.push(Line::from(Span::styled("Layer diff", Style::default().fg(palette.ok))));
        for layer in ["administrator", "host", "user", "workspace"] {
            let immutable = matches!(layer, "administrator" | "host");
            let label = if immutable { format!("{layer} · read-only") } else { layer.into() };
            lines.push(Line::from(Span::styled(
                label,
                Style::default().fg(if immutable { palette.warn } else { palette.muted }),
            )));
            let value =
                app.prompt_editor_layer_value(layer, &key).unwrap_or_else(|| "(unset)".into());
            let effective = app.prompt_editor_effective(&key).unwrap_or_default();
            let differs = value != effective;
            for line in value.lines() {
                lines.push(Line::from(Span::styled(
                    format!("{} {line}", if differs { "+" } else { " " }),
                    Style::default().fg(if immutable {
                        palette.muted
                    } else if differs {
                        palette.ok
                    } else {
                        palette.text
                    }),
                )));
            }
            if differs {
                for line in effective.lines() {
                    lines.push(Line::from(Span::styled(
                        format!("- {line}"),
                        Style::default().fg(palette.warn),
                    )));
                }
            }
        }
        lines.push(Line::from(Span::styled("effective", Style::default().fg(palette.accent))));
        for line in app.prompt_editor_effective(&key).unwrap_or_else(|| "(default)".into()).lines()
        {
            lines.push(Line::from(format!("  {line}")));
        }
    } else {
        lines.push(Line::from(Span::styled("Effective value", Style::default().fg(palette.ok))));
        for line in app.prompt_editor_effective(&key).unwrap_or_else(|| "(default)".into()).lines()
        {
            lines.push(Line::from(format!("  {line}")));
        }
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "Immutable layers",
            Style::default().fg(palette.warn).add_modifier(Modifier::BOLD),
        )));
        for layer in ["administrator", "host"] {
            let value =
                app.prompt_editor_layer_value(layer, &key).unwrap_or_else(|| "(unset)".into());
            lines.push(Line::from(format!("{layer} · read-only: {}", summarize_prompt(&value))));
        }
    }
    if let Some(notice) = (!app.prompts_notice.is_empty()).then_some(app.prompts_notice.as_str()) {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(notice, Style::default().fg(palette.muted))));
    }
    let help = if app.prompts_input.is_some() {
        "Enter save · Esc cancel"
    } else {
        "↑↓ select · u user · w workspace · e edit · r reset · d diff · Tab switch scope · Esc close"
    };
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(help, Style::default().fg(palette.muted))));
    frame.render_widget(
        Paragraph::new(lines)
            .block(Block::default().title(" Detail ").borders(Borders::LEFT))
            .wrap(Wrap { trim: false }),
        columns[1],
    );
}

fn summarize_prompt(value: &str) -> String {
    let first = value.lines().next().unwrap_or_default();
    if first.chars().count() > 56 {
        format!("{}…", first.chars().take(55).collect::<String>())
    } else {
        first.to_string()
    }
}

fn draw_provider_setup(
    frame: &mut Frame,
    area: Rect,
    app: &App,
    runtime: Option<&crate::runtime::UiRuntime>,
    palette: &Palette,
) {
    use crate::tui::providers::FIELDS;

    let setup = &app.provider_setup;
    let scope = match app.settings_area {
        crate::config_model::ConfigArea::System => "System config (read-only)",
        crate::config_model::ConfigArea::Global => "User config",
        crate::config_model::ConfigArea::Project => "Project config",
    };
    let popup = sized_popup(area, 28, 14, 92);
    frame.render_widget(Clear, popup);
    let title = if setup.form {
        format!(" Provider setup · {scope} ")
    } else {
        format!(" Add or edit a provider · {scope} ")
    };
    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_style(Style::default().fg(palette.accent))
        .style(Style::default().bg(palette.popup).fg(palette.text));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(8), Constraint::Length(3)])
        .split(inner);
    let path = runtime
        .and_then(|runtime| {
            runtime
                .config_walk
                .lock()
                .ok()
                .map(|walk| walk.target_for(app.settings_area).display().to_string())
        })
        .unwrap_or_else(|| "config path unavailable".into());
    frame.render_widget(
        Paragraph::new(format!("{scope} · {path}")).style(Style::default().fg(palette.muted)),
        chunks[0],
    );

    if setup.form {
        let items = FIELDS
            .iter()
            .enumerate()
            .map(|(index, label)| {
                let selected = index == setup.field;
                let value = if index == FIELDS.len() - 1 {
                    "write provider to config".to_string()
                } else if matches!(index, 4 | 5) {
                    let count = if selected && setup.input.is_some() {
                        setup.input.as_ref().map_or(0, |input| input.chars().count())
                    } else {
                        setup.draft.field(index).chars().count()
                    };
                    if count == 0 { "(none)".into() } else { "•".repeat(count) }
                } else if selected && setup.input.is_some() {
                    setup.input.clone().unwrap_or_default()
                } else {
                    setup.draft.field(index).to_string()
                };
                ListItem::new(Line::from(vec![
                    Span::styled(
                        format!("{} {:<22}", if selected { "›" } else { " " }, label),
                        Style::default()
                            .fg(if selected { palette.accent } else { palette.text })
                            .add_modifier(if selected {
                                Modifier::BOLD
                            } else {
                                Modifier::empty()
                            }),
                    ),
                    Span::styled(value, Style::default().fg(palette.ok)),
                ]))
            })
            .collect::<Vec<_>>();
        let mut state = ListState::default();
        state.select(Some(setup.field.min(items.len().saturating_sub(1))));
        frame.render_stateful_widget(
            List::new(items).style(Style::default().bg(palette.popup).fg(palette.text)),
            chunks[1],
            &mut state,
        );
        frame.render_widget(
            Paragraph::new(setup.notice.clone())
                .style(Style::default().fg(palette.muted))
                .wrap(Wrap { trim: true }),
            chunks[2],
        );
    } else {
        let (config, scoped_config) = runtime
            .and_then(|runtime| {
                runtime.config_walk.lock().ok().map(|walk| {
                    let target = walk.target_for(app.settings_area);
                    let scoped = walk
                        .layers
                        .iter()
                        .find(|layer| layer.path == target)
                        .map(|layer| crate::config_model::toml_json_value(&layer.values))
                        .unwrap_or(serde_json::Value::Null);
                    (crate::config_model::toml_json_value(&walk.tree), scoped)
                })
            })
            .unwrap_or((serde_json::Value::Null, serde_json::Value::Null));
        let choices = crate::tui::providers::choices(&config, &scoped_config);
        let items = choices
            .iter()
            .enumerate()
            .map(|(index, (_, label))| {
                let selected = index == setup.index;
                ListItem::new(Line::from(vec![
                    Span::styled(
                        if selected { "› " } else { "  " },
                        Style::default().fg(palette.accent),
                    ),
                    Span::styled(
                        label.clone(),
                        Style::default().fg(if selected { palette.text } else { palette.muted }),
                    ),
                ]))
            })
            .collect::<Vec<_>>();
        let mut state = ListState::default();
        state.select(Some(setup.index.min(items.len().saturating_sub(1))));
        frame.render_stateful_widget(
            List::new(items).style(Style::default().bg(palette.popup).fg(palette.text)),
            chunks[1],
            &mut state,
        );
        frame.render_widget(
            Paragraph::new(if setup.notice.is_empty() {
                "↑/↓ choose · Enter configure · Esc return to settings"
            } else {
                setup.notice.as_str()
            })
            .style(Style::default().fg(palette.muted)),
            chunks[2],
        );
    }
}

fn on_off(value: bool) -> &'static str {
    if value { "on" } else { "off" }
}

fn draw_config_recovery(frame: &mut Frame, area: Rect, app: &App, palette: &Palette) {
    let popup = sized_popup(area, 10, 8, 68);
    frame.render_widget(Clear, popup);
    let (path, key) = app
        .pending_config_edit
        .as_ref()
        .map(|edit| (edit.path.display().to_string(), edit.key.as_str()))
        .unwrap_or_else(|| ("unknown config file".into(), "unknown key"));
    let lines = vec![
        Line::from(Span::styled(
            "The selected config file disappeared",
            Style::default().fg(palette.warn).add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::raw("")),
        Line::from(path),
        Line::from(format!(
            "The startup copy is available. Restore it and apply the requested change to `{key}`?"
        )),
        Line::from(Span::raw("")),
        Line::from(vec![
            Span::styled(" y ", Style::default().fg(palette.accent).add_modifier(Modifier::BOLD)),
            Span::raw("restore and save    "),
            Span::styled(" n ", Style::default().fg(palette.muted).add_modifier(Modifier::BOLD)),
            Span::raw("cancel"),
        ]),
        Line::from(Span::styled(app.settings_notice.clone(), Style::default().fg(palette.muted))),
    ];
    let block = Block::default()
        .title(" Restore config? ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(palette.accent))
        .style(Style::default().bg(palette.popup).fg(palette.text));
    frame.render_widget(Paragraph::new(lines).block(block).wrap(Wrap { trim: true }), popup);
}

fn short(id: &str) -> String {
    if id.len() > 12 { format!("{}…", &id[..12]) } else { id.to_string() }
}

#[cfg(test)]
mod permission_policy_tests {
    use super::permission_policy_line;
    use crate::security_policy::{SandboxCapability, SandboxMode, SandboxSelection};
    use crate::tui::state::{Ask, SessionPolicySnapshot};
    use std::collections::BTreeMap;

    #[test]
    fn permission_popup_uses_cached_session_policy_when_event_has_no_metadata() {
        let mut modes = BTreeMap::new();
        modes.insert(
            SandboxCapability::Shell,
            SandboxSelection { mode: SandboxMode::Minimal, ..SandboxSelection::default() },
        );
        let ask = Ask {
            id: "ask".into(),
            action: "shell".into(),
            resources: vec!["echo hi".into()],
            message: None,
            source: None,
            metadata: None,
            policy: Some(SessionPolicySnapshot {
                sandbox_modes: modes,
                shell_egress: vec![neurust::tool::NetworkDestination {
                    host: "example.test".into(),
                    port: 443,
                }],
            }),
        };
        assert_eq!(
            permission_policy_line(&ask, Some("shell"), None, None),
            "  policy:    shell · sandbox minimal · egress example.test:443"
        );
    }

    #[test]
    fn permission_popup_prefers_authoritative_boundary_metadata() {
        let ask = Ask {
            id: "ask".into(),
            action: "shell".into(),
            resources: vec!["git status".into()],
            message: None,
            source: None,
            metadata: Some(serde_json::json!({
                "schema": neurust::permission::PERMISSION_REQUEST_METADATA_SCHEMA,
                "capability": "shell",
                "sandbox_mode": "secure",
                "network_scope": "brokered_destinations",
                "session_egress_allowlist": [{"host": "example.test", "port": 443}],
                "policy_generation": 7
            })),
            policy: None,
        };
        assert_eq!(
            permission_policy_line(
                &ask,
                Some("shell"),
                Some("secure"),
                Some("brokered_destinations")
            ),
            "  policy:    shell · sandbox secure · network brokered_destinations · egress example.test:443"
        );
    }

    #[test]
    fn permission_popup_ignores_unversioned_boundary_metadata() {
        let ask = Ask {
            id: "ask".into(),
            action: "shell".into(),
            resources: vec!["echo hi".into()],
            message: None,
            source: None,
            metadata: Some(serde_json::json!({
                "capability": "browser",
                "sandbox_mode": "off",
                "network_scope": "unrestricted"
            })),
            policy: None,
        };
        assert!(super::permission_boundary_metadata(&ask).is_none());
        assert_eq!(super::permission_capability(&ask).as_deref(), Some("shell"));
    }
}
