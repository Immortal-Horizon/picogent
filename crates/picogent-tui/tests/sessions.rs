//! Knowing which sessions exist, which one is open, and which are still working.
//!
//! `App::running` used to be a single global flag, which is only ever true of
//! the session you happen to be looking at. For a program whose whole point is
//! holding several conversations at once, that is the wrong shape: it makes
//! "did I leave something running?" unanswerable, and it lets a fork quietly
//! walk away from a live turn.

mod support {
    include!("support/mod.rs");
}

use picogent_core::bus::{kind, Event};
use picogent_tui::state::{App, MessageAction, Row};
use serde_json::json;

fn handle() -> tokio::runtime::Handle {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio")
        .handle()
        .clone()
}

/// Three sessions with a couple of messages in the one that is open.
fn three_sessions(harness: &support::Harness, app: &mut App) {
    harness
        .runtime
        .store
        .exec(|connection| {
            connection.execute(
                "INSERT INTO project (id, directory, created_at) VALUES ('prj_p', '/w', 0)",
                [],
            )?;
            for id in ["ses_a", "ses_b", "ses_c"] {
                connection.execute(
                    "INSERT INTO session (id, project_id, created_at, updated_at)
                     VALUES (?1, 'prj_p', 0, 0)",
                    [id],
                )?;
            }
            Ok(())
        })
        .expect("seed sessions");

    for (id, at) in [("msg_u0", 0), ("msg_a0", 1)] {
        publish_message(&harness.runtime.store, id, at);
    }
    app.session_id = Some("ses_b".to_string());
    app.rows = vec![
        Row::User { id: "msg_u0".into(), text: "question".into() },
        Row::Assistant { id: "msg_a0".into(), text: "answer".into() },
    ];
}

fn publish_message(store: &picogent_store::Store, id: &str, created_at: i64) {
    let message = picogent_store::Message {
        id: id.to_string(),
        session_id: "ses_b".to_string(),
        role: picogent_store::Role::User,
        created_at,
        completed_at: Some(created_at),
        agent_id: None,
        model_ref: None,
        finish: None,
        error: None,
        tokens: Default::default(),
        cost: 0.0,
    };
    store
        .append_event_and_project(
            "ses_b",
            "message.updated",
            &json!({ "info": message }).to_string(),
            picogent_store::project::project,
        )
        .expect("message event");
}

fn event(kind: &str, session: &str) -> Event {
    Event {
        id: "evt_1".to_string(),
        created: 0,
        kind: kind.to_string(),
        session_id: Some(session.to_string()),
        data: json!({}),
        seq: None,
        durable: false,
    }
}

// ---------------------------------------------------------------------------
// A turn belongs to its session, not to the window
// ---------------------------------------------------------------------------

/// A session that started working is still working after you switch away.
///
/// The flag used to live on `App`, so switching sessions carried the old
/// session's "running" with it and the new session inherited a status that was
/// never true of it.
#[test]
fn a_session_stays_running_after_you_switch_away() {
    let harness = support::harness();
    let mut app = harness.app();
    three_sessions(&harness, &mut app);

    app.on_event(&harness.runtime, &event(kind::SESSION_EXECUTION_STARTED, "ses_a"));
    assert!(app.is_running("ses_a"), "the session that started did not register as running");
    assert!(!app.is_running("ses_b"), "an unrelated session was marked running");

    app.session_id = Some("ses_c".to_string());
    assert!(
        app.is_running("ses_a"),
        "switching away cleared another session's running state"
    );
    assert!(!app.is_running("ses_c"), "the new session inherited a status that was not its own");
}

/// The question a global flag cannot answer: is *anything* still going?
#[test]
fn anything_running_ignores_finished_sessions() {
    let harness = support::harness();
    let mut app = harness.app();
    three_sessions(&harness, &mut app);

    assert!(!app.any_running(), "a fresh app claimed work was in flight");

    app.on_event(&harness.runtime, &event(kind::SESSION_EXECUTION_STARTED, "ses_a"));
    assert!(app.any_running(), "a running session was not reported");

    app.on_event(&harness.runtime, &event(kind::SESSION_EXECUTION_SUCCEEDED, "ses_a"));
    assert!(!app.any_running(), "a finished session was still reported as running");
}

