//! Where everything goes.
//!
//! Geometry, and nothing else. Every number a rectangle is built from is decided
//! here, so the answer to "how wide is a dialog" is one function rather than six
//! `width.clamp(a, b)` guesses that did not agree.
//!
//! This is a module rather than a handful of helpers inside `ui.rs` because it
//! holds no `Frame` and no `App`, which means it can be tested at sizes no test
//! would otherwise think to try: a terminal one row tall, one column wide, too
//! short to hold the chrome at all. Those are exactly the sizes where hand-rolled
//! arithmetic produces a `Rect` that runs off the end of the buffer, and they are
//! the sizes no manual check reaches.
//!
//! Two rules hold everywhere:
//!
//! * A `Rect` handed to a widget is inside the `Rect` it was derived from.
//!   [`crate::tui::layout::inset`] and [`crate::tui::layout::popup`] are the only ways to make a
//!   smaller one, and
//!   both clamp.
//! * A region that does not fit is truncated, not wrapped. Wrapping overflows
//!   into the region below it and paints over the composer.

use ratatui::layout::{Constraint, Direction, Layout, Rect};

/// Rows of chrome, when there are enough of them.
pub const HEADER_ROWS: u16 = 2;
/// The composer is a box: one row of border, one of text, one of border.
pub const COMPOSER_ROWS: u16 = 3;
/// One row of status text, no border.
pub const STATUS_ROWS: u16 = 1;

/// Below this, a dialog has no room to be a dialog.
///
/// A two-column terminal is not a layout problem to solve, it is a terminal
/// someone resized by accident, and the honest thing is to draw what fits.
pub const MIN_POPUP_WIDTH: u16 = 16;
/// …and the widest a dialog ever gets, so a 300-column terminal does not produce
/// a 280-column form with one word in the middle of it.
pub const MAX_POPUP_WIDTH: u16 = 76;

/// The vertical bands, top to bottom.
///
/// Named rather than indexed. The previous version split the frame into
/// `rows[0..4]` and passed `rows[1]` to whichever of two panels was open, which
/// meant the *meaning* of a row lived in the call site rather than in the type —
/// and nothing stopped a caller from drawing the transcript into the status band.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bands {
    /// The session strip.
    pub header: Rect,
    /// Whatever holds the conversation: the transcript, or the session panel.
    ///
    /// Deliberately one band rather than two. The panel replaces the transcript
    /// rather than sitting over it, and modelling that as two regions that
    /// overlap would invite the mistake of drawing both.
    pub body: Rect,
    pub composer: Rect,
    pub status: Rect,
}

impl Bands {
    /// Splits `area` into the four bands.
    ///
    /// The body takes whatever is left. Below `HEADER + COMPOSER + STATUS` there
    /// is no body at all and every band is empty rather than negative — a `Rect`
    /// with a huge `height` and a `y` past the buffer draws outside it.
    #[must_use]
    pub fn of(area: Rect) -> Self {
        Self::with_composer(area, COMPOSER_ROWS)
    }

    /// Splits the frame with a composer sized to its current draft.
    #[must_use]
    pub fn with_composer(area: Rect, composer_rows: u16) -> Self {
        let composer_rows = composer_rows.max(COMPOSER_ROWS);
        let fixed = HEADER_ROWS + composer_rows + STATUS_ROWS;
        let body_rows = area.height.saturating_sub(fixed);

        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(HEADER_ROWS.min(area.height)),
                Constraint::Length(body_rows),
                Constraint::Length(composer_rows.min(area.height.saturating_sub(HEADER_ROWS))),
                Constraint::Length(
                    STATUS_ROWS.min(area.height.saturating_sub(HEADER_ROWS + composer_rows)),
                ),
            ])
            .split(area);

        Bands { header: rows[0], body: rows[1], composer: rows[2], status: rows[3] }
    }

    /// How many transcript rows fit, once the body's own border is taken off.
    ///
    /// On the `App`, because it is what `scroll_max` needs, and because a renderer
    /// that computed it privately is one more place the two could disagree about
    /// where the bottom of the transcript is.
    #[must_use]
    pub fn body_text_rows(&self) -> usize {
        usize::from(self.body.height.saturating_sub(2)).max(1)
    }
}

/// A rectangle that is always inside the one it came from.
///
/// Clamps in both axes. `Rect::inner` from `Block` already does this, and this
/// exists for the cases where there is no block — insetting a footer out of a
/// panel by hand, which two call sites were doing inline.
#[must_use]
pub fn inset(area: Rect, horizontal: u16, vertical: u16) -> Rect {
    Rect {
        x: area.x.saturating_add(horizontal),
        y: area.y.saturating_add(vertical),
        width: area.width.saturating_sub(horizontal.saturating_mul(2)),
        height: area.height.saturating_sub(vertical.saturating_mul(2)),
    }
}

/// The last `height` rows of `area`.
///
/// Used for the hints drawn into a panel's bottom border. Returns an empty `Rect`
/// when the area is shorter than asked for, so a caller that draws into it draws
/// nothing rather than drawing above the panel.
#[must_use]
pub fn footer(area: Rect, height: u16) -> Rect {
    let height = height.min(area.height);
    Rect { x: area.x, y: area.y + area.height - height, width: area.width, height }
}

