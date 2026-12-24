//! The TUI's entire input contract, pinned.
//!
//! `handle_key` had no tests at all, and an earlier review recorded that as the
//! least-verified surface in the project.
//! A redesign reorders modes and changes what each key means, so the
//! order in which keys are routed is the design itself, not an implementation
//! detail that can be rearranged freely.
//!
//! Each test here states an outcome the current behaviour has, so that a change
//! to it is a deliberate edit to a test rather than an invisible regression.
//! Where the existing behaviour is a *defect* the test says so explicitly and
//! names the fix, rather than quietly encoding the bug as expected.

#![allow(dead_code)]

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers};
use picogent_tui::tui::state::{App, ModeKind, ReviewChange, Row};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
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
    picogent_tui::tui::loop_::handle_key(app, &harness.runtime, harness.tokio.handle(), key(code));
}

fn press_ctrl(harness: &support::Harness, app: &mut App, code: KeyCode) {
    picogent_tui::tui::loop_::handle_key(app, &harness.runtime, harness.tokio.handle(), ctrl(code));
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

/// The renderer measures wrapped content and the actual terminal viewport.
/// Scroll-key tests need the same layout pass the event loop performs before
/// it accepts the first key.
fn layout_transcript(app: &mut App) {
    let height = app.viewport.saturating_add(8).min(u16::MAX as usize) as u16;
    let mut terminal = Terminal::new(TestBackend::new(100, height)).expect("terminal");
    terminal.draw(|frame| picogent_tui::tui::ui::draw(frame, app)).expect("draw");
}

// The base mode: typing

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

/// DEFECT (fixed) — a control-modified letter is not text.
///
/// Every `Ctrl+<letter>` other than `c` and `n` used to type its literal
/// character into the composer, because the catch-all `KeyCode::Char(c)` arm did
/// not check the modifier. `Ctrl+w`, `Ctrl+u` and friends are conventional
/// editing keys, so a user pressing one got a stray letter — and could not tell
/// which letters in their prompt were theirs and which were accidents.
///
/// They now do nothing, which is the right answer for a key the app has no
/// binding for: silence is recoverable, a corrupted prompt is not.
#[test]
fn a_control_letter_other_than_c_or_n_types_nothing() {
    let harness = harness();
    let mut app = harness.app();
    for letter in ['w', 'u', 'k', 'e', 'x'] {
        press_ctrl(&harness, &mut app, KeyCode::Char(letter));
    }
    assert_eq!(app.composer, "", "Ctrl+<letter> must not reach the composer: {:?}", app.composer);
    assert!(!app.should_quit, "and Ctrl+C is the only one that quits");
}

/// `Ctrl+N` still starts a session, so the rule above is about *unbound* keys.
///
/// Without this the fix would be satisfied by ignoring every control key, which
/// is a different bug wearing the same test.
#[test]
fn ctrl_n_still_reaches_its_binding() {
    let harness = harness();
    let mut app = harness.app();
    press_ctrl(&harness, &mut app, KeyCode::Char('n'));
    assert_eq!(app.composer, "", "Ctrl+N is a command, not text");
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
    app.composer = "draft".into();
    layout_transcript(&mut app);
    app.scroll = 0;
    press(&harness, &mut app, KeyCode::Down);
    assert_eq!(app.scroll, 1, "Down scrolls forward");
    press(&harness, &mut app, KeyCode::Up);
    assert_eq!(app.scroll, 0, "Up scrolls back");
}

/// DEFECT (fixed) — scrolling by hand and jumping to the end agree.
///
/// `scroll_by` clamped against `rows.len() - 1` while `scroll_to_end` and the
/// renderer clamped against `rows.len() - viewport`. Three places answering one
/// question, three answers: with 30 rows and a 20-row viewport, scrolling down
/// by hand reached 29 — the index of the last row rather than of the newest
/// *visible* one — so the user scrolled all the way down and stopped ten rows
/// short of the newest message.
///
/// One function answers it now, and this checks the two callers land on it.
#[test]
fn scrolling_down_by_hand_reaches_the_same_bottom_as_jumping_there() {
    let harness = harness();
    let mut by_hand = with_transcript(&harness);
    by_hand.viewport = 20;
    layout_transcript(&mut by_hand);
    for _ in 0..200 {
        press(&harness, &mut by_hand, KeyCode::Down);
    }

    let mut jumped = with_transcript(&harness);
    jumped.viewport = 20;
    layout_transcript(&mut jumped);
    jumped.scroll_to_end();

    assert_eq!(
        by_hand.scroll, jumped.scroll,
        "the newest row must be the last one visible either way"
    );
    assert_eq!(by_hand.scroll, by_hand.scroll_max());
    assert!(by_hand.scroll > 0, "the rendered transcript must exceed its viewport");
}

/// A transcript shorter than the viewport scrolls to the top, not past it.
///
/// The other direction of the same clamp. `scroll_to_end` hid this behind
/// `saturating_sub`, but the renderer did not use it, so a short session could
/// be asked to render from a negative offset.
#[test]
fn a_transcript_shorter_than_the_screen_scrolls_to_zero() {
    let harness = harness();
    let mut app = harness.app();
    app.viewport = 20;
    for index in 0..3 {
        app.rows.push(Row::User { id: format!("m{index}"), text: "hi".into() });
    }
    layout_transcript(&mut app);
    for _ in 0..50 {
        press(&harness, &mut app, KeyCode::Down);
    }
    assert_eq!(app.scroll, 0, "there is nothing below three rows");
}

// Mode precedence: which thing gets the key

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
        &neurust::bus::Event {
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
        &neurust::bus::Event {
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
        &neurust::bus::Event {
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
        &neurust::bus::Event {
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
    app.show_sessions(&harness.runtime);
    assert!(app.in_mode(ModeKind::Sessions), "the panel should open");
    typed(&harness, &mut app, 'q');
    assert_eq!(app.composer, "", "a keystroke reached the composer behind the panel");
    press(&harness, &mut app, KeyCode::Esc);
    assert!(!app.in_mode(ModeKind::Sessions), "Esc closes the panel");
}

/// The palette takes every key, including characters.
#[test]
fn the_palette_takes_typing_into_its_filter() {
    let harness = harness();
    let mut app = harness.app();
    press(&harness, &mut app, KeyCode::Char(':'));
    assert!(app.in_mode(ModeKind::Palette), "the palette should open");
    typed(&harness, &mut app, 't');
    typed(&harness, &mut app, 'h');
    assert_eq!(app.palette_filter, "th");
    assert_eq!(app.composer, "", "a keystroke reached the composer behind the palette");
}

/// DEFECT (fixed) — the palette and its keys must filter identically.
///
/// This used to filter on the command *name* when handling keys but on its
/// *help text* when drawing. Typing `cost` showed `/stats`, because
/// "show token and cost usage" contains the word, and `Enter` then indexed a
/// name-filtered list that did not — so the row under the cursor and the command
/// that ran were different things.
///
/// Asserted end to end rather than on the filter string, because the filter
/// string was never the broken part: what has to agree is what is drawn against
/// what runs.
#[test]
fn a_palette_filter_matching_only_help_runs_the_row_it_shows() {
    let harness = harness();
    let mut app = with_transcript(&harness);
    app.show_palette();
    for c in "cost".chars() {
        typed(&harness, &mut app, c);
    }

    let shown = picogent_tui::tui::ui::command_palette_matches(&app.palette_filter);
    assert!(
        shown.iter().any(|(name, _)| *name == "/stats"),
        "`cost` matches only the help text of /stats, so a name-only filter \
         would show nothing: {:?}",
        shown
    );

    press(&harness, &mut app, KeyCode::Enter);
    assert!(
        !app.in_mode(ModeKind::Palette),
        "Enter should have closed the palette and run something"
    );
    // Asserting on the notice /stats produces, not on the filter — the filter was
    // never the broken part. What has to be true is that `Enter` ran the command
    // the picker was showing.
    let ran_stats = app
        .rows
        .iter()
        .any(|row| matches!(row, Row::Notice { text } if text.starts_with("last 30 days")));
    assert!(ran_stats, "Enter ran {:?}, not /stats", app.rows.last());
}

// The base mode's special keys

/// `:` and `/` both open the palette — vi and emacs muscle memory.
#[test]
fn both_colon_and_slash_open_the_palette() {
    for opener in [':', '/'] {
        let harness = harness();
        let mut app = harness.app();
        typed(&harness, &mut app, opener);
        assert!(app.in_mode(ModeKind::Palette), "`{opener}` should open the palette");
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
    assert!(app.in_mode(ModeKind::Picking), "Esc should start picking");
}

/// Esc on a session with nothing in it says so, rather than doing nothing.
#[test]
fn esc_on_an_empty_session_says_there_is_nothing_to_pick() {
    let harness = harness();
    let mut app = harness.app();
    press(&harness, &mut app, KeyCode::Esc);
    assert!(!app.in_mode(ModeKind::Picking), "there is nothing to pick");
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
    assert!(app.in_mode(ModeKind::Picking));
    typed(&harness, &mut app, 'x');
    assert!(!app.in_mode(ModeKind::Picking), "a keystroke must cancel the picker, not type");
    assert_eq!(app.composer, "", "and nothing may reach the composer");
}

/// Tab opens the session panel.
#[test]
fn tab_opens_the_session_panel() {
    let harness = harness();
    let mut app = harness.app();
    press(&harness, &mut app, KeyCode::Tab);
    assert!(app.in_mode(ModeKind::Sessions), "Tab opens the session panel");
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

/// A mode replaces whatever was in front, rather than opening on top of it.
///
/// Every one of these used to set its own flag without clearing the others, so
/// two could be true at once. The key handler and the renderer each then picked
/// a winner by their own `if` order, and those orders were reversed — which is
/// correct on both sides and wrong the moment the two disagree.
#[test]
fn opening_a_mode_replaces_the_one_before_it() {
    let harness = harness();
    let mut app = with_transcript(&harness);

    app.show_sessions(&harness.runtime);
    // The transcript fixture uses a synthetic session ID; this check is about
    // mode replacement, so leave no session selected before opening /jobs.
    app.session_id = None;
    app.begin_jobs(&harness.runtime, harness.tokio.handle());
    assert!(app.in_mode(ModeKind::Jobs), "/jobs from the session panel must replace it");

    app.show_palette();
    assert!(app.in_mode(ModeKind::Palette), "the palette must replace the jobs list");
    assert!(!app.in_mode(ModeKind::Jobs), "and the jobs list must not still be open");

    app.close_mode();
    assert!(app.in_mode(ModeKind::Transcript), "and Esc returns to the transcript");
}

/// PageUp and PageDown move by ten.
///
/// Needs a transcript taller than the viewport, and it is worth saying why this
/// test says so: it used to push twelve rows into a twenty-row viewport and
/// still expect to scroll, which only worked because `scroll_by` clamped against
/// `rows.len() - 1`. Twelve rows that all fit is not a scrollable transcript, and
/// the old clamp let the test pass for that reason.
#[test]
fn page_keys_move_by_ten() {
    let harness = harness();
    let mut app = harness.app();
    app.viewport = 10;
    for _ in 0..30 {
        app.rows.push(Row::Notice { text: "a line".into() });
    }
    layout_transcript(&mut app);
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
    app.rows = vec![
        Row::User { id: "msg_user".into(), text: "change this".into() },
        Row::Tool {
            id: "call_edit".into(),
            name: "edit".into(),
            status: "completed".into(),
            detail: "updated a.rs".into(),
            failed: false,
            diff: None,
            diff_path: None,
            diff_before: None,
            diff_after: None,
            review_changes: vec![ReviewChange {
                path: "a.rs".into(),
                before: Some("old".into()),
                after: Some("new".into()),
                before_bom: false,
                after_bom: false,
            }],
        },
    ];
    app.show_review(&harness.runtime, harness.tokio.handle());
    app.open_review_diff();
    typed(&harness, &mut app, 'q');
    assert_eq!(app.composer, "", "a keystroke reached the composer behind the diff");
    press(&harness, &mut app, KeyCode::Esc);
    assert!(app.diff().is_none(), "Esc closes the diff");
}
