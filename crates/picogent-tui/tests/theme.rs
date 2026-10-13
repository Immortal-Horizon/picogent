//! Does the interface actually read?
//!
//! `/theme` used to repaint the background and nothing else, so "light mode" was
//! a dark interface on a white background, and `accent()` returned the same
//! colour in both themes. Nothing checked, because nothing could: the renderer
//! named colours instead of meanings, so there was nothing to assert about.
//!
//! These tests walk the *rendered buffer* — not the palette, not the code — and
//! measure what a reader would actually see. A colour that is legible in the
//! palette and illegible behind a selection is a colour that fails, and only the
//! buffer knows which.

mod support {
    include!("support/mod.rs");
}

use picogent_tui::palette::Palette;
use picogent_tui::state::{App, Row, Theme};
use ratatui::backend::TestBackend;
use ratatui::style::Color;
use ratatui::Terminal;

/// WCAG 2.1 relative luminance. The 6% of the definition that does the work.
fn luminance(colour: Color) -> f64 {
    let channel = |value: u8| {
        let value = f64::from(value) / 255.0;
        if value <= 0.03928 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(2.4)
        }
    };
    let (r, g, b) = match colour {
        Color::Rgb(r, g, b) => (r, g, b),
        Color::Indexed(index) => indexed_rgb(u16::from(index)),
        other => panic!("{other:?} has no known luminance; a palette of named colours cannot be measured"),
    };
    0.2126 * channel(r) + 0.7152 * channel(g) + 0.0722 * channel(b)
}

/// The 256-colour cube, so a palette named in indexes can still be measured.
fn indexed_rgb(index: u16) -> (u8, u8, u8) {
    const BASE: [[u8; 3]; 16] = [
        [0, 0, 0],
        [128, 0, 0],
        [0, 128, 0],
        [128, 128, 0],
        [0, 0, 128],
        [128, 0, 128],
        [0, 128, 128],
        [192, 192, 192],
        [128, 128, 128],
        [255, 0, 0],
        [0, 255, 0],
        [255, 255, 0],
        [0, 0, 255],
        [255, 0, 255],
        [0, 255, 255],
        [255, 255, 255],
    ];
    const LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
    if index < 16 {
        let [r, g, b] = BASE[index as usize];
        return (r, g, b);
    }
    if index < 232 {
        let step = index - 16;
        return (
            LEVELS[(step / 36) as usize],
            LEVELS[((step % 36) / 6) as usize],
            LEVELS[(step % 6) as usize],
        );
    }
    let grey = 8u8 + 10 * (index as u8 - 232);
    (grey, grey, grey)
}

fn contrast(fg: Color, bg: Color) -> f64 {
    let (a, b) = (luminance(fg), luminance(bg));
    let (light, dark) = if a > b { (a, b) } else { (b, a) };
    (light + 0.05) / (dark + 0.05)
}

/// The minimum for text a person is expected to read while working.
const BODY: f64 = 4.5;
/// The minimum for marks that carry no words: borders, `▌`, `✓`, `●`.
/// WCAG 1.4.11 sets 3:1 for exactly this — a component boundary has to be
/// perceivable, but it is not a sentence.
const MARK: f64 = 3.0;

/// Whether a cell spells something, or is a glyph.
///
/// Decided by the symbol rather than by a tag the renderer could set, because a
/// terminal has no semantics attached to a cell — if it is not a word, the only
/// job it has is to be seen.
fn is_text(symbol: &str) -> bool {
    symbol.chars().any(|c| c.is_alphanumeric() || c == '_' || c == '-' || c == '?')
}

/// Renders one representative screen and returns every distinct colour pair a
/// reader would see, with the worst contrast of the cells that use it.
fn pairs(app: &mut App, width: u16, height: u16) -> Vec<Pair> {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
    terminal.draw(|frame| picogent_tui::ui::draw(frame, app)).expect("draw");

    let palette = Palette::of(app.theme);
    let buffer = terminal.backend().buffer().clone();
    let mut found: Vec<Pair> = Vec::new();

    for y in 0..buffer.area.height {
        for x in 0..buffer.area.width {
            let cell = buffer.get(x, y);
            let symbol = cell.symbol();
            if symbol.is_empty() || symbol == " " {
                continue;
            }
            let fg = match cell.fg {
                Color::Reset => palette.text,
                other => other,
            };
            let bg = match cell.bg {
                Color::Reset => palette.bg,
                other => other,
            };
            let ratio = contrast(fg, bg);
            let text = is_text(symbol);
            match found.iter_mut().find(|p| p.fg == fg && p.bg == bg && p.text == text) {
                Some(existing) => {
                    existing.ratio = existing.ratio.min(ratio);
                    if existing.example.is_empty() {
                        existing.example = symbol.to_string();
                    }
                }
                None => found.push(Pair {
                    fg,
                    bg,
                    ratio,
                    text,
                    example: symbol.to_string(),
                }),
            }
        }
    }
    found
}