/// A failure ends the turn just as a success does.
#[test]
fn a_failed_turn_is_not_still_running() {
    let harness = support::harness();
    let mut app = harness.app();
    three_sessions(&harness, &mut app);

    app.on_event(&harness.runtime, &event(kind::SESSION_EXECUTION_STARTED, "ses_a"));
    app.on_event(&harness.runtime, &event(kind::SESSION_EXECUTION_FAILED, "ses_a"));
    assert!(!app.any_running(), "a failed turn was still reported as running");
}

/// Two sessions working at once is two running sessions, not one flag.
#[test]
fn two_sessions_can_be_running_at_once() {
    let harness = support::harness();
    let mut app = harness.app();
    three_sessions(&harness, &mut app);

    app.on_event(&harness.runtime, &event(kind::SESSION_EXECUTION_STARTED, "ses_a"));
    app.on_event(&harness.runtime, &event(kind::SESSION_EXECUTION_STARTED, "ses_c"));
    assert!(app.is_running("ses_a") && app.is_running("ses_c"), "one running session hid the other");

    app.on_event(&harness.runtime, &event(kind::SESSION_EXECUTION_SUCCEEDED, "ses_a"));
    assert!(app.is_running("ses_c"), "finishing one cleared the other");
}

// ---------------------------------------------------------------------------
// Forking walks away from a live turn
// ---------------------------------------------------------------------------

/// Forking mid-turn is how you lose a running session.
///
/// `open_menu` already refuses while a turn is in flight, so this reaches for
/// the state the menu could not otherwise survive: the menu is open and a turn
/// starts anyway. That is reachable whenever anything outside the key handler
/// prompts the session, and the guard belongs on `fork_at` itself rather than on
/// the one path that happens to reach it.
#[test]
fn forking_while_a_turn_is_running_is_refused() {
    let harness = support::harness();
    let tokio = handle();
    let mut app = harness.app();
    three_sessions(&harness, &mut app);

    let before = app.session_id.clone();
    app.begin_pick().unwrap();
    app.open_menu().unwrap();
    app.on_event(&harness.runtime, &event(kind::SESSION_EXECUTION_STARTED, "ses_b"));
    app.apply_menu(&harness.runtime, &tokio, MessageAction::ForkHere);

    assert_eq!(
        app.session_id, before,
        "a refused fork still moved the app to another session"
    );
    let notice = app
        .rows
        .iter()
        .any(|row| matches!(row, Row::Notice { text } if text.contains("interrupt")));
    assert!(
        notice,
        "the refusal did not say what to do about it: {:?}",
        app.rows
    );
}

/// The menu will not even open on a live turn, so the mistake is caught before
/// the user can aim at a message at all.
#[test]
fn the_menu_will_not_open_on_a_live_turn() {
    let harness = support::harness();
    let mut app = harness.app();
    three_sessions(&harness, &mut app);
    app.on_event(&harness.runtime, &event(kind::SESSION_EXECUTION_STARTED, "ses_b"));

    app.begin_pick().unwrap();
    let refused = app.open_menu();
    assert!(refused.is_err(), "a menu opened over a turn in flight");
    assert!(
        refused.unwrap_err().contains("interrupt"),
        "the refusal did not say what to do about it"
    );
}

/// Once the turn ends, forking works again.
#[test]
fn forking_an_idle_session_still_works() {
    let harness = support::harness();
    let tokio = handle();
    let mut app = harness.app();
    three_sessions(&harness, &mut app);

    let before = app.session_id.clone();
    app.begin_pick().unwrap();
    app.open_menu().unwrap();
    app.apply_menu(&harness.runtime, &tokio, MessageAction::ForkHere);

    assert_ne!(app.session_id, before, "an idle fork was refused");
}

/// The refusal keys on the *current* session, not on any session. Another one
/// working is not a reason you cannot fork here.
#[test]
fn another_session_running_does_not_block_a_fork() {
    let harness = support::harness();
    let tokio = handle();
    let mut app = harness.app();
    three_sessions(&harness, &mut app);

    let before = app.session_id.clone();
    app.begin_pick().unwrap();
    app.open_menu().unwrap();
    app.on_event(&harness.runtime, &event(kind::SESSION_EXECUTION_STARTED, "ses_a"));
    app.apply_menu(&harness.runtime, &tokio, MessageAction::ForkHere);

    assert_ne!(app.session_id, before, "another session's turn blocked a fork here");
}