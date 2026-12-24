//! TUI settings must arrive from a config file and reach behaviour.
//!
//! Every `tui.*` field was parsed, validated, serialised and then dropped: the
//! runtime loaded the config, wired the store and the MCP servers from it, and
//! let it go. A test that set `app.settings` directly would have kept passing if
//! that were undone, so every test here writes a `picogent.toml` and lets the
//! runtime read it — the same path a user's setting takes.
//!
//! `include!`d into every suite, so each binary gets its own copy and most of
//! the helpers are unused in any one of them.
#![allow(dead_code)]

mod support {
    include!("support/mod.rs");
}

use picogent_tui::settings::Sidebar;
use picogent_tui::tui::state::{ModeKind, Row, Theme};
use serde_json::json;
use support::harness_with_config;

/// A terminal resize, built rather than waited for.
///
/// The whole point of `handle_event` being callable is that no test can produce a
/// real `Event::Resize` without a real terminal behind it.
fn resize(width: u16, height: u16) -> crossterm::event::Event {
    crossterm::event::Event::Resize(width, height)
}

fn event(kind: &str, data: serde_json::Value) -> neurust::bus::Event {
    neurust::bus::Event {
        id: "evt_1".into(),
        created: 0,
        kind: kind.to_string(),
        session_id: Some("ses_test".to_string()),
        data,
        seq: None,
        durable: false,
    }
}

#[test]
fn a_configured_theme_reaches_the_app() {
    let harness = harness_with_config(
        r#"model = 'anthropic/claude-sonnet-4-6'

[extensions.picogent.tui]
theme = 'light'"#,
    );
    let app = harness.app();
    assert_eq!(app.theme, Theme::Light);
    assert_eq!(app.settings.theme, Theme::Light);
}

#[test]
fn theme_mode_overrides_theme() {
    let harness = harness_with_config(
        r#"model = 'anthropic/claude-sonnet-4-6'

[extensions.picogent.tui]
theme = 'dark'
theme_mode = 'light'"#,
    );
    assert_eq!(harness.app().theme, Theme::Light);
}

#[test]
fn the_theme_setting_is_host_scoped() {
    let harness = harness_with_config(
        r#"model = 'anthropic/claude-sonnet-4-6'

[extensions.picogent.tui]
theme = 'light'
sidebar = 'auto'"#,
    );
    assert_eq!(harness.app().theme, Theme::Light);
}

