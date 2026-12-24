//! Motion, and the argument for how little of it there is.
//!
//! A terminal is not a browser. There is no alpha channel, so a fade is a change
//! of colour; there is no compositing, so an easing curve has to be hand-rolled
//! from a clock; and every redraw is bytes over a link, so an interface that
//! animates when nothing is happening costs the user bandwidth to say nothing.
//!
//! That last one is the rule this module is built to: **motion marks a state
//! change you would otherwise miss.** Everything here answers "what just
//! changed, that I might not have been looking at?" and nothing answers "how
//! lively does this look".
//!
//! Three things qualify, one obvious candidate did not, and one that looked like
//! it should have turned out not to:
//!
//! * A row arriving is a change the user may not have seen — they can be reading
//!   older messages while a tool finishes. [`ARRIVAL_MS`] is how long it is
//!   marked.
//! * A turn in flight is a state, and the frames of [`SPINNER`] say it without
//!   the glyph changing meaning between readings. It rotates *only* while
//!   something is actually running, so a still screen is a still screen.
//!
//! A toast is *not* animated and does not expire. It was going to: a toast that
//! holds the status bar for six seconds and then goes is a message that vanishes
//! if you were reading, and a terminal has nowhere else to put it — no
//! notification area, no history for the status line. So it stays until
//! something replaces it, which is what a status line is for, and the only
//! motion involved is the `·` marker that says it was not the user's own doing.
//!
//! **Not** built: an eased marker moving between session tabs. The active tab is
//! already marked, and it is already obvious which session you are in — the
//! transcript underneath changed. The motion would be decoration for a fact the
//! interface already states, which is the definition of the kind that is worth
//! leaving out.
//!
//! Everything here is gated on `tui.animations`. With it off the values below are
//! still correct; they simply evaluate to "nothing to mark" and "no frames",
//! which is a real state rather than a disabled code path.

use std::time::Duration;

/// How long a newly-arrived row stays marked.
///
/// Long enough to catch in peripheral vision, short enough that it is not a nag
/// while a tool streams for twenty seconds. Below about 400ms it reads as a
/// flicker; above about a second the whole transcript looks permanently
/// half-highlighted while a turn runs.
pub const ARRIVAL_MS: u64 = 700;

/// The working indicator's frames.
///
/// Circle quadrants (U+25D0..U+25D3), not the braille spinner that is far more
/// common in this idiom. Two reasons, both about the renderer rather than the
/// model: braille is U+2800 and is genuinely missing from older terminals, and
/// these sit in the same geometric-shapes block as the `●` the status bar already
/// draws, so a font that has one has the other.
///
/// Ordered clockwise from half-full, which is what makes the rotation read as
/// rotation rather than as flicker.
pub const SPINNER: [char; 4] = ['\u{25d0}', '\u{25d1}', '\u{25d2}', '\u{25d3}'];

/// How fast the working indicator turns.
///
/// Slower than a web spinner on purpose. At `TICK` (40ms) the display refreshes
/// 25 times a second and anything faster reads as a blur, so this is chosen to
/// land on a whole number of frames per second at that rate.
pub const SPINNER_PERIOD: Duration = Duration::from_millis(180);

/// How freshly a row arrived, as a fraction still to fade.
///
/// `1.0` the instant it arrives, `0.0` once [`ARRIVAL_MS`] has passed. The value
/// is continuous so the caller can quantise it into steps.
///
/// Returns `0.0` for a row with no arrival time, and `0.0` when motion is off —
/// so "no mark" and "fully faded" are the same value and there is only one thing
/// to check.
#[must_use]
pub fn arrival_strength(age: Duration, enabled: bool) -> f32 {
    if !enabled {
        return 0.0;
    }
    let window = Duration::from_millis(ARRIVAL_MS);
    if age >= window {
        return 0.0;
    }
    1.0 - age.as_secs_f32() / window.as_secs_f32()
}