struct Pair {
    fg: Color,
    bg: Color,
    ratio: f64,
    text: bool,
    example: String,
}

impl Pair {
    fn needed(&self) -> f64 {
        if self.text {
            BODY
        } else {
            MARK
        }
    }
}

/// The screen as plain text lines, for assertions that are about words rather
/// than colours.
fn render_lines(app: &mut App, width: u16, height: u16) -> Vec<String> {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
    terminal.draw(|frame| picogent_tui::ui::draw(frame, app)).expect("draw");
    let buffer = terminal.backend().buffer().clone();
    (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer.get(x, y).symbol())
                .collect::<String>()
        })
        .collect()
}

/// A screen with something of every kind in it, so the test is not a test of an
/// empty page.
fn busy(theme: Theme) -> App {
    let harness = support::harness();
    let mut app = harness.app();
    app.theme = theme;
    app.session_id = Some("ses_demo".to_string());
    app.rows = vec![
        Row::User { id: "m1".into(), text: "what does the revert guard do".into() },
        Row::Assistant { id: "m2".into(), text: "it asks before a revert that cannot be taken back".into() },
        Row::Reasoning { text: "the user picked an old message".into() },
        Row::Tool { id: "t1".into(), name: "read".into(), status: "completed".into(), detail: "store.rs".into(), failed: false },
        Row::Tool { id: "t2".into(), name: "bash".into(), status: "running".into(), detail: String::new(), failed: false },
        Row::Tool { id: "t3".into(), name: "patch".into(), status: "error".into(), detail: String::new(), failed: true },
        Row::Tool { id: "t4".into(), name: "grep".into(), status: "pending".into(), detail: String::new(), failed: false },
        Row::Step { text: "step".into(), tokens: 120, cost: 0.42, duration_ms: 900 },
        Row::Notice { text: "this revert cannot be undone".into() },
    ];
    app.spent.steps = 2;
    app.spent.tokens = 1540;
    app.spent.cost = 0.42;
    app.spent.duration_ms = 900;
    app
}

fn assert_legible(theme: Theme, label: &str) {
    let mut app = busy(theme);
    let found = pairs(&mut app, 110, 30);
    assert!(!found.is_empty(), "{theme:?}: nothing rendered, so nothing was measured");

    let unreadable: Vec<String> = found
        .iter()
        .filter(|pair| pair.ratio < pair.needed())
        .map(|pair| {
            format!(
                "  {:?} on {:?} is {:.2}:1 (needs {:.1}), e.g. {:?}{}",
                pair.fg,
                pair.bg,
                pair.ratio,
                pair.needed(),
                pair.example,
                if pair.text { "" } else { "  [mark]" }
            )
        })
        .collect();

    assert!(
        unreadable.is_empty(),
        "{theme:?} {label}: {} of {} colour pairs fall short:\n{}",
        unreadable.len(),
        found.len(),
        unreadable.join("\n")
    );
}

// ---------------------------------------------------------------------------
// The two themes
// ---------------------------------------------------------------------------

#[test]
fn the_dark_theme_is_legible() {
    assert_legible(Theme::Dark, "transcript");
}

#[test]
fn the_light_theme_is_legible() {
    assert_legible(Theme::Light, "transcript");
}

/// The transcript is where the reading happens, and it is the screen most likely
/// to carry a hard colour: the picked row paints a background *under* body text.
#[test]
fn a_picked_row_is_legible() {
    for theme in [Theme::Dark, Theme::Light] {
        let mut app = busy(theme);
        app.begin_pick().expect("picking a populated transcript");
        assert!(app.picking, "picking did not start");
        let found = pairs(&mut app, 110, 30);

        let unreadable: Vec<String> = found
            .iter()
            .filter(|pair| pair.ratio < pair.needed())
            .map(|pair| {
                format!(
                    "  {:?} on {:?} is {:.2}:1, e.g. {:?}",
                    pair.fg, pair.bg, pair.ratio, pair.example
                )
            })
            .collect();
        assert!(
            unreadable.is_empty(),
            "{theme:?}: the picked row is not legible:\n{}",
            unreadable.join("\n")
        );
    }
}