/// A centred box, never larger than `area`.
///
/// The width and height are *preferences*. A caller asking for 60 columns on a
/// 20-column terminal gets 20: `clamp` with a minimum larger than the area is a
/// way of producing a rectangle outside the buffer, which ratatui then happily
/// writes past the end of.
///
/// `width` and `height` are `Option` because "as tall as the content" and "as
/// wide as the area" are common asks and neither should be spelled as a magic
/// number at the call site.
#[must_use]
pub fn popup(area: Rect, width: Option<u16>, height: Option<u16>) -> Rect {
    let width = width.unwrap_or(area.width).clamp(MIN_POPUP_WIDTH, MAX_POPUP_WIDTH);
    let width = width.min(area.width);
    let height = height.unwrap_or(area.height).min(area.height);
    Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    }
}

/// A dialog, sized by what every dialog wants.
///
/// Five popups each spelled the same width rule by hand, with three different
/// minimums — and `clamp(min, max)` returns the minimum when the terminal is
/// narrower than it, so each of them could ask for a box wider than the screen.
/// A private `centered` was quietly clamping afterwards, which is why nobody
/// noticed: the rule was five times, and the thing making it safe was not part of
/// it.
///
/// So the rule lives here once, and `margin` is the only per-dialog freedom
/// because it is a design choice — how much of the conversation a question
/// covers is not the same as how much it covers for a two-button confirm.
///
/// `total_rows` is the height *including* the dialog's own border, which is what
/// every call site already had and so is not changed here.
#[must_use]
pub fn sized_popup(area: Rect, total_rows: u16, margin: u16, min_width: u16) -> Rect {
    let preferred = area.width.saturating_sub(margin);
    // Keep the requested minimum compatible with `popup`'s maximum. A caller
    // may prefer a wider dialog than the global cap, but that must not make
    // `clamp` panic before `popup` has a chance to fit it to the area.
    let min_width = min_width.min(MAX_POPUP_WIDTH);
    popup(area, Some(preferred.clamp(min_width, MAX_POPUP_WIDTH)), Some(total_rows))
}

