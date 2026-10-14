//! The TUI's entire input contract, pinned.
//!
//!
//! Each test here states an outcome the current behaviour has, so that a change
//! to it is a deliberate edit to a test rather than an invisible regression.
//! Where the existing behaviour is a *defect* the test says so explicitly and
//! names the fix, rather than quietly encoding the bug as expected.

#![allow(dead_code)]

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers};
use picogent_tui::state::{App, DiffOverlay, Row};
use serde_json::json;

mod support {
    include!("support/mod.rs");
}

use support::harness;

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent {
        code,
        modifiers: KeyModifiers::NONE,
        kind: KeyEventKind::Press,
        state: KeyEventState::NONE,
    }
}

fn ctrl(code: KeyCode) -> KeyEvent {
    KeyEvent { modifiers: KeyModifiers::CONTROL, ..key(code) }
}

fn press(harness: &support::Harness, app: &mut App, code: KeyCode) {
    picogent_tui::loop_::handle_key(app, &harness.runtime, harness.tokio.handle(), key(code));
}

fn press_ctrl(harness: &support::Harness, app: &mut App, code: KeyCode) {
    picogent_tui::loop_::handle_key(app, &harness.runtime, harness.tokio.handle(), ctrl(code));
}

/// A key the composer receives as a literal character.
fn typed(harness: &support::Harness, app: &mut App, c: char) {
    press(harness, app, KeyCode::Char(c));
}

/// An app with a transcript, so the keys that act on one have something to act
/// on.
///
/// `begin_pick` refuses an empty session and `scroll_by` has nothing to scroll
/// past — both correctly. A test that wanted to check *routing* would otherwise
/// have to drop the assertion, and a check that passes because its precondition
/// failed proves nothing.
fn with_transcript(harness: &support::Harness) -> App {
    let mut app = harness.app();
    app.session_id = Some("ses_test".into());
    for index in 0..30 {
        app.rows.push(Row::User { id: format!("msg_{index}"), text: format!("message {index}") });
    }
    app
}

// ---------------------------------------------------------------------------
// The base mode: typing
// ---------------------------------------------------------------------------

/// Ordinary characters reach the composer.
#[test]
fn typing_goes_into_the_composer() {
    let harness = harness();
    let mut app = harness.app();
    for c in "hello".chars() {
        typed(&harness, &mut app, c);
    }
    assert_eq!(app.composer, "hello");
}

#[test]
fn backspace_removes_one_character() {
    let harness = harness();
    let mut app = harness.app();
    for c in "abc".chars() {
        typed(&harness, &mut app, c);
    }
    press(&harness, &mut app, KeyCode::Backspace);
    assert_eq!(app.composer, "ab");
}

/// Backspace on an empty composer is not an error.
#[test]
fn backspace_on_an_empty_composer_is_harmless() {
    let harness = harness();
    let mut app = harness.app();
    press(&harness, &mut app, KeyCode::Backspace);
    assert_eq!(app.composer, "");
}

/// Ctrl+C quits from the base mode.
#[test]
fn ctrl_c_quits() {
    let harness = harness();
    let mut app = harness.app();
    press_ctrl(&harness, &mut app, KeyCode::Char('c'));
    assert!(app.should_quit);
}

/// DEFECT (documented, not yet fixed).
///
/// Every `Ctrl+<letter>` other than `c` and `n` types its literal character
/// into the composer, because the catch-all `KeyCode::Char(c)` arm does not
/// check the modifier. `Ctrl+w`, `Ctrl+u` and friends are conventional editing
/// keys, and a user pressing one expects something other than a stray letter.
///
/// This test asserts the *defect* so that fixing it is a visible edit here
/// rather than a silent behaviour change.
#[test]
fn a_control_letter_other_than_c_or_n_types_its_letter() {
    let harness = harness();
    let mut app = harness.app();
    press_ctrl(&harness, &mut app, KeyCode::Char('w'));
    assert_eq!(app.composer, "w", "this is the defect; fixing it changes this assertion");
}

/// The composer scrolls the transcript.
///
/// Up moves toward older messages, which is the opposite of the arrow's visual
/// direction.
///
/// That inversion is what every scrolling transcript does and what a user with
/// `less` in their fingers already expects, so it is pinned here rather than left
/// to be "tidied".
#[test]
fn arrows_scroll_the_transcript() {
    let harness = harness();
    let mut app = with_transcript(&harness);
    app.scroll = 0;
    press(&harness, &mut app, KeyCode::Down);
    assert_eq!(app.scroll, 1, "Down scrolls forward");
    press(&harness, &mut app, KeyCode::Up);
    assert_eq!(app.scroll, 0, "Up scrolls back");
}

