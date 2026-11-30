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
    /// The original palettes use indexed colors to retain their established
    /// appearance. Named palettes use RGB values to preserve their distinct
    /// color relationships on truecolor terminals.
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
            Theme::AyuDark => Self {
                bg: rgb(0x0B0E14),
                popup: rgb(0x131721),
                text: rgb(0xBFBDB6),
                muted: rgb(0x858B98),
                accent: rgb(0xE6B450),
                ok: rgb(0x7FD962),
                danger: rgb(0xF07178),
                warn: rgb(0xFFB454),
                picked: rgb(0x606A79),
                border: rgb(0x606A79),
                arriving: rgb(0x59C2FF),
            },
            Theme::AyuMirage => Self {
                bg: rgb(0x1F2430),
                popup: rgb(0x242936),
                text: rgb(0xCBCCC6),
                muted: rgb(0x8A9199),
                accent: rgb(0xFFCC66),
                ok: rgb(0xBAE67E),
                danger: rgb(0xF28779),
                warn: rgb(0xFFD580),
                picked: rgb(0x646E7D),
                border: rgb(0x646E7D),
                arriving: rgb(0x5CCFE6),
            },
            Theme::AyuLight => Self {
                bg: rgb(0xFAFAFA),
                popup: rgb(0xFFFFFF),
                text: rgb(0x5C6166),
                muted: rgb(0x6B7078),
                accent: rgb(0xA65F00),
                ok: rgb(0x587000),
                danger: rgb(0xC73536),
                warn: rgb(0x9B5A00),
                picked: rgb(0xE5D8BD),
                border: rgb(0x888880),
                arriving: rgb(0x176B9A),
            },
            Theme::GruvboxDark => Self {
                bg: rgb(0x282828),
                popup: rgb(0x302E2C),
                text: rgb(0xEBDBB2),
                muted: rgb(0xBDAE93),
                accent: rgb(0xFE8019),
                ok: rgb(0xB8BB26),
                danger: rgb(0xFF6B5A),
                warn: rgb(0xFABD2F),
                picked: rgb(0x8A7A6A),
                border: rgb(0x8A7A6A),
                arriving: rgb(0x83A598),
            },
            Theme::GruvboxLight => Self {
                bg: rgb(0xFBF1C7),
                popup: rgb(0xF9F5D7),
                text: rgb(0x3C3836),
                muted: rgb(0x665C54),
                accent: rgb(0xAF3A03),
                ok: rgb(0x6A6600),
                danger: rgb(0x9D0006),
                warn: rgb(0x8C5700),
                picked: rgb(0xEBDBB2),
                border: rgb(0x8C7A63),
                arriving: rgb(0x076678),
            },
            Theme::Nord => Self {
                bg: rgb(0x2E3440),
                popup: rgb(0x252B35),
                text: rgb(0xECEFF4),
                muted: rgb(0xB8C1D1),
                accent: rgb(0x88C0D0),
                ok: rgb(0xA3BE8C),
                danger: rgb(0xFF6B75),
                warn: rgb(0xEBCB8B),
                picked: rgb(0x79869A),
                border: rgb(0x79869A),
                arriving: rgb(0x81A1C1),
            },
            Theme::SolarizedDark => Self {
                bg: rgb(0x002B36),
                popup: rgb(0x001F29),
                text: rgb(0x93A1A1),
                muted: rgb(0x839496),
                accent: rgb(0x4AA3DF),
                ok: rgb(0x859900),
                danger: rgb(0xFF514B),
                warn: rgb(0xB58900),
                picked: rgb(0x627B84),
                border: rgb(0x627B84),
                arriving: rgb(0x2AA198),
            },
            Theme::SolarizedLight => Self {
                bg: rgb(0xFDF6E3),
                popup: rgb(0xFFFEF7),
                text: rgb(0x586E75),
                muted: rgb(0x52676F),
                accent: rgb(0x006AA6),
                ok: rgb(0x627700),
                danger: rgb(0xC8332E),
                warn: rgb(0x856600),
                picked: rgb(0xE6DFC9),
                border: rgb(0x657B83),
                arriving: rgb(0x007F77),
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

fn rgb(hex: u32) -> Color {
    Color::Rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}
