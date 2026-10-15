//! Motion, and whether it is on.
//!
//! The claim under test is narrow and falsifiable: **with `tui.animations` off,
//! nothing on screen moves and nothing is marked.** That is the whole point of
//! the setting existing, and it is exactly the kind of claim a unit test of
//! `motion.rs` cannot make — every one of those functions takes `enabled` as an
//! argument, so passing the wrong one to them proves nothing about the app.
//!
//! So these drive the app and read the buffer.

// The shared harness carries more than this suite uses -- a runtime, a store, a
// bus -- and each suite `include!`s it whole. Same allowance as `keys.rs`.
#![allow(dead_code)]

mod support {
    include!("support/mod.rs");
}

use picogent_tui::motion;
use picogent_tui::state::{App, Row, Theme};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde_json::json;

use support::harness_with_config;

/// Motion off, which is the half of the behaviour nobody looks at.
fn still() -> support::Harness {
    harness_with_config(r#"{"model":"anthropic/claude-sonnet-4-6","tui":{"animations":false}}"#)
}

/// Motion on — the default.
fn moving() -> support::Harness {
    harness_with_config(r#"{"model":"anthropic/claude-sonnet-4-6"}"#)
}

fn render(app: &mut App, width: u16, height: u16) -> ratatui::buffer::Buffer {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("terminal");
    terminal.draw(|frame| picogent_tui::ui::draw(frame, app)).expect("draw");
    terminal.backend().buffer().clone()
}

/// The terminal as text, for the assertions that are about what is *written*
/// rather than about how it is coloured.
fn screen_of(buffer: &ratatui::buffer::Buffer) -> String {
    let area = *buffer.area();
    (0..area.height)
        .map(|y| (0..area.width).map(|x| buffer.get(x, y).symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

/// The foreground colours of one row of the buffer.
fn row_colours(
    buffer: &ratatui::buffer::Buffer,
    needle: &str,
) -> Vec<Option<ratatui::style::Color>> {
    let screen = screen_of(buffer);
    let y = screen
        .lines()
        .position(|line| line.contains(needle))
        .unwrap_or_else(|| panic!("{needle:?} is not on screen:\n{screen}")) as u16;
    (0..buffer.area().width).map(|x| buffer.get(x, y).style().fg).collect()
}

/// Every distinct foreground colour on the screen.
fn all_colours(buffer: &ratatui::buffer::Buffer) -> Vec<ratatui::style::Color> {
    let area = *buffer.area();
    let mut seen: Vec<ratatui::style::Color> = Vec::new();
    for y in 0..area.height {
        for x in 0..area.width {
            let style = buffer.get(x, y).style();
            if let Some(colour) = style.fg
                && !seen.contains(&colour)
            {
                seen.push(colour);
            }
        }
    }
    seen
}

fn started(harness: &support::Harness, app: &mut App, session: &str) {
    app.on_event(
        &harness.runtime,
        &picogent_core::bus::Event {
            id: "evt_start".into(),
            created: 0,
            kind: picogent_core::bus::kind::SESSION_EXECUTION_STARTED.into(),
            session_id: Some(session.into()),
            data: json!({}),
            seq: None,
            durable: false,
        },
    );
}

fn ended(harness: &support::Harness, app: &mut App, session: &str) {
    app.on_event(
        &harness.runtime,
        &picogent_core::bus::Event {
            id: "evt_end".into(),
            created: 0,
            kind: picogent_core::bus::kind::SESSION_EXECUTION_SUCCEEDED.into(),
            session_id: Some(session.into()),
            data: json!({}),
            seq: None,
            durable: false,
        },
    );
}

fn toast(harness: &support::Harness, app: &mut App, message: &str) {
    app.on_event(
        &harness.runtime,
        &picogent_core::bus::Event {
            id: "evt_toast".into(),
            created: 0,
            kind: picogent_core::bus::kind::TOAST.into(),
            session_id: None,
            data: json!({ "message": message }),
            seq: None,
            durable: false,
        },
    );
}

/// Long enough for the mark to be gone, with margin for a loaded machine.
fn settled() {
    std::thread::sleep(std::time::Duration::from_millis(motion::ARRIVAL_MS + 300));
}

// ---------------------------------------------------------------------------
// The setting
// ---------------------------------------------------------------------------

/// `tui.animations` reaches the app.
///
/// It was parsed and never read, under a comment in `config.rs` saying exactly
/// that. A test on `Settings::from_config` is the right level here because the
/// failure this guards is "the field is dead again" — not "the render is wrong",
/// which the tests below cover.
#[test]
fn the_animations_setting_reaches_the_app() {
    assert!(!still().app().animations(), "animations:false was not honoured");
    assert!(moving().app().animations(), "the default should be on");
}

/// An idle app is still when motion is off.
///
/// This is the cost argument in one assertion: `needs_redraw_for_motion` is what
/// makes the loop redraw without an event, and if it answers "yes" for a screen
/// with nothing on it then every idle terminal is being repainted twenty-five
/// times a second to say the same thing.
#[test]
fn an_idle_app_with_motion_off_asks_for_no_redraw() {
    let harness = still();
    let mut app = harness.app();
    app.push_row(Row::Notice { text: "settled".into() });
    settled();
    assert!(!app.needs_redraw_for_motion(), "an idle screen must not be repainting");
}

/// The same app with motion on is also still, once the mark has decayed.
///
/// Motion is not an excuse to animate forever. If this answers "yes" forever the
/// design has failed and the setting is just a throttle.
#[test]
fn an_idle_app_with_motion_on_stops_asking_once_nothing_is_moving() {
    let harness = moving();
    let mut app = harness.app();
    app.push_row(Row::Notice { text: "settled".into() });
    settled();
    assert!(!app.needs_redraw_for_motion(), "motion must end, not loop");
}

/// A row that has just arrived does force a redraw, or the mark never appears.
///
/// The other half of the same pair, and the one that says the loop actually
/// drives the motion rather than the motion being unreachable in a running app.
#[test]
fn a_fresh_row_asks_for_a_redraw() {
    let harness = moving();
    let mut app = harness.app();
    assert!(!app.needs_redraw_for_motion(), "nothing has arrived yet");
    app.push_row(Row::Notice { text: "fresh".into() });
    assert!(app.needs_redraw_for_motion(), "a new row needs a frame to be marked in");
}

// ---------------------------------------------------------------------------
// The loop actually consults any of this
// ---------------------------------------------------------------------------

/// A clean idle screen is not redrawn.
///
/// Driving `should_draw`, which is what the loop calls, rather than
/// `needs_redraw_for_motion`. That is not pedantry: replacing the loop's call with
/// `false` left every other test in this suite green, because they all ask the
/// method directly and never the decision the loop makes.
#[test]
fn the_loop_does_not_redraw_a_clean_idle_screen() {
    let harness = moving();
    let app = harness.app();
    settled();
    let due = std::time::Duration::from_millis(1000);
    assert!(!picogent_tui::loop_::should_draw(&app, false, due));
}

/// …and does redraw one with a fresh row on it, with nothing else having changed.
///
/// The positive half, and the one the mark actually depends on.
#[test]
fn the_loop_redraws_for_a_fresh_row_with_nothing_else_dirty() {
    let harness = moving();
    let mut app = harness.app();
    app.push_row(Row::Notice { text: "fresh".into() });
    let due = std::time::Duration::from_millis(1000);
    assert!(picogent_tui::loop_::should_draw(&app, false, due), "the mark would never be drawn");
}

/// …and one with a turn in flight, for the same reason.
#[test]
fn the_loop_redraws_for_a_running_turn() {
    let harness = moving();
    let mut app = harness.app();
    app.session_id = Some("ses_test".into());
    started(&harness, &mut app, "ses_test");
    let due = std::time::Duration::from_millis(1000);
    assert!(picogent_tui::loop_::should_draw(&app, false, due), "the spinner would not turn");
}

/// With motion off, only a real change redraws.
///
/// The setting's whole claim, at the level the loop acts on it.
#[test]
fn with_motion_off_only_a_real_change_redraws() {
    let harness = still();
    let mut app = harness.app();
    app.session_id = Some("ses_test".into());
    started(&harness, &mut app, "ses_test");
    app.push_row(Row::Notice { text: "fresh".into() });
    let due = std::time::Duration::from_millis(1000);

    assert!(!picogent_tui::loop_::should_draw(&app, false, due), "motion off must cost nothing");
    assert!(picogent_tui::loop_::should_draw(&app, true, due), "a real change still redraws");
}

/// The tick gate applies to motion too.
///
/// Not a detail: without it the spinner would redraw as fast as the loop spins,
/// which on a fast machine is 25 redraws a second to turn a glyph through four
/// frames. The rate limit is what makes the period meaningful.
#[test]
fn motion_still_obeys_the_frame_rate_limit() {
    let harness = moving();
    let mut app = harness.app();
    app.session_id = Some("ses_test".into());
    started(&harness, &mut app, "ses_test");
    assert!(
        !picogent_tui::loop_::should_draw(&app, false, std::time::Duration::ZERO),
        "a turn must not redraw faster than the tick"
    );
}

// ---------------------------------------------------------------------------
// The working indicator
// ---------------------------------------------------------------------------

/// A running turn keeps the loop redrawing, because a spinner that does not turn
/// is a static dot.
///
/// Without this the status bar would show one frozen frame for the whole turn,
/// which is the same picture the app drew before there was a spinner — the motion
/// would be invisible and its cost would still be paid.
#[test]
fn a_running_turn_asks_for_redraws() {
    let harness = moving();
    let mut app = harness.app();
    app.session_id = Some("ses_test".into());
    assert!(!app.needs_redraw_for_motion(), "nothing is running yet");
    started(&harness, &mut app, "ses_test");
    assert!(app.needs_redraw_for_motion(), "a spinner that cannot turn is a dot");
}

/// A finished turn stops.
///
/// The other half, and the one that decides whether this is affordable.
#[test]
fn a_finished_turn_stops_asking() {
    let harness = moving();
    let mut app = harness.app();
    app.session_id = Some("ses_test".into());
    started(&harness, &mut app, "ses_test");
    ended(&harness, &mut app, "ses_test");
    assert!(!app.needs_redraw_for_motion());
}

/// The status bar shows the spinner while running and nothing when idle.
///
/// Read out of the buffer rather than off `app.status`, because "the status bar
/// says something" and "the status bar shows a spinner" are different claims.
#[test]
fn the_status_bar_shows_the_spinner_only_while_running() {
    let harness = moving();
    let mut app = harness.app();
    app.session_id = Some("ses_test".into());

    let idle = screen_of(&render(&mut app, 100, 24));
    assert!(
        !idle.contains(motion::SPINNER),
        "an idle status bar must not show a working indicator:\n{idle}"
    );

    started(&harness, &mut app, "ses_test");
    let busy = screen_of(&render(&mut app, 100, 24));
    assert!(busy.contains(motion::SPINNER), "a running turn must show one:\n{busy}");
}

/// With motion off the spinner is the one static frame, not a blank.
///
/// Turning animation off must not turn the indicator *off*. The user still needs
/// to know a turn is in flight; they just do not need to watch it turn.
#[test]
fn with_motion_off_the_indicator_is_still_present() {
    let harness = still();
    let mut app = harness.app();
    app.session_id = Some("ses_test".into());
    started(&harness, &mut app, "ses_test");

    let screen = screen_of(&render(&mut app, 100, 24));
    assert!(
        screen.contains('\u{25cf}'),
        "a running turn with motion off must still show the static dot:\n{screen}"
    );
}

// ---------------------------------------------------------------------------
// Arriving rows
// ---------------------------------------------------------------------------

/// A row that has just arrived is painted differently from one that has not.
///
/// Both rows are on the *same* buffer, which is what makes this a fair
/// comparison: theme, palette and terminal width are held constant by
/// construction rather than by hoping two renders agree.
#[test]
fn a_new_row_is_marked_and_a_settled_one_is_not() {
    let harness = moving();
    let mut app = harness.app();
    app.push_row(Row::Notice { text: "old".into() });
    settled();
    app.push_row(Row::Notice { text: "new".into() });

    let buffer = render(&mut app, 100, 24);
    assert_ne!(
        row_colours(&buffer, "new"),
        row_colours(&buffer, "old"),
        "a row that just arrived should look different from one that has settled:\n{}",
        screen_of(&buffer)
    );
}

/// With motion off, a new row is painted exactly like an old one.
///
/// The setting's whole contract. If this fails, `tui.animations: false` does not
/// do the one thing it exists for.
#[test]
fn with_motion_off_a_new_row_is_indistinguishable_from_an_old_one() {
    let harness = still();
    let mut app = harness.app();
    app.push_row(Row::Notice { text: "old".into() });
    app.push_row(Row::Notice { text: "new".into() });

    let buffer = render(&mut app, 100, 24);
    assert_eq!(
        row_colours(&buffer, "new"),
        row_colours(&buffer, "old"),
        "motion is off: the two rows must be painted identically:\n{}",
        screen_of(&buffer)
    );
}

/// The mark does not repaint a row's own meaning away.
///
/// A tool that has just failed is still shown as failed. The arrival mark
/// changes weight, and colours spans that had none; it does not overwrite a
/// colour that was saying something.
#[test]
fn the_arrival_mark_does_not_repaint_a_failure_as_new() {
    let harness = moving();
    let mut app = harness.app();
    app.upsert_tool_public(
        "call_1",
        "shell",
        "error",
        "command failed",
        true,
        Some(&json!({"error": "boom"})),
    );
    let palette = picogent_tui::palette::Palette::of(Theme::Dark);
    assert!(
        all_colours(&render(&mut app, 100, 24)).contains(&palette.danger),
        "a tool that just failed lost its failure colour to the arrival mark"
    );
}

// ---------------------------------------------------------------------------
// The bookkeeping that makes this work
// ---------------------------------------------------------------------------

/// `rows` and `arrived` stay the same length.
///
/// They are parallel vectors and only two methods touch them, but a parallel
/// vector is the kind of thing that drifts at 2am. `clear_rows` is the one that
/// would matter: leave the stamps behind and whatever row lands in that slot
/// next is stamped with an age from before it existed.
#[test]
fn the_arrival_stamps_track_the_rows() {
    let harness = moving();
    let mut app = harness.app();
    for index in 0..5 {
        app.push_row(Row::Notice { text: format!("row {index}") });
        assert_eq!(app.arrived_len(), app.rows.len(), "after push {index}");
    }
    app.clear_rows();
    assert_eq!(app.rows.len(), 0);
    assert_eq!(app.arrived_len(), 0, "clearing rows must clear the stamps with them");

    app.push_row(Row::Notice { text: "again".into() });
    assert_eq!(app.arrived_len(), 1);
}

/// A row index past the end has no age rather than panicking.
///
/// The drift tolerance described on the field: if the two vectors ever get out
/// of step, the worst case is one row that is not marked.
#[test]
fn an_index_past_the_end_has_no_age() {
    let app = moving().app();
    assert_eq!(app.row_age(0, std::time::Instant::now()), None);
}

/// Nothing reaches past `push_row` or `set_status`.
///
/// Asserted against the source rather than by testing those two, because the bug
/// this guards against is a future `rows.push` or `self.status =` *somewhere
/// else* — which no test of the happy path would notice, and which is exactly how
/// both timestamps came to be missing in the first place.
///
/// The two legitimate uses live inside those functions, so each occurrence is
/// checked against the function it appears in rather than merely counted.
#[test]
fn no_code_reaches_past_push_row_or_set_status() {
    let source = include_str!("../src/state.rs");

    for (needle, allowed) in [
        (".rows.push(", "push_row"),
        (".rows.clear(", "clear_rows"),
        ("self.status = ", "set_status"),
    ] {
        let mut owner: Option<&str> = None;
        let offending: Vec<String> = source
            .lines()
            .filter_map(|line| {
                // The nearest `fn` above a line is the function it is in. Crude,
                // and enough: a module-level `fn` that is not a method cannot
                // touch `self`, and a nested `fn` does not exist here.
                let trimmed = line.trim_start();
                if trimmed.starts_with("fn ") || trimmed.starts_with("pub fn ") {
                    owner = trimmed
                        .trim_start_matches("pub fn ")
                        .trim_start_matches("fn ")
                        .split('(')
                        .next();
                }
                if line.contains(needle) && !trimmed.starts_with("//") && owner != Some(allowed) {
                    Some(format!("  in `{owner:?}`: {}", line.trim()))
                } else {
                    None
                }
            })
            .collect();
        assert!(
            offending.is_empty(),
            "`{needle}` must only appear inside `{allowed}`:\n{}",
            offending.join("\n")
        );
    }
}

// ---------------------------------------------------------------------------
// Toasts
// ---------------------------------------------------------------------------

/// A toast reaches the bar and stays there.
///
/// There was going to be a six-second expiry. It was dropped: a status line that
/// clears itself destroys a message the user may have been reading, and a
/// terminal has no notification area to put it in instead. This pins the decision
/// rather than the mechanism — if an expiry is ever added, this is the test that
/// says what it would cost.
#[test]
fn a_toast_stays_until_something_replaces_it() {
    let harness = moving();
    let mut app = harness.app();
    toast(&harness, &mut app, "something happened");

    let first = screen_of(&render(&mut app, 100, 24));
    assert!(first.contains("something happened"), "the toast never appeared:\n{first}");

    std::thread::sleep(std::time::Duration::from_millis(600));
    let later = screen_of(&render(&mut app, 100, 24));
    assert!(later.contains("something happened"), "a toast must not expire:\n{later}");

    app.set_status("something else");
    let replaced = screen_of(&render(&mut app, 100, 24));
    assert!(
        !replaced.contains("something happened"),
        "the next message replaces it, which is what a status line is for:\n{replaced}"
    );
}

/// The toast marker is the same whether or not motion is on.
///
/// `animations` is about movement. A toast does not move, so turning motion off
/// must not change what it looks like — only the spinner and the arrival mark,
/// which do.
#[test]
fn a_toast_looks_the_same_with_motion_off() {
    let on = moving();
    let mut with_motion = on.app();
    toast(&on, &mut with_motion, "same either way");

    let off = still();
    let mut without = off.app();
    toast(&off, &mut without, "same either way");

    assert_eq!(
        row_colours(&render(&mut with_motion, 100, 24), "same either way"),
        row_colours(&render(&mut without, 100, 24), "same either way"),
        "motion must not repaint a status line that does not move"
    );
}