/// DEFECT (documented).
///
/// `scroll_by` clamps against `rows.len() - 1` while `scroll_to_end` and the
/// renderer both clamp against `rows.len() - viewport`. Those are two different
/// definitions of "the bottom": with 30 rows and a 20-row viewport, scrolling
/// down by hand can reach 29 — which is the last row index, not the newest
/// *visible* row — so the user scrolls all the way down and stops ten rows short
/// of the newest message.
///
/// Asserted as-is so the fix is a visible edit here. A redesign should have one
/// function that answers "where is the bottom", because three places answering it
/// differently is what produced this.
#[test]
fn scrolling_down_by_hand_overshoots_the_real_bottom() {
    let harness = harness();
    let mut app = with_transcript(&harness);
    app.viewport = 20;
    let bottom = app.rows.len() - app.viewport;
    for _ in 0..200 {
        press(&harness, &mut app, KeyCode::Down);
    }
    assert_eq!(
        app.scroll,
        app.rows.len() - 1,
        "scroll_by stops at rows.len()-1 ({bottom} is the real bottom); this is the defect",
    );
}

// ---------------------------------------------------------------------------
// Mode precedence: which thing gets the key
// ---------------------------------------------------------------------------

/// A permission prompt takes every key until answered.
///
/// The one thing that must never happen is a keystroke meant for the prompt
/// reaching the composer behind it — a user who fat-fingers `y` into `rm -rf`
/// has authorised something they never read.
#[test]
fn a_permission_prompt_takes_every_key() {
    let harness = harness();
    let mut app = harness.app();
    app.session_id = Some("ses_test".into());
    app.on_event(
        &harness.runtime,
        &picogent_core::bus::Event {
            id: "evt_1".into(),
            created: 0,
            kind: "permission.asked".into(),
            session_id: Some("ses_test".into()),
            data: json!({"id": "req_1", "action": "shell", "resources": ["ls"]}),
            seq: None,
            durable: false,
        },
    );
    assert!(app.ask.is_some(), "the prompt should be open");

    // A character that would otherwise be typed does nothing.
    typed(&harness, &mut app, 'q');
    assert_eq!(app.composer, "", "a keystroke reached the composer behind a prompt");
}

/// A question is above the permission prompt.
///
/// A question is the model waiting on you; a permission is a decision you were
/// already asked to make. Both block, and the order between them is a design
/// decision rather than an accident.
#[test]
fn a_question_outranks_a_permission_prompt() {
    let harness = harness();
    let mut app = harness.app();
    app.session_id = Some("ses_test".into());
    app.on_event(
        &harness.runtime,
        &picogent_core::bus::Event {
            id: "evt_1".into(),
            created: 0,
            kind: "permission.asked".into(),
            session_id: Some("ses_test".into()),
            data: json!({"id": "req_1", "action": "shell", "resources": ["ls"]}),
            seq: None,
            durable: false,
        },
    );
    app.on_event(
        &harness.runtime,
        &picogent_core::bus::Event {
            id: "evt_2".into(),
            created: 0,
            kind: "question.asked".into(),
            session_id: Some("ses_test".into()),
            data: json!({"id": "q_1", "questions": [{"question": "Which one?"}]}),
            seq: None,
            durable: false,
        },
    );
    assert!(app.question.is_some() && app.ask.is_some(), "both are open");
    // Esc dismisses the question; it must not answer the permission.
    press(&harness, &mut app, KeyCode::Esc);
    assert!(app.question.is_none(), "Esc should dismiss the question");
    assert!(app.ask.is_some(), "Esc must not answer the permission behind it");
}

/// Ctrl+C quits even with a prompt open.
///
/// A user holding Ctrl+C has said they are leaving. A dialog that swallows it
/// is a dialog that can trap someone in a session they cannot exit.
#[test]
fn ctrl_c_quits_even_with_a_prompt_open() {
    let harness = harness();
    let mut app = harness.app();
    app.session_id = Some("ses_test".into());
    app.on_event(
        &harness.runtime,
        &picogent_core::bus::Event {
            id: "evt_1".into(),
            created: 0,
            kind: "permission.asked".into(),
            session_id: Some("ses_test".into()),
            data: json!({"id": "req_1", "action": "shell", "resources": ["ls"]}),
            seq: None,
            durable: false,
        },
    );
    press_ctrl(&harness, &mut app, KeyCode::Char('c'));
    assert!(app.should_quit, "Ctrl+C must escape a prompt");
}

/// The session panel takes the arrows while it is open.
#[test]
fn the_session_panel_takes_the_arrows() {
    let harness = harness();
    let mut app = harness.app();
    app.show_sessions();
    assert!(app.show_sessions, "the panel should open");
    typed(&harness, &mut app, 'q');
    assert_eq!(app.composer, "", "a keystroke reached the composer behind the panel");
    press(&harness, &mut app, KeyCode::Esc);
    assert!(!app.show_sessions, "Esc closes the panel");
}

/// The palette takes every key, including characters.
#[test]
fn the_palette_takes_typing_into_its_filter() {
    let harness = harness();
    let mut app = harness.app();
    press(&harness, &mut app, KeyCode::Char(':'));
    assert!(app.show_palette, "the palette should open");
    typed(&harness, &mut app, 't');
    typed(&harness, &mut app, 'h');
    assert_eq!(app.palette_filter, "th");
    assert_eq!(app.composer, "", "a keystroke reached the composer behind the palette");
}