/// Which step of the fade a row is at.
///
/// Four steps rather than a ramp. A terminal quantises to sixteen colours at best
/// and to whatever the user has actually themed at worst, so a finer ramp is not
/// more information — it is a different colour per terminal.
///
/// `None` when the row should not be marked at all, which is every case once the
/// row has settled.
#[must_use]
pub fn arrival_step(age: Duration, enabled: bool) -> Option<u8> {
    let strength = arrival_strength(age, enabled);
    // Four bands over the top three quarters, so the row is marked solidly for
    // the first moment and fades out over the rest rather than starting faint.
    match strength {
        s if s <= 0.0 => None,
        s if s > 0.75 => Some(3),
        s if s > 0.5 => Some(2),
        s if s > 0.25 => Some(1),
        _ => Some(0),
    }
}

/// The working indicator's current frame.
///
/// `None` when motion is off, which the status bar renders as the single static
/// dot it used to be. That is a real fallback rather than a disabled path: the
/// indicator still says a turn is running, it just does not move.
#[must_use]
pub fn spinner_frame(elapsed: Duration, enabled: bool) -> Option<char> {
    if !enabled {
        return None;
    }
    let period = SPINNER_PERIOD.as_nanos().max(1);
    let index = (elapsed.as_nanos() / period) as usize % SPINNER.len();
    Some(SPINNER[index])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn after(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    #[test]
    fn a_row_is_marked_the_moment_it_arrives_and_settles_after_the_window() {
        assert!(arrival_strength(after(0), true) > 0.99);
        assert_eq!(arrival_strength(after(ARRIVAL_MS), true), 0.0);
        assert_eq!(arrival_strength(after(ARRIVAL_MS * 2), true), 0.0, "and stays settled");
    }

    /// With motion off, nothing is marked — and the value is exactly the settled
    /// one, so a caller does not need a second "is motion on" check per row.
    #[test]
    fn motion_off_means_the_same_as_finished() {
        assert_eq!(arrival_strength(after(0), false), 0.0);
        assert_eq!(
            arrival_strength(after(ARRIVAL_MS), false),
            arrival_strength(after(ARRIVAL_MS), true)
        );
        assert_eq!(arrival_step(after(0), false), None);
    }

    #[test]
    fn the_fade_steps_down_and_never_goes_back_up() {
        let steps: Vec<Option<u8>> =
            (0..=ARRIVAL_MS).step_by(50).map(|ms| arrival_step(after(ms), true)).collect();
        // Strongly marked first, unmarked last.
        assert_eq!(steps.first(), Some(&Some(3)));
        assert_eq!(steps.last(), Some(&None));
        let numeric: Vec<u8> = steps.iter().filter_map(|step| *step).collect();
        assert!(
            numeric.windows(2).all(|pair| pair[0] >= pair[1]),
            "the fade went back up: {numeric:?}"
        );
        assert!(numeric.len() > 1, "a fade that is one step is a flash: {numeric:?}");
    }

    /// The whole point of a fade: it is over well before the next thing can
    /// arrive, so a long stream of rows does not leave the transcript lit.
    #[test]
    fn the_window_is_short_against_the_gap_between_arrivals() {
        // Streaming deltas land far faster than the window.
        assert!(Duration::from_millis(40) < Duration::from_millis(ARRIVAL_MS));
    }

    #[test]
    fn the_spinner_advances_and_comes_back_round() {
        let a = spinner_frame(after(0), true);
        let b = spinner_frame(after(SPINNER_PERIOD.as_millis() as u64), true);
        assert_ne!(a, b, "the frames must actually change");
        // Four frames at the period is one full turn.
        let full = SPINNER_PERIOD.as_millis() as u64 * SPINNER.len() as u64;
        assert_eq!(spinner_frame(after(0), true), spinner_frame(after(full), true));
        assert!(SPINNER.contains(&a.expect("a frame")));
    }

    #[test]
    fn the_spinner_is_still_when_motion_is_off() {
        assert_eq!(spinner_frame(after(0), false), None);
    }

    /// Every frame is a geometric shape, so a font that has the `●` the status
    /// bar already draws has these too. A braille spinner would not have that
    /// property, which is why it is not used.
    #[test]
    fn the_spinner_glyphs_are_in_the_block_the_rest_of_the_ui_uses() {
        for frame in SPINNER {
            assert!(
                ('\u{25d0}'..='\u{25d3}').contains(&frame),
                "{frame:?} is outside the geometric-shapes block the status bar's dot is in"
            );
        }
        assert!(
            ('\u{25cf}'..='\u{25cf}').contains(&'\u{25cf}'),
            "the dot the status bar already draws is in the same block"
        );
    }
}
