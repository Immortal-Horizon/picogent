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

    app.on_event(
        &harness.runtime,
        &event("session.step.started", json!({"assistantMessageID": "msg_1"})),
    );
    app.on_event(&harness.runtime, &event("session.text.delta", json!({"delta": "Hello "})));
    app.on_event(&harness.runtime, &event("session.text.delta", json!({"delta": "world"})));

    let text: Vec<String> = app
        .rows
        .iter()
        .filter_map(|row| match row {
            picogent::tui::state::Row::Assistant { text, .. } => Some(text.clone()),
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

    app.on_event(
        &harness.runtime,
        &event("session.tool.called", json!({"id": "call_1", "name": "read"})),
    );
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
        .filter(|row| matches!(row, picogent::tui::state::Row::Tool { .. }))
        .collect();
    assert_eq!(tools.len(), 1, "one tool call must produce one row");
    match tools[0] {
        picogent::tui::state::Row::Tool { status, detail, failed, .. } => {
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
        &event_with_session(
            "ses_mine",
            "session.step.started",
            json!({"assistantMessageID": "msg_1"}),
        ),
    );
    app.on_event(
        &harness.runtime,
        &event_with_session("ses_mine", "session.text.delta", json!({"delta": "mine"})),
    );

    let text: Vec<String> = app
        .rows
        .iter()
        .filter_map(|row| match row {
            picogent::tui::state::Row::Assistant { text, .. } => Some(text.clone()),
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
    assert!(app.running(), "the turn should be marked running");

    app.on_event(&harness.runtime, &event("session.execution.failed", json!({"error": "nope"})));
    assert!(!app.running(), "a terminal event must clear running");
    assert!(app.rows.iter().any(|row| matches!(
        row,
        picogent::tui::state::Row::Notice { text } if text == "nope"
    )));
}

/// Scrolling must stay inside the transcript.
#[test]
fn scrolling_is_clamped_to_the_transcript() {
    let harness = harness();
    let mut app = harness.app();
    app.session_id = Some("ses_test".into());
    app.viewport = 2;

    app.on_event(
        &harness.runtime,
        &event("session.step.started", json!({"assistantMessageID": "m1"})),
    );
    app.on_event(&harness.runtime, &event("session.text.delta", json!({"delta": "a"})));
    app.on_event(&harness.runtime, &event("session.execution.started", json!({})));
    app.on_event(
        &harness.runtime,
        &event("session.step.started", json!({"assistantMessageID": "m2"})),
    );
    app.on_event(&harness.runtime, &event("session.text.delta", json!({"delta": "b"})));
    app.on_event(&harness.runtime, &event("session.execution.started", json!({})));
    app.on_event(
        &harness.runtime,
        &event("session.step.started", json!({"assistantMessageID": "m3"})),
    );
    app.on_event(&harness.runtime, &event("session.text.delta", json!({"delta": "c"})));

    app.scroll_by(-1000);
    assert_eq!(app.scroll, 0, "cannot scroll above the first row");

    app.scroll_by(1000);
    assert!(app.scroll <= app.rows.len(), "cannot scroll past the last row");
}

/// The palette previously advertised `/delete`, `/export`, `/attach`,
/// `/provider` and `/diff`, none of which did anything.
///
/// Checked by *running* each command rather than by comparing against a list of
/// names: a second list drifts from the dispatcher the moment someone adds a
/// command and forgets the list, which is the same failure in a harder-to-spot
/// form. An unimplemented command says so, and that is what is asserted.
#[test]
fn every_palette_command_is_implemented() {
    let harness = harness();
    let tokio = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("tokio");
    let handle = tokio.handle().clone();
    let mut app = harness.app();

    for (command, _) in picogent::tui::ui::palette_entries() {
        // Clear first rather than slicing: `/new` and `/revert` *remove* rows,
        // so "the rows this command appended" is not a range.
        app.rows.clear();
        app.command(&harness.runtime, &handle, command);
        let said: Vec<String> = app
            .rows
            .iter()
            .filter_map(|row| match row {
                picogent::tui::state::Row::Notice { text } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert!(
            !said.iter().any(|text| text.contains("unknown command")),
            "palette entry `{command}` is not implemented: {said:?}"
        );
    }
}

/// `/rename` takes an argument, so the bare palette entry exercises only the
/// usage message. This is the one that proves the rename actually lands.
#[test]
fn rename_from_the_palette_actually_renames() {
    let harness = harness();
    let tokio = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("tokio");
    let handle = tokio.handle().clone();
    let mut app = harness.app();
    // A fresh store has no sessions, and the app opens on the newest one.
    app.new_session(&harness.runtime, &handle);
    let session = app.session_id.clone().expect("a session was just created");

    app.command(&harness.runtime, &handle, "/rename the name I typed");

    let stored = harness.runtime.store.session(&session).expect("read").expect("a session");
    assert_eq!(
        stored.title.as_deref(),
        Some("the name I typed"),
        "the palette rename did not land"
    );
}

/// Every palette command must tolerate having no session open. A command that
/// panics because `session_id` is `None` turns a fresh window into a crash.
#[test]
fn palette_commands_survive_an_empty_app() {
    let harness = harness();
    let tokio = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("tokio");
    let handle = tokio.handle().clone();
    let mut app = harness.app();
    app.session_id = None;
    app.rows.clear();

    for (command, _) in picogent::tui::ui::palette_entries() {
        app.command(&harness.runtime, &handle, command);
    }
    assert!(app.should_quit, "/quit should still work with no session open");
}

fn event(kind: &str, data: serde_json::Value) -> neurust::bus::Event {
    event_with_session("ses_test", kind, data)
}

fn event_with_session(session: &str, kind: &str, data: serde_json::Value) -> neurust::bus::Event {
    neurust::bus::Event {
        id: "evt_1".into(),
        created: 0,
        kind: kind.to_string(),
        session_id: Some(session.to_string()),
        data,
        seq: None,
        durable: false,
    }
}

/// A step that spent nothing should not print a row of zeroes, and
/// one that spent something should print all three of what it cost.
#[test]
fn a_step_reports_tokens_time_and_cost() {
    let harness = harness();
    let mut app = harness.app();
    // `on_event` drops anything not addressed to the open session, and a fresh
    // harness has none — without this the guard under test would silently pass.
    app.session_id = Some("ses_test".to_string());
    app.on_event(
        &harness.runtime,
        &event(
            "session.step.ended",
            serde_json::json!({
                "assistantMessageID": "msg_1",
                "tokens": {"input": 1200, "output": 300, "reasoning": 50, "cacheRead": 900},
                "cost": 0.0175,
                "durationMs": 4200,
            }),
        ),
    );

    let row = app.rows.last().expect("a step row");
    let picogent::tui::state::Row::Step { text, tokens, cost, duration_ms } = row else {
        panic!("expected a Step row, got {row:?}");
    };
    assert_eq!(*tokens, 1550);
    assert_eq!(*duration_ms, 4200);
    assert!((*cost - 0.0175).abs() < 1e-9);
    assert!(text.contains("1550 tokens"), "{text}");
    assert!(text.contains("4.2s"), "{text}");
    assert!(text.contains("900 cached"), "{text}");
    assert!(text.contains("50 reasoning"), "{text}");
    assert!(text.contains("$0.0175"), "{text}");
}

/// The totals on screen fold the per-step numbers. A status bar that has to be
/// re-derived by hand is a number nobody checks.
#[test]
fn step_totals_accumulate() {
    let harness = harness();
    let mut app = harness.app();
    app.session_id = Some("ses_test".to_string());
    for _ in 0..3 {
        app.on_event(
            &harness.runtime,
            &event(
                "session.step.ended",
                serde_json::json!({
                    "assistantMessageID": "msg_1",
                    "tokens": {"input": 100, "output": 50, "reasoning": 0, "cacheRead": 10},
                    "cost": 0.01,
                    "durationMs": 1000,
                }),
            ),
        );
    }
    assert_eq!(app.spent.steps, 3);
    assert_eq!(app.spent.tokens, 450);
    assert_eq!(app.spent.cached, 30);
    assert!((app.spent.cost - 0.03).abs() < 1e-9);
    let summary = app.spent.summary();
    assert!(summary.contains("3 steps"), "{summary}");
    assert!(summary.contains("450 tokens"), "{summary}");
}

/// A step that reported no usage must not print a row of zeroes. It is noise that
/// makes the rows carrying real numbers harder to see.
#[test]
fn a_step_with_no_usage_prints_nothing() {
    let harness = harness();
    let mut app = harness.app();
    app.session_id = Some("ses_test".to_string());
    app.rows.clear();
    app.on_event(
        &harness.runtime,
        &event("session.step.ended", serde_json::json!({"assistantMessageID": "msg_1"})),
    );
    assert!(app.rows.is_empty(), "a zero step produced a row: {:?}", app.rows);
    assert_eq!(app.spent.steps, 0);
}

/// The number on screen and the number in `picogent sessions` are the same
/// number, and this is the test that says so.
///
/// The TUI folds `step.ended` events; the session row is written by the
/// projector from the *same* event. If those two drift, the user is shown a cost
/// that does not match the bill — and neither number would be obviously wrong on
/// its own.
#[test]
fn the_view_total_matches_the_session_row() {
    let harness = harness();
    let store = &harness.runtime.store;
    store
        .exec(|connection| {
            connection.execute(
                "INSERT INTO project (id, directory, created_at) VALUES ('prj_x', '/w', 0)",
                [],
            )?;
            connection.execute(
                "INSERT INTO session (id, project_id, created_at, updated_at)
                 VALUES ('ses_cost', 'prj_x', 0, 0)",
                [],
            )?;
            Ok(())
        })
        .expect("seed");

    let message = neurust_store::Message {
        id: "msg_a1".to_string(),
        session_id: "ses_cost".to_string(),
        role: neurust_store::Role::Assistant,
        created_at: 1,
        completed_at: Some(1),
        agent_id: None,
        model_ref: None,
        finish: Some("stop".to_string()),
        error: None,
        tokens: neurust_store::TokenUsage::default(),
        cost: 0.0,
    };
    store.insert_message(&message).expect("message");
    store
        .append_event_and_project(
            "ses_cost",
            "session.step.ended",
            "{\"assistantMessageID\":\"msg_a1\",\"sessionID\":\"ses_cost\",\"finish\":\"stop\",\"cost\":0.25,\"tokens\":{\"input\":1000,\"output\":500,\"reasoning\":100,\"cacheRead\":200}}")
        .expect("step");

    let mut app = harness.app();
    app.session_id = Some("ses_cost".to_string());
    app.on_event(
        &harness.runtime,
        &event_with_session(
            "ses_cost",
            "session.step.ended",
            serde_json::json!({
                "assistantMessageID": "msg_a1",
                "tokens": {"input": 1000, "output": 500, "reasoning": 100, "cacheRead": 200},
                "cost": 0.25,
                "durationMs": 1500,
            }),
        ),
    );

    let row = store.session("ses_cost").unwrap().unwrap();
    assert_eq!(row.tokens.input, 1000, "the projection did not roll the step up");
    assert_eq!(app.spent.tokens, row.tokens.input + row.tokens.output + row.tokens.reasoning);
    assert_eq!(app.spent.cached, row.tokens.cache_read);
    assert!(
        (app.spent.cost - row.cost).abs() < 1e-9,
        "view {} vs session {}",
        app.spent.cost,
        row.cost
    );
}

/// Reopening a session rebuilds its totals from the transcript, rather than
/// showing nothing until the next step — and never showing the *previous*
/// session's numbers under the new one.
#[test]
fn reopening_a_session_restores_its_totals() {
    let harness = harness();
    let store = &harness.runtime.store;
    store
        .exec(|connection| {
            connection.execute(
                "INSERT INTO project (id, directory, created_at) VALUES ('prj_y', '/w', 0)",
                [],
            )?;
            // Sessions first: a message is foreign-keyed to one, so inserting it
            // before the row exists fails — which is the constraint working.
            for (id, _) in [("ses_a", 0.10), ("ses_b", 0.40)] {
                connection.execute(
                    "INSERT INTO session (id, project_id, created_at, updated_at) VALUES (?1, 'prj_y', 0, 0)",
                    [id],
                )?;
            }

            Ok(())
        })
        .expect("seed");

    for (id, cost) in [("ses_a", 0.10), ("ses_b", 0.40)] {
        let message = neurust_store::Message {
            id: format!("msg_{id}"),
            session_id: id.to_string(),
            role: neurust_store::Role::Assistant,
            created_at: 1,
            completed_at: Some(1),
            agent_id: None,
            model_ref: None,
            finish: Some("stop".to_string()),
            error: None,
            tokens: neurust_store::TokenUsage {
                input: 100,
                output: 50,
                reasoning: 0,
                cache_read: 5,
                cache_write: 0,
            },
            cost,
        };
        store.insert_message(&message).expect("message");
    }
    let mut app = harness.app();
    app.session_id = Some("ses_a".to_string());
    app.load_current(&harness.runtime);
    assert!((app.spent.cost - 0.10).abs() < 1e-9, "{:?}", app.spent);

    app.session_id = Some("ses_b".to_string());
    app.load_current(&harness.runtime);
    assert!(
        (app.spent.cost - 0.40).abs() < 1e-9,
        "the previous session's total was left on screen: {:?}",
        app.spent
    );
    assert_eq!(app.spent.tokens, 150);
}