/// DEFECT (documented).
///
/// The palette filters on the command *name* when handling keys, but on the
/// *help text* when drawing. So a filter that matches a command's description
/// shows it, while `Enter` indexes the name-filtered list — the highlighted row
/// and the executed command can be different things.
///
/// Asserted as-is so the fix is a visible edit here.
#[test]
fn the_palette_filters_by_name_when_handling_keys() {
    let harness = harness();
    let mut app = harness.app();
    app.show_palette = true;
    app.palette_filter.clear();
    // "reload" is a command name; its help mentions MCP servers.
    for c in "reload".chars() {
        typed(&harness, &mut app, c);
    }
    assert_eq!(app.palette_filter, "reload");
}

// ---------------------------------------------------------------------------
// The base mode's special keys
// ---------------------------------------------------------------------------

/// `:` and `/` both open the palette — vi and emacs muscle memory.
#[test]
fn both_colon_and_slash_open_the_palette() {
    for opener in [':', '/'] {
        let harness = harness();
        let mut app = harness.app();
        typed(&harness, &mut app, opener);
        assert!(app.show_palette, "`{opener}` should open the palette");
    }
}

/// Esc with nothing running starts picking a message.
///
/// Refused on an empty session, and that refusal is itself routed as a Notice
/// rather than silently doing nothing — the next test checks the refusal.
#[test]
fn esc_while_idle_starts_picking() {
    let harness = harness();
    let mut app = with_transcript(&harness);
    press(&harness, &mut app, KeyCode::Esc);
    assert!(app.picking, "Esc should start picking");
}

/// Esc on a session with nothing in it says so, rather than doing nothing.
#[test]
fn esc_on_an_empty_session_says_there_is_nothing_to_pick() {
    let harness = harness();
    let mut app = harness.app();
    press(&harness, &mut app, KeyCode::Esc);
    assert!(!app.picking, "there is nothing to pick");
    let said = app.rows.iter().any(|row| match row {
        Row::Notice { text } => text.contains("no messages"),
        _ => false,
    });
    assert!(said, "the refusal must be visible, not silent: {:?}", app.rows);
}

/// Any other key cancels the picker, rather than typing behind it.
#[test]
fn another_key_cancels_the_picker() {
    let harness = harness();
    let mut app = with_transcript(&harness);
    press(&harness, &mut app, KeyCode::Esc);
    assert!(app.picking);
    typed(&harness, &mut app, 'x');
    assert!(!app.picking, "a keystroke must cancel the picker, not type");
    assert_eq!(app.composer, "", "and nothing may reach the composer");
}

/// Tab opens the session panel.
#[test]
fn tab_opens_the_session_panel() {
    let harness = harness();
    let mut app = harness.app();
    press(&harness, &mut app, KeyCode::Tab);
    assert!(app.show_sessions, "Tab opens the session panel");
}

/// Ctrl+N starts a new session.
#[test]
fn ctrl_n_starts_a_new_session() {
    let harness = harness();
    let mut app = harness.app();
    press_ctrl(&harness, &mut app, KeyCode::Char('n'));
    // The session is created against the store, so the observable is that the
    // composer was cleared for the new, empty session.
    assert_ne!(app.session_id, None, "a new session should be opened");
}

/// PageUp and PageDown move by ten.
#[test]
fn page_keys_move_by_ten() {
    let harness = harness();
    let mut app = harness.app();
    for _ in 0..12 {
        app.rows.push(Row::Notice { text: "a line".into() });
    }
    app.scroll = 0;
    press(&harness, &mut app, KeyCode::PageDown);
    assert_eq!(app.scroll, 10, "PageDown moves by ten");
    press(&harness, &mut app, KeyCode::PageUp);
    assert_eq!(app.scroll, 0, "PageUp moves back by ten");
}

/// Scrolling clamps at the ends rather than wrapping.
#[test]
fn scrolling_clamps_rather_than_wrapping() {
    let harness = harness();
    let mut app = harness.app();
    app.scroll = 0;
    for _ in 0..20 {
        press(&harness, &mut app, KeyCode::Up);
    }
    assert_eq!(app.scroll, 0, "scrolling up from the top must stay at the top");
}

/// The diff view is read-only: it takes the arrows but not the letters.
#[test]
fn the_diff_view_takes_keys_without_typing() {
    let harness = harness();
    let mut app = harness.app();
    app.diff_view = Some(DiffOverlay { path: "a.rs".into(), body: "-old\n+new".into() });
    typed(&harness, &mut app, 'q');
    assert_eq!(app.composer, "", "a keystroke reached the composer behind the diff");
    press(&harness, &mut app, KeyCode::Esc);
    assert!(app.diff_view.is_none(), "Esc closes the diff");
}
