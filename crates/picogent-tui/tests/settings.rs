//! TUI settings must arrive from a config file and reach behaviour.
//!
//! Every `tui.*` field was parsed, validated, serialised and then dropped: the
//! runtime loaded the config, wired the store and the MCP servers from it, and
//! let it go. A test that set `app.settings` directly would have kept passing if
//! that were undone, so every test here writes a `picogent.json` and lets the
//! runtime read it — the same path a user's setting takes.
//!
//! `include!`d into every suite, so each binary gets its own copy and most of
//! the helpers are unused in any one of them.
#![allow(dead_code)]

mod support {
    include!("support/mod.rs");
}

use picogent_tui::settings::Sidebar;
use picogent_tui::state::{Row, Theme};
use serde_json::json;
use support::harness_with_config;

fn event(kind: &str, data: serde_json::Value) -> picogent_core::bus::Event {
    picogent_core::bus::Event {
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
    let harness =
        harness_with_config(r#"{"model":"anthropic/claude-sonnet-4-6","tui":{"theme":"light"}}"#);
    let app = harness.app();
    assert_eq!(app.theme, Theme::Light);
    assert_eq!(app.settings.theme, Theme::Light);
}

#[test]
fn theme_mode_overrides_theme() {
    let harness = harness_with_config(
        r#"{"model":"anthropic/claude-sonnet-4-6","tui":{"theme":"dark","themeMode":"light"}}"#,
    );
    assert_eq!(harness.app().theme, Theme::Light);
}

#[test]
fn the_top_level_theme_is_honoured() {
    let harness = harness_with_config(
        r#"{"model":"anthropic/claude-sonnet-4-6","theme":"light","tui":{"sidebar":"auto"}}"#,
    );
    assert_eq!(harness.app().theme, Theme::Light);
}

/// The default is unchanged: nothing configured, dark, as before.
#[test]
fn the_default_is_unchanged() {
    let harness = harness_with_config(r#"{"model":"anthropic/claude-sonnet-4-6"}"#);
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
        r#"{"model":"anthropic/claude-sonnet-4-6","tui":{"theme":"neon","sidebar":"narrow"}}"#,
    );
    let problems = &harness.runtime.settings_problems;
    assert_eq!(problems.len(), 2, "both bad values must be named: {problems:?}");
    assert!(problems[0].contains("neon"), "{problems:?}");
    assert!(problems[1].contains("narrow"), "{problems:?}");
}

/// `showThinking: false` must remove the rows, not merely hide them.
///
/// Asserted on `rows` rather than on the rendered frame, so the check is about
/// the setting being honoured rather than about how a row is drawn.
#[test]
fn reasoning_is_omitted_when_thinking_is_off() {
    let harness = harness_with_config(
        r#"{"model":"anthropic/claude-sonnet-4-6","tui":{"showThinking":false}}"#,
    );
    let mut app = harness.app();
    app.session_id = Some("ses_test".into());

    app.on_event(
        &harness.runtime,
        &event("session.reasoning.delta", json!({"delta": "weighing the options"})),
    );
    assert!(
        !app.rows.iter().any(|row| matches!(row, Row::Reasoning { .. })),
        "a reasoning row exists with showThinking off: {:?}",
        app.rows
    );
}

/// The same events must produce a row when the setting is on, so the test above
/// is about the setting and not about the event kind being ignored.
#[test]
fn reasoning_appears_when_thinking_is_on() {
    let harness = harness_with_config(
        r#"{"model":"anthropic/claude-sonnet-4-6","tui":{"showThinking":true}}"#,
    );
    let mut app = harness.app();
    app.session_id = Some("ses_test".into());

    app.on_event(
        &harness.runtime,
        &event("session.reasoning.delta", json!({"delta": "weighing the options"})),
    );
    assert!(
        app.rows.iter().any(|row| matches!(row, Row::Reasoning { .. })),
        "no reasoning row with showThinking on: {:?}",
        app.rows
    );
}

#[test]
fn a_hidden_sidebar_does_not_open() {
    let harness = harness_with_config(
        r#"{"model":"anthropic/claude-sonnet-4-6","tui":{"sidebar":"hidden"}}"#,
    );
    let mut app = harness.app();
    assert_eq!(app.settings.sidebar, Sidebar::Hidden);
    app.show_sessions();
    assert!(!app.show_sessions, "the session panel opened with sidebar hidden");
    assert!(
        app.status.contains("hidden"),
        "the user must be told why the panel did not open: {:?}",
        app.status
    );
}

#[test]
fn an_auto_sidebar_still_opens() {
    let harness =
        harness_with_config(r#"{"model":"anthropic/claude-sonnet-4-6","tui":{"sidebar":"auto"}}"#);
    let mut app = harness.app();
    app.show_sessions();
    assert!(app.show_sessions, "the session panel must still open by default");
}

#[test]
fn the_session_count_is_configurable() {
    let harness =
        harness_with_config(r#"{"model":"anthropic/claude-sonnet-4-6","tui":{"sessions":3}}"#);
    assert_eq!(harness.app().settings.sessions, 3);
    assert!(harness.app().sessions.len() <= 3, "more sessions were loaded than configured");
}

#[test]
fn mouse_capture_is_configurable() {
    let off =
        harness_with_config(r#"{"model":"anthropic/claude-sonnet-4-6","tui":{"mouse":false}}"#);
    assert!(!off.app().settings.mouse);
    let on = harness_with_config(r#"{"model":"anthropic/claude-sonnet-4-6","tui":{"mouse":true}}"#);
    assert!(on.app().settings.mouse);
}