/// The default is unchanged: nothing configured, dark, as before.
#[test]
fn the_default_is_unchanged() {
    let harness = harness_with_config(r#"model = 'anthropic/claude-sonnet-4-6'"#);
    let app = harness.app();
    assert_eq!(app.theme, Theme::Dark);
    assert_eq!(app.settings.sidebar, Sidebar::Auto);
    assert!(app.settings.show_thinking);
}

/// A setting that does not parse must be named, not swallowed.
///
/// The failure mode of a settings file is a value that validates and does
/// nothing; the user then cannot tell which line is wrong.
#[test]
fn a_bad_value_is_reported_rather_than_swallowed() {
    let harness = harness_with_config(
        r#"model = 'anthropic/claude-sonnet-4-6'

[extensions.picogent.tui]
theme = 'neon'
sidebar = 'narrow'"#,
    );
    let problems = &harness.runtime.settings_problems;
    assert_eq!(problems.len(), 2, "both bad values must be named: {problems:?}");
    assert!(problems[0].contains("neon"), "{problems:?}");
    assert!(problems[1].contains("narrow"), "{problems:?}");
}

/// `show_thinking: false` must remove the rows, not merely hide them.
///
/// Asserted on `rows` rather than on the rendered frame, so the check is about
/// the setting being honoured rather than about how a row is drawn.
#[test]
fn reasoning_is_omitted_when_thinking_is_off() {
    let harness = harness_with_config(
        r#"model = 'anthropic/claude-sonnet-4-6'

[extensions.picogent.tui]
show_thinking = false"#,
    );
    let mut app = harness.app();
    app.session_id = Some("ses_test".into());

    app.on_event(
        &harness.runtime,
        &event("session.reasoning.delta", json!({"delta": "weighing the options"})),
    );
    assert!(
        !app.rows.iter().any(|row| matches!(row, Row::Reasoning { .. })),
        "a reasoning row exists with show_thinking off: {:?}",
        app.rows
    );
}

/// The same events must produce a row when the setting is on, so the test above
/// is about the setting and not about the event kind being ignored.
#[test]
fn reasoning_appears_when_thinking_is_on() {
    let harness = harness_with_config(
        r#"model = 'anthropic/claude-sonnet-4-6'

[extensions.picogent.tui]
show_thinking = true"#,
    );
    let mut app = harness.app();
    app.session_id = Some("ses_test".into());

    app.on_event(
        &harness.runtime,
        &event("session.reasoning.delta", json!({"delta": "weighing the options"})),
    );
    assert!(
        app.rows.iter().any(|row| matches!(row, Row::Reasoning { .. })),
        "no reasoning row with show_thinking on: {:?}",
        app.rows
    );
}

#[test]
fn a_hidden_sidebar_does_not_open() {
    let harness = harness_with_config(
        r#"model = 'anthropic/claude-sonnet-4-6'

[extensions.picogent.tui]
sidebar = 'hidden'"#,
    );
    let mut app = harness.app();
    assert_eq!(app.settings.sidebar, Sidebar::Hidden);
    app.show_sessions(&harness.runtime);
    assert!(!app.in_mode(ModeKind::Sessions), "the session panel opened with sidebar hidden");
    assert!(
        app.status.contains("hidden"),
        "the user must be told why the panel did not open: {:?}",
        app.status
    );
}

#[test]
fn an_auto_sidebar_still_opens() {
    let harness = harness_with_config(
        r#"model = 'anthropic/claude-sonnet-4-6'

[extensions.picogent.tui]
sidebar = 'auto'"#,
    );
    let mut app = harness.app();
    app.show_sessions(&harness.runtime);
    assert!(app.in_mode(ModeKind::Sessions), "the session panel must still open by default");
}

#[test]
fn the_session_count_is_configurable() {
    let harness = harness_with_config(
        r#"model = 'anthropic/claude-sonnet-4-6'

[extensions.picogent.tui]
sessions = 3"#,
    );
    assert_eq!(harness.app().settings.sessions, 3);
    assert!(harness.app().sessions.len() <= 3, "more sessions were loaded than configured");
}

#[test]
fn mouse_capture_is_configurable() {
    let off = harness_with_config(
        r#"model = 'anthropic/claude-sonnet-4-6'

[extensions.picogent.tui]
mouse = false"#,
    );
    assert!(!off.app().settings.mouse);
    let on = harness_with_config(
        r#"model = 'anthropic/claude-sonnet-4-6'

[extensions.picogent.tui]
mouse = true"#,
    );
    assert!(on.app().settings.mouse);
}

/// The diff view must show what a call actually changed.
///
/// `edit` and `write` both record `before` and `after` in their metadata and the
/// part carries it durably, so the text was always available -- a file edit
/// reported itself as "Updated src/main.rs (4 bytes)", which is true and says
/// nothing about what changed.
#[test]
fn an_edit_rows_change_is_available_to_the_diff_view() {
    let harness = harness_with_config(r#"model = 'anthropic/claude-sonnet-4-6'"#);
    let mut app = harness.app();
    app.session_id = Some("ses_test".into());
    app.upsert_tool_public(
        "call_1",
        "write",
        "completed",
        "Updated src/main.rs",
        false,
        Some(&json!({
            "path": "src/main.rs",
            "before": "fn main() {\n    println!(\"old\");\n}\n",
            "after": "fn main() {\n    println!(\"new\");\n}\n",
        })),
    );

    let row = app.rows.iter().find(|row| matches!(row, picogent_tui::tui::state::Row::Tool { .. }));
    let row = row.expect("a tool row");
    match row {
        picogent_tui::tui::state::Row::Tool { diff, diff_path, .. } => {
            let body = diff.as_ref().expect("the diff must be rendered");
            assert!(body.contains("-") && body.contains("+"), "no +/- markers: {body}");
            assert!(body.contains("old"), "the removed line is missing: {body}");
            assert!(body.contains("new"), "the added line is missing: {body}");
            assert_eq!(diff_path.as_deref(), Some("src/main.rs"));
        }
        other => panic!("not a tool row: {other:?}"),
    }

    app.show_diff();
    let open = app.diff().expect("the diff view opened");
    assert_eq!(open.path, "src/main.rs");
    assert!(open.body.contains("new"), "the open diff is empty: {}", open.body);
}

/// A tool with no `before`/`after` gets no diff rather than a diff of nothing.
///
/// Showing one would read as "nothing changed", which is a different claim.
#[test]
fn a_tool_without_a_recorded_change_gets_no_diff() {
    let harness = harness_with_config(r#"model = 'anthropic/claude-sonnet-4-6'"#);
    let mut app = harness.app();
    app.session_id = Some("ses_test".into());
    app.upsert_tool_public("call_1", "read", "completed", "file contents", false, None);
    app.show_diff();
    assert!(app.diff().is_none(), "a read produced a diff: {:?}", app.diff());
    assert!(app.status.contains("no file changes"), "the user must be told why: {:?}", app.status);
}

/// `diff_view` chooses the layout, and an unknown value is reported.
#[test]
fn the_configured_diff_view_is_honoured() {
    // `auto` is a decision about the terminal, so it is asserted separately below
    // where a width is named. Here, the two explicit choices.
    for (configured, expect_split) in [("unified", false), ("split", true)] {
        let harness = harness_with_config(&format!(
            r#"model = 'anthropic/claude-sonnet-4-6'

[extensions.picogent.tui]
diff_view = '{configured}'"#
        ));
        assert_eq!(
            harness.app().settings.diff_view.resolve(120).is_split(),
            expect_split,
            "diff_view {configured} at 120 columns"
        );
    }
    // Auto follows the terminal: a split view needs room for two columns.
    let harness = harness_with_config(r#"model = 'anthropic/claude-sonnet-4-6'"#);
    let view = harness.app().settings.diff_view;
    assert!(!view.resolve(60).is_split(), "a narrow terminal should get a unified diff");
    assert!(view.resolve(140).is_split(), "a wide terminal should get a split diff");
}

#[test]
fn an_unknown_diff_view_is_reported() {
    let harness = harness_with_config(
        r#"model = 'anthropic/claude-sonnet-4-6'

[extensions.picogent.tui]
diff_view = 'sideways'"#,
    );
    assert!(
        harness.runtime.settings_problems.iter().any(|p| p.contains("sideways")),
        "{:?}",
        harness.runtime.settings_problems
    );
}

/// DEFECT (fixed) — resizing re-renders the open diff at the real width.
///
/// `App::rerender_diff` existed, was correct, and was never called: `Event::Resize`
/// only set `dirty = true`. So with `diff_view: auto` the layout was resolved
/// against the width the diff happened to open at and then kept it, through every
/// later resize. A diff fitted to the wrong width is a diff the reader cannot
/// trust — it either wastes half the screen or clips.
///
/// Asserted by driving `handle_event` — the dispatch the event loop actually
/// calls — rather than `rerender_diff`, which is what the bug was. A test on the
/// function would have passed the whole time the function was unreachable.
///
/// It is deliberately not `handle_event` → `on_resize` → `rerender_diff` either.
/// That version was written first and mutation-checking rejected it: deleting the
/// `on_resize` call from `handle_event` left every test green, because the test
/// called `on_resize` directly and so never covered the arm that was broken.
#[test]
fn resizing_the_terminal_rerenders_the_open_diff() {
    let harness = harness_with_config(r#"model = 'anthropic/claude-sonnet-4-6'"#);
    let mut app = harness.app();
    app.session_id = Some("ses_test".into());
    app.upsert_tool_public(
        "call_1",
        "write",
        "completed",
        "Updated src/main.rs",
        false,
        Some(&json!({
            "path": "src/main.rs",
            "before": "fn main() {\n    println!(\"old\");\n}\n",
            "after": "fn main() {\n    println!(\"new\");\n}\n",
        })),
    );
    app.show_diff();

    // `auto` is unified below 100 columns and split at or above it, so the two
    // renders differ in shape rather than only in width.
    let redrew = picogent_tui::tui::loop_::handle_event(
        &mut app,
        &harness.runtime,
        harness.tokio.handle(),
        resize(60, 40),
    );
    assert!(redrew, "a resize changes the layout, so it must ask for a redraw");
    let narrow = app.diff().expect("still open").body.clone();
    let redrew = picogent_tui::tui::loop_::handle_event(
        &mut app,
        &harness.runtime,
        harness.tokio.handle(),
        resize(160, 40),
    );
    assert!(redrew, "and again on the way up");
    let wide = app.diff().expect("still open").body.clone();

    assert_ne!(
        narrow, wide,
        "a resize must change a diff whose layout is width-dependent:\n{narrow}\n---\n{wide}"
    );
    assert!(
        app.settings.diff_view.resolve(160).is_split(),
        "160 columns should resolve to split, so the re-render should have split"
    );
    assert!(wide.contains("old") && wide.contains("new"), "the re-render lost content:\n{wide}");
}

/// A resize with no diff open does nothing.
///
/// The other direction of the same wiring: a resize must not reach past a closed
/// mode into whatever used to be there.
#[test]
fn resizing_with_no_diff_open_is_harmless() {
    let harness = harness_with_config(r#"model = 'anthropic/claude-sonnet-4-6'"#);
    let mut app = harness.app();
    app.rows.push(Row::Notice { text: "hello".into() });
    for width in [40, 200] {
        let redrew = picogent_tui::tui::loop_::handle_event(
            &mut app,
            &harness.runtime,
            harness.tokio.handle(),
            resize(width, 24),
        );
        assert!(redrew, "the layout still changed at {width} columns");
    }
    assert!(app.diff().is_none(), "a resize invented a diff");
    assert_eq!(app.rows.len(), 1, "a resize disturbed the transcript");
}
