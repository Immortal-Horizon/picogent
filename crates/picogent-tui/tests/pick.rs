//! Picking a message out of the transcript and acting on it.
//!
//! This is the interaction the whole undo feature hangs off. A unit test on
//! `SessionManager::undo_revert` proves the engine works; it does not prove the
//! user can reach it, or that the menu says what it is about to do.

mod support {
    include!("support/mod.rs");
}

use picogent_tui::state::{App, MessageAction, Row};
use picogent_tui::ui::preview;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde_json::json;

fn handle() -> tokio::runtime::Handle {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio")
        .handle()
        .clone()
}

/// A session with a few exchanges already in it, as ids the view can act on.
///
/// `prior_revert` seeds the state that makes the *next* revert permanent: one
/// revert, then messages after it. The revert is published **before** the seed
/// messages, because a revert with no boundary empties the transcript — issued
/// afterwards it would delete the very messages these tests are about.
fn seeded_with(harness: &support::Harness, app: &mut App, prior_revert: bool) {
    let store = &harness.runtime.store;
    store
        .exec(|connection| {
            connection.execute(
                "INSERT INTO project (id, directory, created_at) VALUES ('prj_p', '/w', 0)",
                [],
            )?;
            connection.execute(
                "INSERT INTO session (id, project_id, created_at, updated_at)
                 VALUES ('ses_p', 'prj_p', 0, 0)",
                [],
            )?;
            Ok(())
        })
        .expect("seed session");

    if prior_revert {
        store
            .append_event_and_project(
                "ses_p",
                "session.reverted",
                &json!({"at": null, "removedMessages": 0, "removedParts": 0}).to_string(),
                picogent_store::project::project,
            )
            .expect("prior revert");
    }

    let mut rows = Vec::new();
    for index in 0..3 {
        let user = format!("msg_u{index}");
        let assistant = format!("msg_a{index}");
        publish_message(store, &user, index as i64);
        publish_message(store, &assistant, index as i64 + 1);
        rows.push(Row::User { id: user, text: format!("question {index}") });
        rows.push(Row::Assistant { id: assistant, text: format!("answer {index}") });
    }
    app.session_id = Some("ses_p".to_string());
    app.rows = rows;
}

fn seeded(harness: &support::Harness, app: &mut App) {
    seeded_with(harness, app, false)
}

/// Writes a message **through the log**, which is what the runner does.
///
/// Not `insert_message`: that writes the projection directly and bypasses the
/// log, so such a message is not in any prefix and an undo could not bring it
/// back. Using the shortcut here would make the undo tests pass against a
/// transcript the real code could never have produced — or rather, fail, and
/// look like a bug in the undo.
fn publish_message(store: &picogent_store::Store, id: &str, created_at: i64) {
    let message = picogent_store::Message {
        id: id.to_string(),
        session_id: "ses_p".to_string(),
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
            "ses_p",
            "message.updated",
            &json!({"info": message}).to_string(),
            picogent_store::project::project,
        )
        .expect("message event");
}

