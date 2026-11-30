//! The palette.
//!
//! Every colour the interface uses is named here by what it *means*, and the
//! meaning is what the renderer asks for. The alternative — colours named after
//! themselves — is what `accent()` was: a function whose only job was to differ
//! between themes, returning `Color::Blue` in both branches, next to a header
//! painted in cyan. Two "brand" colours, no brand.
//!
//! The palette is deliberately small. Three semantic colours, one accent, one
//! muted voice, and two surfaces. Each is here because something on screen needs
//! to say something the reader would otherwise have to guess:
//!
//! - [`Palette::accent`] — *you*, and whatever is selected. The user's own voice
//!   is the thing they came here to read, so it is the one thing that gets the
//!   brand colour. Nothing else does.
//! - [`Palette::ok`], [`Palette::danger`], [`Palette::warn`] — real states:
//!   a tool finished, a tool failed, something is in flight or costs money.
//! - [`Palette::muted`] — everything structural. Ids, timestamps, reasoning,
//!   notices, key hints. Quiet by design, because a transcript is mostly this.
//!
//! The assistant's label used to be green, which made green mean both "the
//! machine talking" and "this worked". Two meanings, one colour, and the reader
//! has to work out which. It is [`Palette::muted`] now: the assistant is the
//! ambient voice of a conversation, and the label already says `ai` in letters.

use ratatui::style::Color;

use crate::theme::Theme;

/// Named colours, and nothing else.
///
/// Built once per frame rather than stored, so a theme change takes effect on
/// the next draw with no cache to invalidate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Palette {
    /// The page. Everything is read against this.
    pub bg: Color,
    /// An opaque surface for the command palette.
    pub popup: Color,
    /// Body text: transcript, composer, anything you are here to read.
    pub text: Color,
    /// Structure that is not the subject: ids, hints, status, reasoning.
    pub muted: Color,
    /// The user's own voice, and the selection. The only brand colour.
    pub accent: Color,
    /// A thing finished as intended.
    pub ok: Color,
    /// A thing failed, or is about to be destroyed.
    pub danger: Color,
    /// A thing is in flight, or costs money.
    pub warn: Color,
    /// The surface under the picked row.
    pub picked: Color,
    /// Window and panel outlines. Quieter than [`Palette::muted`], because a
    /// border is a frame and a frame should not read as content.
    pub border: Color,
    /// A transcript row that has only just arrived.
    ///
    /// A meaning of its own rather than a brighter version of an existing one.
    /// The palette names colours by what they *mean*, and reusing [`Palette::muted`]
    /// or [`Palette::warn`] for "this is new" would give those two a second job
    /// that a reader could not tell apart from the first — which is the mistake
    /// the assistant's label made when it was green.
    ///
    /// Deliberately not [`Palette::accent`]: that is the user's own voice and the
    /// selection, and nothing else is allowed it.
    pub arriving: Color,
}

impl Palette {
    /// The palette for a theme.
    ///
    /// Indexed colours rather than `Color::Rgb`: the 256-colour cube is
    /// available in every terminal worth running this in, while truecolor is not,
    /// and a precise value here is what makes the contrast targets in
    /// `tests/theme.rs` hold everywhere rather than only on the developer's.
    #[must_use]
    pub fn of(theme: Theme) -> Self {
        match theme {
            Theme::Dark => Self {
                bg: indexed(235),
                popup: indexed(236),
                text: indexed(252),
                muted: indexed(246),
                accent: indexed(44),
                ok: indexed(114),
                danger: indexed(203),
                warn: indexed(179),
                picked: indexed(238),
                border: indexed(243),
                // Brighter than `text` (252) without reaching `accent`, so a
                // freshly-arrived row reads as "notice this" and settles to
                // ordinary body text rather than to a brand colour.
                arriving: indexed(159),
            },
            Theme::Light => Self {
                // Same hues, inverted weight. The accent is the same colour
                // family as the dark theme's, darker, so a light terminal reads
                // as this program and not as a different one.
                bg: indexed(231),
                popup: indexed(255),
                text: indexed(235),
                muted: indexed(240),
                accent: indexed(24),
                ok: indexed(28),
                danger: indexed(124),
                warn: indexed(130),
                picked: indexed(254),
                border: indexed(244),
                arriving: indexed(25),
            },
        }
    }

    /// The style every widget inherits.
    #[must_use]
    pub fn base(&self) -> ratatui::style::Style {
        ratatui::style::Style::default().fg(self.text).bg(self.bg)
    }
}

fn indexed(value: u8) -> Color {
    Color::Indexed(value)
}