// ---------------------------------------------------------------------------
// A theme has to actually be a theme
// ---------------------------------------------------------------------------

/// The defect this whole exercise exists to fix: `accent()` returned `Color::Blue`
/// for both themes, so the only thing `/theme` changed was the background.
#[test]
fn the_two_themes_actually_differ() {
    let dark = Palette::of(Theme::Dark);
    let light = Palette::of(Theme::Light);

    let same: Vec<(&str, Color, Color)> = [
        ("bg", dark.bg, light.bg),
        ("text", dark.text, light.text),
        ("muted", dark.muted, light.muted),
        ("accent", dark.accent, light.accent),
        ("ok", dark.ok, light.ok),
        ("danger", dark.danger, light.danger),
        ("warn", dark.warn, light.warn),
        ("picked", dark.picked, light.picked),
        ("border", dark.border, light.border),
    ]
    .into_iter()
    .filter(|(_, a, b)| a == b)
    .map(|(name, a, b)| (name, a, b))
    .collect();

    assert!(
        same.is_empty(),
        "these roles are the same colour in both themes, so they do not respond to /theme: {same:?}"
    );
}

/// A theme that inverts every value is not two themes, it is one theme and a
/// filter. The accent should stay recognisably the same colour.
#[test]
fn the_accent_keeps_its_identity_across_themes() {
    let dark = Palette::of(Theme::Dark);
    let light = Palette::of(Theme::Light);

    // Hue in degrees. Compared as an angle, so red at 359 and red at 1 are one
    // degree apart rather than 358 — and the palette is named in indexes, which
    // are numbers with no relationship to each other and cannot be compared.
    let degrees = |colour: Color| -> f64 {
        let (r, g, b) = indexed_rgb(match colour {
            Color::Indexed(i) => u16::from(i),
            other => panic!("{other:?} is not an indexed colour"),
        });
        let (r, g, b) = (f64::from(r), f64::from(g), f64::from(b));
        let max = r.max(g).max(b);
        let min = r.min(g).min(b);
        let delta = max - min;
        if delta == 0.0 {
            return 0.0;
        }
        let hue = if max == r {
            60.0 * (((g - b) / delta) % 6.0)
        } else if max == g {
            60.0 * ((b - r) / delta + 2.0)
        } else {
            60.0 * ((r - g) / delta + 4.0)
        };
        (hue + 360.0) % 360.0
    };

    let a = degrees(dark.accent);
    let b = degrees(light.accent);
    let apart = (a - b).abs().min(360.0 - (a - b).abs());
    assert!(
        apart <= 20.0,
        "dark accent is at {a:.0}° and light at {b:.0}°: {apart:.0}° apart, so light mode reads as a \
         different program rather than the same one on a different background"
    );

    // And they must genuinely be different colours, not the same one twice —
    // which is what `accent()` did.
    assert_ne!(dark.accent, light.accent, "the accent does not respond to the theme at all");
}

/// Body text has to be the thing that reads best, not muted chrome.
#[test]
fn body_text_outranks_muted() {
    for theme in [Theme::Dark, Theme::Light] {
        let palette = Palette::of(theme);
        assert!(
            contrast(palette.text, palette.bg) > contrast(palette.muted, palette.bg),
            "{theme:?}: muted text ({:.2}:1) is as legible as body ({:.2}:1)",
            contrast(palette.muted, palette.bg),
            contrast(palette.text, palette.bg)
        );
        assert!(
            contrast(palette.text, palette.bg) >= BODY,
            "{theme:?}: body text is only {:.2}:1",
            contrast(palette.text, palette.bg)
        );
    }
}

/// Colours that mean *state* must be told apart from each other. Two roles that
/// render identically cannot be told apart on screen.
#[test]
fn the_state_colours_are_distinguishable() {
    for theme in [Theme::Dark, Theme::Light] {
        let palette = Palette::of(theme);
        let roles = [
            ("ok", palette.ok),
            ("danger", palette.danger),
            ("warn", palette.warn),
            ("accent", palette.accent),
            ("muted", palette.muted),
        ];
        let clashes: Vec<(&str, Color, &str, Color)> = roles
            .iter()
            .enumerate()
            .flat_map(|(i, (an, av))| {
                roles[i + 1..]
                    .iter()
                    .filter(move |(_, bv)| av == bv)
                    .map(move |(bn, bv)| (*an, *av, *bn, *bv))
            })
            .collect();
        assert!(
            clashes.is_empty(),
            "{theme:?}: these roles render in the same colour and cannot be told apart: {clashes:?}"
        );
    }
}

