/// Measuring what a reader would actually see.
///
/// Shared rather than copied. Two copies of the same colour maths is two things
/// to be wrong, and the question form needed exactly the ruler `theme.rs` had
/// built.

use picogent_tui::palette::Palette;
use picogent_tui::state::App;
use ratatui::backend::TestBackend;
use ratatui::style::Color;
use ratatui::Terminal;

/// The minimum for text a person is expected to read while working.
pub const BODY: f64 = 4.5;

/// The minimum for marks that carry no words: borders, `▌`, `✓`, `●`.
/// WCAG 1.4.11 sets 3:1 for exactly this — a component boundary has to be
/// perceivable, but it is not a sentence.
pub const MARK: f64 = 3.0;

/// The 256-colour cube, so a palette named in indexes can still be measured.
pub fn indexed_rgb(index: u16) -> (u8, u8, u8) {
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

/// WCAG 2.1 relative luminance. The 6% of the definition that does the work.
pub fn luminance(colour: Color) -> f64 {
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
        other => {
            panic!("{other:?} has no known luminance; a palette of named colours cannot be measured")
        }
    };
    0.2126 * channel(r) + 0.7152 * channel(g) + 0.0722 * channel(b)
}

/// The contrast ratio between two colours, 1.0 to 21.0.
pub fn contrast(fg: Color, bg: Color) -> f64 {
    let (a, b) = (luminance(fg), luminance(bg));
    let (light, dark) = if a > b { (a, b) } else { (b, a) };
    (light + 0.05) / (dark + 0.05)
}

/// Whether a cell spells something, or is a glyph.
///
/// Decided by the symbol rather than by a tag the renderer could set, because a
/// terminal has no semantics attached to a cell — if it is not a word, the only
/// job it has is to be seen.
pub fn is_text(symbol: &str) -> bool {
    symbol.chars().any(|c| c.is_alphanumeric() || c == '_' || c == '-' || c == '?')
}

/// One colour pairing, and the worst contrast of the cells that used it.
#[derive(Clone, Debug)]
pub struct Pair {
    pub fg: Color,
    pub bg: Color,
    pub ratio: f64,
    pub text: bool,
    pub example: String,
}

impl Pair {
    /// The threshold this pairing has to clear.
    pub fn needed(&self) -> f64 {
        if self.text {
            BODY
        } else {
            MARK
        }
    }
}

/// Renders `app` and returns every distinct colour pair a reader would see.
///
/// Walks the *buffer*, not the palette: a colour that is legible in the palette
/// and illegible behind a selection is a colour that fails, and only the buffer
/// knows which.
pub fn pairs(app: &mut App, width: u16, height: u16) -> Vec<Pair> {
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

/// Every pairing that falls short, as readable lines.
#[allow(dead_code)]
pub fn unreadable(found: &[Pair]) -> Vec<String> {
    found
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
        .collect()
}