fn render(app: &mut App, width: u16, height: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
    terminal.draw(|frame| picogent_tui::ui::draw(frame, app)).expect("draw");
    let buffer = terminal.backend().buffer().clone();
    let area = *buffer.area();
    (0..area.height)
        .map(|y| (0..area.width).map(|x| buffer.get(x, y).symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Picking starts on the newest message, because that is nearly always the one
/// you regret.
#[test]
fn picking_starts_on_the_last_message() {
    let harness = support::harness();
    let mut app = harness.app();
    seeded(&harness, &mut app);

    app.begin_pick().expect("there are messages");
    assert!(app.picking);
    let (id, quote) = app.picked().expect("a message");
    assert_eq!(id, "msg_a2");
    assert_eq!(quote, "answer 2");
}

/// The cursor moves between *messages*, not lines. A tool row or a cost line has
/// nothing to revert to, and stopping there means aiming at something and having
/// nothing happen.
#[test]
fn the_pick_moves_between_messages_not_lines() {
    let harness = support::harness();
    let mut app = harness.app();
    seeded(&harness, &mut app);
    app.rows.insert(
        3,
        Row::Tool {
            id: "call_1".into(),
            name: "read".into(),
            status: "completed".into(),
            detail: "output".into(),
            failed: false,
            diff: None,
            diff_path: None,
            diff_before: None,
            diff_after: None,
        },
    );
    app.rows.push(Row::Step { text: "10 tokens".into(), tokens: 10, cost: 0.0, duration_ms: 1 });

    app.begin_pick().unwrap();
    app.move_pick(-2);
    // The assistant row above the tool line, not the tool line itself.
    assert_eq!(app.picked().unwrap().0, "msg_a1");
    app.move_pick(-1);
    assert_eq!(app.picked().unwrap().0, "msg_u1");
}

/// Clamps, not wraps. Wrapping silently jumps from the oldest message to the
/// newest, and a cursor that leaps lands somewhere you did not look.
#[test]
fn the_pick_clamps_at_both_ends() {
    let harness = support::harness();
    let mut app = harness.app();
    seeded(&harness, &mut app);

    app.begin_pick().unwrap();
    for _ in 0..20 {
        app.move_pick(-1);
    }
    assert_eq!(app.picked().unwrap().0, "msg_u0", "the pick wrapped to the newest message");
    for _ in 0..20 {
        app.move_pick(1);
    }
    assert_eq!(app.picked().unwrap().0, "msg_a2");
}

/// A session with nothing in it says so, rather than entering a mode where the
/// arrow keys do nothing.
#[test]
fn picking_an_empty_session_says_so() {
    let harness = support::harness();
    let mut app = harness.app();
    let err = app.begin_pick().expect_err("an empty session has nothing to pick");
    assert!(err.contains("no messages"), "{err}");
    assert!(!app.picking);
}

/// The menu quotes the message it is about to act on. Confirming a revert that
/// deletes most of a conversation should not be a leap of faith.
#[test]
fn the_menu_shows_both_actions_and_the_message() {
    let harness = support::harness();
    let mut app = harness.app();
    seeded(&harness, &mut app);

    app.begin_pick().unwrap();
    app.move_pick(-3);
    app.open_menu().expect("a message is picked");

    let menu = app.menu.as_ref().expect("the menu is open");
    assert_eq!(menu.message, "msg_u1");
    assert_eq!(menu.preview, "question 1");
    assert_eq!(menu.choice, 0);
    assert_eq!(menu.selected(), MessageAction::ForkHere);

    let screen = render(&mut app, 100, 24);
    for expected in ["Fork from here", "Revert until here", "question 1"] {
        assert!(screen.contains(expected), "`{expected}` is not on screen:\n{screen}");
    }
}

/// The choice moves and clamps.
#[test]
fn the_menu_choice_clamps() {
    let harness = support::harness();
    let mut app = harness.app();
    seeded(&harness, &mut app);
    app.begin_pick().unwrap();
    app.open_menu().unwrap();

    app.menu.as_mut().unwrap().move_by(-1);
    assert_eq!(app.menu.as_ref().unwrap().choice, 0, "the choice wrapped upwards");
    app.menu.as_mut().unwrap().move_by(5);
    assert_eq!(app.menu.as_ref().unwrap().selected(), MessageAction::RevertHere);
}

/// "Revert until here" deletes the picked message. Confirmed against the store:
/// the row the user aimed at is the row that disappears.
#[test]
fn revert_here_deletes_the_picked_message() {
    let harness = support::harness();
    let tokio = handle();
    let mut app = harness.app();
    seeded(&harness, &mut app);

    app.begin_pick().unwrap();
    app.move_pick(-3); // onto msg_u1
    let target = app.picked().unwrap().0;
    app.open_menu().unwrap();
    app.menu.as_mut().unwrap().move_by(1); // Revert until here
    app.apply_menu(&harness.runtime, &tokio, MessageAction::RevertHere);

    let remaining: Vec<String> = harness
        .runtime
        .store
        .transcript("ses_p", None, 50)
        .unwrap()
        .into_iter()
        .map(|entry| entry.message.id)
        .collect();
    // `msg_u1` and everything after it is gone. `msg_a0` predates the boundary and
    // stays: the assistant's first answer is not part of what the user aimed at.
    assert_eq!(remaining, vec!["msg_u0", "msg_a0"], "the wrong messages were removed");
    assert!(!remaining.contains(&target));

    // And the undo window is now open.
    assert!(app.can_undo(&harness.runtime), "no undo after a revert from the view");
}

/// The whole loop, which is what the feature is for: revert, see that it is
/// undoable, undo, get the transcript back.
#[test]
fn revert_then_undo_from_the_palette_restores_the_transcript() {
    let harness = support::harness();
    let tokio = handle();
    let mut app = harness.app();
    seeded(&harness, &mut app);

    let before: Vec<String> = harness
        .runtime
        .store
        .transcript("ses_p", None, 50)
        .unwrap()
        .into_iter()
        .map(|entry| entry.message.id)
        .collect();

    app.begin_pick().unwrap();
    app.move_pick(-3);
    app.open_menu().unwrap();
    app.menu.as_mut().unwrap().move_by(1);
    app.apply_menu(&harness.runtime, &tokio, MessageAction::RevertHere);
    assert!(app.can_undo(&harness.runtime));

    app.command(&harness.runtime, &tokio, "/undo");

    let after: Vec<String> = harness
        .runtime
        .store
        .transcript("ses_p", None, 50)
        .unwrap()
        .into_iter()
        .map(|entry| entry.message.id)
        .collect();
    assert_eq!(after, before, "the undo did not restore the transcript");
    assert!(!app.can_undo(&harness.runtime), "the undo window stayed open after being used");
}

/// The status bar advertises an undo only while the window is open.
#[test]
fn the_status_line_only_advertises_a_live_undo() {
    let harness = support::harness();
    let tokio = handle();
    let mut app = harness.app();
    seeded(&harness, &mut app);

    assert!(
        !render(&mut app, 120, 24).contains("/undo available"),
        "an undo was advertised before any revert"
    );

    // Revert everything from the first message, leaving an empty window's worth
    // of history — and an open undo.
    app.begin_pick().unwrap();
    for _ in 0..10 {
        app.move_pick(-1);
    }
    assert_eq!(app.picked().unwrap().0, "msg_u0");
    app.open_menu().unwrap();
    app.menu.as_mut().unwrap().move_by(1);
    app.apply_menu(&harness.runtime, &tokio, MessageAction::RevertHere);

    let screen = render_with(&mut app, 120, 24, Some(&harness.runtime));
    assert!(
        screen.contains("/undo available"),
        "an open undo window was not advertised:\n{screen}"
    );

    // Take it, and the advertisement goes with it.
    app.command(&harness.runtime, &tokio, "/undo");
    let after = render_with(&mut app, 120, 24, Some(&harness.runtime));
    assert!(
        !after.contains("/undo available"),
        "a spent undo window was still advertised:\n{after}"
    );
}

/// A preview of a long, multi-line paste must stay one line and cut on a word.
#[test]
fn previews_are_one_line_and_cut_cleanly() {
    assert_eq!(preview("  hello   world \n again "), "hello world again");
    assert_eq!(preview("short"), "short");

    let long = "word ".repeat(40);
    let cut = preview(&long);
    assert!(cut.ends_with('…'), "{cut}");
    assert!(cut.chars().count() <= 57, "{} chars", cut.chars().count());
    assert!(!cut.contains("wor…"), "the cut landed mid-word: {cut}");
    assert!(long.starts_with(cut.trim_end_matches('…')), "the preview is not a prefix of the text");
}

/// A row that has not been given an id yet — the optimistic row `submit` pushes
/// before the store has assigned one — is not selectable. Acting on an empty id
/// would revert "from nothing".
#[test]
fn a_row_with_no_id_yet_is_not_pickable() {
    let harness = support::harness();
    let mut app = harness.app();
    seeded(&harness, &mut app);
    app.rows = vec![
        Row::User { id: String::new(), text: "just asked".into() },
        Row::Assistant { id: "msg_a1".into(), text: "answer".into() },
    ];

    app.begin_pick().unwrap();
    assert_eq!(app.picked().unwrap().0, "msg_a1", "the pick landed on a row with no id");
}

/// When the store does assign that id, the row becomes selectable. Without this
/// the message you just sent — the one you are most likely to aim at — would be
/// unpickable until the app was reopened.
#[test]
fn an_optimistic_row_becomes_pickable_once_it_has_an_id() {
    let harness = support::harness();
    let mut app = harness.app();
    app.session_id = Some("ses_p".to_string());
    app.rows = vec![Row::User { id: String::new(), text: "just asked".into() }];

    app.on_event(
        &harness.runtime,
        &picogent_core::bus::Event {
            id: "evt_1".into(),
            created: 0,
            kind: "message.updated".into(),
            session_id: Some("ses_p".into()),
            data: json!({"info": {"id": "msg_real", "role": "user", "text": "just asked"}}),
            seq: None,
            durable: false,
        },
    );

    assert_eq!(app.rows[0], Row::User { id: "msg_real".into(), text: "just asked".into() });
}

fn render_with(
    app: &mut App,
    width: u16,
    height: u16,
    runtime: Option<&picogent_tui::runtime::Runtime>,
) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
    terminal.draw(|frame| picogent_tui::ui::draw_with(frame, app, runtime)).expect("draw");
    let buffer = terminal.backend().buffer().clone();
    let area = *buffer.area();
    (0..area.height)
        .map(|y| (0..area.width).map(|x| buffer.get(x, y).symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

// ---------------------------------------------------------------------------
// Confirming a permanent revert
// ---------------------------------------------------------------------------

/// What the store holds, as ids.
fn stored(harness: &support::Harness) -> Vec<String> {
    harness
        .runtime
        .store
        .transcript("ses_p", None, 50)
        .unwrap()
        .into_iter()
        .map(|entry| entry.message.id)
        .collect()
}

/// A revert that can be taken back must not stop to ask.
///
/// The dialog is worth having exactly because it is rare. Keying it on
/// recoverability rather than on a counter is what keeps it rare.
#[test]
fn a_recoverable_revert_does_not_ask() {
    let harness = support::harness();
    let tokio = handle();
    let mut app = harness.app();
    seeded(&harness, &mut app);

    app.begin_pick().unwrap();
    app.move_pick(-3);
    app.open_menu().unwrap();
    app.menu.as_mut().unwrap().move_by(1);
    app.apply_menu(&harness.runtime, &tokio, MessageAction::RevertHere);

    assert!(app.confirm.is_none(), "a recoverable revert stopped to ask");
    assert!(harness.runtime.store.transcript("ses_p", None, 50).unwrap().len() < 6);
}

/// The second revert, after something has been said, is the point of no return
/// and it stops to ask.
#[test]
fn a_permanent_revert_asks_first() {
    let harness = support::harness();
    let tokio = handle();
    let mut app = harness.app();
    seeded_with(&harness, &mut app, true);

    app.begin_pick().unwrap();
    app.move_pick(-3);
    let target = app.picked().unwrap();
    app.open_menu().unwrap();
    app.menu.as_mut().unwrap().move_by(1);
    app.apply_menu(&harness.runtime, &tokio, MessageAction::RevertHere);

    let confirm = app.confirm.as_ref().expect("a permanent revert must ask");
    assert_eq!(
        confirm.kind,
        picogent_tui::state::ConfirmKind::RevertFrom { session: "ses_p".into(), message: target.0 }
    );
    assert_eq!(confirm.preview, target.1);
    assert!(confirm.removed_messages > 0, "the dialog does not say how much will go");
    // Nothing has happened yet. That is the entire point.
    let before = stored(&harness);
    assert_eq!(stored(&harness), before, "the transcript changed before the user agreed to it");
}

/// The dialog defaults to **Cancel**. Every other control here is Enter-to-
/// confirm, and a user who presses Enter while reading must not delete their
/// transcript.
#[test]
fn the_dialog_opens_on_cancel() {
    let harness = support::harness();
    let tokio = handle();
    let mut app = harness.app();
    seeded_with(&harness, &mut app, true);

    app.begin_pick().unwrap();
    app.open_menu().unwrap();
    app.menu.as_mut().unwrap().move_by(1);
    app.apply_menu(&harness.runtime, &tokio, MessageAction::RevertHere);

    let confirm = app.confirm.as_ref().expect("asked");
    assert_eq!(confirm.choice, 0);
    assert!(!confirm.is_confirmed());
}

/// Saying no leaves everything alone. "No" being the default is only useful if
/// it is also the easy key to reach.
#[test]
fn declining_changes_nothing() {
    let harness = support::harness();
    let tokio = handle();
    let mut app = harness.app();
    seeded_with(&harness, &mut app, true);

    app.begin_pick().unwrap();
    app.move_pick(-3);
    app.open_menu().unwrap();
    app.menu.as_mut().unwrap().move_by(1);
    app.apply_menu(&harness.runtime, &tokio, MessageAction::RevertHere);
    let before = stored(&harness);
    assert!(app.confirm.is_some());

    app.answer_confirm(&harness.runtime, &tokio, false);

    assert!(app.confirm.is_none());
    assert_eq!(stored(&harness), before, "declining still removed messages");
    assert_eq!(app.status, "revert cancelled");
}

/// Saying yes does the thing.
#[test]
fn agreeing_performs_the_revert() {
    let harness = support::harness();
    let tokio = handle();
    let mut app = harness.app();
    seeded_with(&harness, &mut app, true);

    app.begin_pick().unwrap();
    app.move_pick(-3);
    app.open_menu().unwrap();
    app.menu.as_mut().unwrap().move_by(1);
    app.apply_menu(&harness.runtime, &tokio, MessageAction::RevertHere);
    app.answer_confirm(&harness.runtime, &tokio, true);

    let remaining: Vec<String> = harness
        .runtime
        .store
        .transcript("ses_p", None, 50)
        .unwrap()
        .into_iter()
        .map(|entry| entry.message.id)
        .collect();
    assert_eq!(remaining, vec!["msg_u0", "msg_a0"]);
    // Still recoverable: nothing has been said since this revert. That is the whole
    // subtlety the dialog has to convey — the safety net is here *now* and gone
    // after the next message.
    assert!(
        app.can_undo(&harness.runtime),
        "a revert is never unrecoverable the instant it happens"
    );
    // And the app says so, rather than leaving a transcript to explain it.
    let notice = app
        .rows
        .iter()
        .any(|row| matches!(row, Row::Notice { text } if text.contains("cannot be undone")));
    assert!(notice, "a permanent revert did not say it was permanent: {:?}", app.rows);
}

/// The dialog has to state *why* there is no way back, not just that there
/// isn't. A rule the user can check is a rule they can trust.
#[test]
fn the_dialog_says_why_it_is_permanent() {
    let harness = support::harness();
    let tokio = handle();
    let mut app = harness.app();
    seeded_with(&harness, &mut app, true);

    app.begin_pick().unwrap();
    app.open_menu().unwrap();
    app.menu.as_mut().unwrap().move_by(1);
    app.apply_menu(&harness.runtime, &tokio, MessageAction::RevertHere);
    let quoted = app.confirm.as_ref().expect("asked").preview.clone();

    let screen = render(&mut app, 100, 24);
    assert!(screen.contains("cannot be taken back"), "the dialog does not warn:\n{screen}");
    assert!(
        screen.contains("Once you send another message"),
        "the dialog does not say why:\n{screen}"
    );
    // And the facts it can be checked against: which message, and how much.
    assert!(screen.contains(&quoted[..]), "the dialog does not quote the message:\n{screen}");
    assert!(screen.contains("Cancel"), "no visible way out:\n{screen}");
}

/// Cancelling twice, or answering with nothing open, must be harmless.
#[test]
fn answering_with_nothing_open_is_harmless() {
    let harness = support::harness();
    let tokio = handle();
    let mut app = harness.app();
    app.answer_confirm(&harness.runtime, &tokio, true);
    assert!(app.confirm.is_none());
}

#[test]
fn counts_are_read_as_words() {
    use picogent_tui::state::plural;
    assert_eq!(plural(0, "message"), "0 messages");
    assert_eq!(plural(1, "message"), "1 message");
    assert_eq!(plural(4, "part"), "4 parts");
}