/// Where an overlay goes, given what is in front.
///
/// Splitting this out from the drawing is what lets the layout be tested: which
/// region an overlay takes is a decision about the design, and it was buried in
/// `if let` arms next to widget calls.
#[must_use]
pub fn overlay_area(bands: &Bands, full_screen: bool) -> Rect {
    if full_screen {
        bands.header.union(bands.body).union(bands.composer).union(bands.status)
    } else {
        bands.body
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_four_bands_tile_the_area_with_no_gaps_or_overlap() {
        let area = Rect { x: 0, y: 0, width: 80, height: 24 };
        let bands = Bands::of(area);
        assert_eq!(bands.header.height, HEADER_ROWS);
        assert_eq!(bands.body.height, 24 - HEADER_ROWS - COMPOSER_ROWS - STATUS_ROWS);
        assert_eq!(bands.composer.height, COMPOSER_ROWS);
        assert_eq!(bands.status.height, STATUS_ROWS);
        assert_eq!(
            bands.header.height + bands.body.height + bands.composer.height + bands.status.height,
            area.height,
            "the bands must account for every row"
        );
        // And stacked in order, touching.
        assert_eq!(bands.body.y, bands.header.y + bands.header.height);
        assert_eq!(bands.composer.y, bands.body.y + bands.body.height);
        assert_eq!(bands.status.y, bands.composer.y + bands.composer.height);
    }

    /// A terminal too short for the chrome must produce empty bands, not `Rect`s
    /// that run past the end of the buffer.
    ///
    /// `Layout` is the trap here: given more constraint than there is room it
    /// does not fail, it lays the bands out past the bottom and the caller draws
    /// outside its area. This walks every height from 0 to 30 so no height is
    /// assumed away.
    ///
    /// Two separate claims, because they fail differently: each band *inside*
    /// the area, and the four of them *tiling* it. Checking `y + height == area
    /// bottom` on every band would only ever hold for the last one — an assertion
    /// that reads as if it were about all four and is really about one.
    #[test]
    fn a_short_terminal_produces_bands_inside_it() {
        for height in 0..31u16 {
            let area = Rect { x: 0, y: 0, width: 80, height };
            let bands = Bands::of(area);
            let bottom = area.y + area.height;
            for (name, band) in [
                ("header", bands.header),
                ("body", bands.body),
                ("composer", bands.composer),
                ("status", bands.status),
            ] {
                assert!(
                    band.y + band.height <= bottom,
                    "{name} overflows at height {height}: {:?}",
                    band
                );
            }
            let tiled: u16 = [bands.header, bands.body, bands.composer, bands.status]
                .iter()
                .map(|band| band.height)
                .sum();
            assert_eq!(tiled, height, "the bands must tile the window at height {height}");
            assert!(bands.header.y == area.y, "the header must start at the top");
            assert_eq!(
                bands.status.y + bands.status.height,
                bottom,
                "the status band must finish at the bottom"
            );
        }
    }

    #[test]
    fn a_window_that_is_not_at_the_origin_keeps_its_offset() {
        let area = Rect { x: 10, y: 5, width: 40, height: 12 };
        let bands = Bands::of(area);
        assert_eq!(bands.header.x, 10);
        assert_eq!(bands.header.y, 5);
        assert_eq!(bands.status.y + bands.status.height, 5 + 12);
    }

    #[test]
    fn body_text_rows_excludes_the_border_but_never_reaches_zero() {
        let tall = Bands::of(Rect { x: 0, y: 0, width: 80, height: 24 });
        assert_eq!(tall.body_text_rows(), 24 - 6 - 2);

        let short = Bands::of(Rect { x: 0, y: 0, width: 80, height: 6 });
        assert_eq!(short.body_text_rows(), 1, "a zero would mean an empty transcript");
    }

    #[test]
    fn a_popup_asking_for_more_than_the_terminal_gets_the_terminal() {
        let area = Rect { x: 0, y: 0, width: 20, height: 10 };
        let box_ = popup(area, Some(60), Some(8));
        assert_eq!(box_.width, 20, "clamped to the area, not the preference");
        assert_eq!(box_.height, 8);
        assert!(box_.x >= area.x && box_.x + box_.width <= area.x + area.width);
    }

    /// The case a hand-written `clamp(24, 76)` gets wrong: a minimum wider than
    /// the terminal. `clamp` happily returns the minimum, so the rectangle is
    /// wider than the area it came from.
    ///
    /// Every one of the five dialogs has a minimum between 24 and 40 columns, so
    /// this walks widths under all of them.
    #[test]
    fn a_popup_never_leaves_the_area_even_when_its_minimum_does_not_fit() {
        for (margin, min_width) in [(6u16, 24u16), (8, 40), (10, 32), (8, 30), (12, 30)] {
            for width in [1u16, 5, 15, 20, 40, 300] {
                let area = Rect { x: 0, y: 0, width, height: 24 };
                let box_ = sized_popup(area, 9, margin, min_width);
                assert!(
                    box_.x >= area.x && box_.x + box_.width <= area.x + area.width,
                    "margin {margin}, min {min_width}, width {width}: {:?} is outside {:?}",
                    box_,
                    area
                );
            }
        }
    }

    #[test]
    fn a_wide_terminal_does_not_produce_a_dialog_full_of_whitespace() {
        let area = Rect { x: 0, y: 0, width: 300, height: 40 };
        let box_ = sized_popup(area, 9, 8, 30);
        assert_eq!(box_.width, MAX_POPUP_WIDTH, "clamped to the maximum, not the window");
        assert_eq!(box_.height, 9, "the caller's height is not second-guessed");
    }

    /// The height rule too: a dialog that wants nine rows on a four-row terminal
    /// gets four, not an overflow.
    #[test]
    fn a_dialog_too_tall_for_the_terminal_is_truncated() {
        let area = Rect { x: 0, y: 0, width: 80, height: 4 };
        let box_ = sized_popup(area, 9, 8, 30);
        assert_eq!(box_.height, 4);
        assert_eq!(box_.y, 0);
    }

    /// The margin still means what it meant: a dialog with a bigger margin is
    /// narrower than one with a smaller one, at the same terminal width.
    ///
    /// Widths chosen so neither side reaches [`MAX_POPUP_WIDTH`] — at 100 columns both
    /// would be clamped to 76 and the margin would be invisible, which is what the
    /// maximum is for and is asserted separately.
    #[test]
    fn the_margin_is_the_only_per_dialog_width_choice() {
        let area = Rect { x: 0, y: 0, width: 70, height: 24 };
        assert_eq!(sized_popup(area, 9, 4, 30).width, 66);
        assert_eq!(sized_popup(area, 9, 20, 30).width, 50);
    }

    #[test]
    fn a_footer_shorter_than_asked_is_truncated_not_borrowed() {
        let area = Rect { x: 4, y: 4, width: 20, height: 3 };
        let foot = footer(area, 1);
        assert_eq!(foot.y, 6);
        assert_eq!(foot.height, 1);

        let too_tall = footer(area, 10);
        assert_eq!(too_tall.y, 4, "it must not start above the area");
        assert_eq!(too_tall.height, 3);
    }

    #[test]
    fn a_full_screen_overlay_covers_the_whole_window() {
        let area = Rect { x: 0, y: 0, width: 80, height: 24 };
        let bands = Bands::of(area);
        assert_eq!(overlay_area(&bands, true), area);
        assert_eq!(overlay_area(&bands, false), bands.body);
    }

    #[test]
    fn inset_shrinks_on_both_sides_and_never_underflows() {
        let area = Rect { x: 10, y: 10, width: 40, height: 20 };
        let inner = inset(area, 2, 1);
        assert_eq!((inner.x, inner.y), (12, 11));
        assert_eq!((inner.width, inner.height), (36, 18));

        // More inset than there is room for collapses to nothing rather than
        // wrapping around in `u16`.
        let gone = inset(area, 100, 100);
        assert_eq!((gone.width, gone.height), (0, 0));
    }
}
