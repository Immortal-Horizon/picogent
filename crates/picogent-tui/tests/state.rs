//! TUI state tests.
//!
//! The view is derived entirely from store rows and bus events, so it can be
//! driven headlessly — no terminal required.
#![allow(dead_code)]

use serde_json::json;

mod support {
    include!("support/mod.rs");
}

use support::harness;

/// A stream of events must become a readable transcript.
#[test]
fn text_deltas_accumulate_into_one_row() {
    let harness = harness();
    let mut app = harness.app();
    app.session_id = Some("ses_test".into());

    app.on_event(&harness.runtime, &event("session.step.started", json!({"assistantMessageID": "msg_1"})));
    app.on_event(&harness.runtime, &event("session.text.delta", json!({"delta": "Hello "})));
    app.on_event(&harness.runtime, &event("session.text.delta", json!({"delta": "world"})));

    let text: Vec<String> = app
        .rows
        .iter()
        .filter_map(|row| match row {
            picogent_tui::state::Row::Assistant { text } => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(text, vec!["Hello world".to_string()], "deltas must not become separate rows");
}

/// A tool call appears once and then transitions in place.
#[test]
fn tool_rows_transition_instead_of_duplicating() {
    let harness = harness();
    let mut app = harness.app();
    app.session_id = Some("ses_test".into());

    app.on_event(&harness.runtime, &event("session.tool.called", json!({"id": "call_1", "name": "read"})));
    app.on_event(
        &harness.runtime,
        &event(
            "message.part.updated",
            json!({"id": "prt_1", "tool_call_id": "call_1", "tool_name": "read", "tool_status": "completed", "tool_output": "file body"}),
        ),
    );
    app.on_event(
        &harness.runtime,
        &event(
            "message.part.updated",
            json!({"id": "prt_1", "tool_call_id": "call_1", "tool_name": "read", "tool_status": "error", "tool_error": "boom"}),
        ),
    );

    let tools: Vec<_> = app
        .rows
        .iter()
        .filter(|row| matches!(row, picogent_tui::state::Row::Tool { .. }))
        .collect();
    assert_eq!(tools.len(), 1, "one tool call must produce one row");
    match tools[0] {
        picogent_tui::state::Row::Tool { status, detail, failed, .. } => {
            assert_eq!(status, "error");
            assert_eq!(detail, "boom");
            assert!(failed, "a failure must be marked");
        }
        other => panic!("unexpected row {other:?}"),
    }
}

/// A permission request must surface as a question, not be dropped.
#[test]
fn permission_requests_surface_for_answering() {
    let harness = harness();
    let mut app = harness.app();
    app.session_id = Some("ses_test".into());

    app.on_event(
        &harness.runtime,
        &event(
            "permission.asked",
            json!({"id": "per_1", "action": "shell", "resources": ["rm -rf /"]}),
        ),
    );

    let ask = app.ask.as_ref().expect("the request must be captured");
    assert_eq!(ask.id, "per_1");
    assert_eq!(ask.action, "shell");
    assert_eq!(ask.resources, vec!["rm -rf /".to_string()]);
}

/// Events for another session must not leak into this view.
#[test]
fn other_sessions_events_are_ignored() {
    let harness = harness();
    let mut app = harness.app();
    app.session_id = Some("ses_mine".into());

    app.on_event(
        &harness.runtime,
        &event_with_session("ses_other", "session.text.delta", json!({"delta": "not mine"})),
    );
    app.on_event(
        &harness.runtime,
        &event_with_session("ses_mine", "session.step.started", json!({"assistantMessageID": "msg_1"})),
    );
    app.on_event(
        &harness.runtime,
        &event_with_session("ses_mine", "session.text.delta", json!({"delta": "mine"})),
    );

    let text: Vec<String> = app
        .rows
        .iter()
        .filter_map(|row| match row {
            picogent_tui::state::Row::Assistant { text } => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(text, vec!["mine".to_string()]);
}

/// Completion must clear the running flag and record the failure.
#[test]
fn terminal_events_finish_the_turn() {
    let harness = harness();
    let mut app = harness.app();
    app.session_id = Some("ses_test".into());

    app.on_event(&harness.runtime, &event("session.execution.started", json!({})));
    assert!(app.running, "the turn should be marked running");

    app.on_event(&harness.runtime, &event("session.execution.failed", json!({"error": "nope"})));
    assert!(!app.running, "a terminal event must clear running");
    assert!(app.rows.iter().any(|row| matches!(
        row,
        picogent_tui::state::Row::Notice { text } if text == "nope"
    )));
}

/// Scrolling must stay inside the transcript.
#[test]
fn scrolling_is_clamped_to_the_transcript() {
    let harness = harness();
    let mut app = harness.app();
    app.session_id = Some("ses_test".into());
    app.viewport = 2;

    app.on_event(&harness.runtime, &event("session.step.started", json!({"assistantMessageID": "m1"})));
    app.on_event(&harness.runtime, &event("session.text.delta", json!({"delta": "a"})));
    app.on_event(&harness.runtime, &event("session.execution.started", json!({})));
    app.on_event(&harness.runtime, &event("session.step.started", json!({"assistantMessageID": "m2"})));
    app.on_event(&harness.runtime, &event("session.text.delta", json!({"delta": "b"})));
    app.on_event(&harness.runtime, &event("session.execution.started", json!({})));
    app.on_event(&harness.runtime, &event("session.step.started", json!({"assistantMessageID": "m3"})));
    app.on_event(&harness.runtime, &event("session.text.delta", json!({"delta": "c"})));

    app.scroll_by(-1000);
    assert_eq!(app.scroll, 0, "cannot scroll above the first row");

    app.scroll_by(1000);
    assert!(app.scroll <= app.rows.len(), "cannot scroll past the last row");
}

/// The palette previously advertised `/delete`, `/export`, `/attach`,
/// `/provider` and `/diff`, none of which did anything. Every entry must be
/// handled by the command dispatcher.
#[test]
fn every_palette_command_is_implemented() {
    for (command, _) in picogent_tui::ui::palette_entries() {
        let known = matches!(
            command,
            "/new" | "/interrupt" | "/sessions" | "/reload" | "/theme" | "/quit"
        );
        assert!(known, "palette entry `{command}` is not implemented");
    }
}

fn event(kind: &str, data: serde_json::Value) -> picogent_core::bus::Event {
    event_with_session("ses_test", kind, data)
}

fn event_with_session(
    session: &str,
    kind: &str,
    data: serde_json::Value,
) -> picogent_core::bus::Event {
    picogent_core::bus::Event {
        id: "evt_1".into(),
        created: 0,
        kind: kind.to_string(),
        session_id: Some(session.to_string()),
        data,
        seq: None,
        durable: false,
    }
}