/// Non-text marks — the `▌` gutter, the `✓` and `✗` — only need to be seen, not
/// read, so the large-text threshold applies. They still have to be visible.
#[test]
fn marks_are_visible() {
    for theme in [Theme::Dark, Theme::Light] {
        let palette = Palette::of(theme);
        for (name, colour) in [
            ("accent", palette.accent),
            ("ok", palette.ok),
            ("danger", palette.danger),
            ("warn", palette.warn),
            ("border", palette.border),
        ] {
            let against = contrast(colour, palette.bg);
            assert!(
                against >= MARK,
                "{theme:?}: {name} {colour:?} is {against:.2}:1 on the background, needs {MARK}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Titles
// ---------------------------------------------------------------------------

/// A panel that says "transcript" twice is a panel with two titles.
///
/// `Block::title` appends rather than replaces, so the picking title used to be
/// added *after* the ordinary one and both rendered:
/// `transcript ─ transcript · ↑↓ pick a message`. Found by rendering the screen
/// and reading it, not by any test — nothing asserted on the title.
#[test]
fn a_panel_has_one_title() {
    for picking in [false, true] {
        let mut app = busy(Theme::Dark);
        if picking {
            app.begin_pick().expect("picking a populated transcript");
        }
        let screen = render_lines(&mut app, 110, 24);

        assert_eq!(
            screen.iter().filter(|line| line.contains("transcript")).count(),
            1,
            "the transcript panel has more than one title while picking={picking}:\n{}",
            screen.join("\n")
        );
        assert!(
            screen.iter().any(|line| line.contains("transcript") && line.contains("pick a message"))
                == picking,
            "the picking hint {} in the title while picking={picking}",
            if picking { "is missing" } else { "should not be there" }
        );
    }
}

// ---------------------------------------------------------------------------
// The tab strip
// ---------------------------------------------------------------------------

/// The strip is new surface, and surface is where legibility is lost. The brand
/// name, the open tab, the closed tabs, the running marker and the `+N more`
/// notice all share one line with no borders between them, so each has to carry
/// itself on colour alone.
#[test]
fn the_tab_strip_is_legible_in_both_themes() {
    for theme in [Theme::Dark, Theme::Light] {
        let mut app = busy(theme);
        app.sessions = ["alpha".into(), "beta".into(), "gamma".into()]
            .into_iter()
            .enumerate()
            .map(|(index, title)| picogent_store::Session {
                id: format!("ses_{index}"),
                parent_id: None,
                forked_from: None,
                project_id: "p".into(),
                title: Some(title),
                agent_id: None,
                model_ref: None,
                created_at: index as i64,
                updated_at: index as i64,
                archived_at: None,
                tokens: Default::default(),
                cost: 0.0,
            })
            .collect();
        app.session_id = Some("ses_1".into());

        let mut terminal = Terminal::new(TestBackend::new(110, 24)).expect("terminal");
        terminal
            .draw(|frame| picogent_tui::ui::draw(frame, &mut app))
            .expect("draw");
        let buffer = terminal.backend().buffer().clone();
        let palette = Palette::of(theme);

        // Only the header row: the strip is the only thing on it.
        let mut checked = 0;
        for x in 0..buffer.area.width {
            let cell = buffer.get(x, 0);
            let symbol = cell.symbol();
            if symbol.is_empty() || symbol == " " {
                continue;
            }
            let fg = match cell.fg {
                Color::Reset => palette.text,
                other => other,
            };
            let bg = match cell.bg {
                Color::Reset => palette.bg,
                other => other,
            };
            let needed = if is_text(symbol) { BODY } else { MARK };
            let ratio = contrast(fg, bg);
            assert!(
                ratio >= needed,
                "{theme:?}: {symbol:?} is {fg:?} on {bg:?} at {ratio:.2}:1, needs {needed}"
            );
            checked += 1;
        }
        assert!(checked > 10, "{theme:?}: the strip rendered {checked} cells, which is not a strip");
    }
}
