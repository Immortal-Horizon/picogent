//! Named terminal color schemes.

/// A complete set of semantic colors used across the TUI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Theme {
    /// Picogent's original dark palette.
    Dark,
    /// Picogent's original light palette.
    Light,
    AyuDark,
    AyuMirage,
    AyuLight,
    GruvboxDark,
    GruvboxLight,
    Nord,
    SolarizedDark,
    SolarizedLight,
}

impl Theme {
    /// Themes shown by the settings editor, in cycle order.
    pub const ALL: [Self; 10] = [
        Self::Dark,
        Self::Light,
        Self::AyuDark,
        Self::AyuMirage,
        Self::AyuLight,
        Self::GruvboxDark,
        Self::GruvboxLight,
        Self::Nord,
        Self::SolarizedDark,
        Self::SolarizedLight,
    ];

    /// Stable config value for this theme.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::Light => "light",
            Self::AyuDark => "ayu-dark",
            Self::AyuMirage => "ayu-mirage",
            Self::AyuLight => "ayu-light",
            Self::GruvboxDark => "gruvbox-dark",
            Self::GruvboxLight => "gruvbox-light",
            Self::Nord => "nord",
            Self::SolarizedDark => "solarized-dark",
            Self::SolarizedLight => "solarized-light",
        }
    }

    /// Human-readable name for the settings editor.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Dark => "Picogent Dark",
            Self::Light => "Picogent Light",
            Self::AyuDark => "Ayu Dark",
            Self::AyuMirage => "Ayu Mirage",
            Self::AyuLight => "Ayu Light",
            Self::GruvboxDark => "Gruvbox Dark",
            Self::GruvboxLight => "Gruvbox Light",
            Self::Nord => "Nord",
            Self::SolarizedDark => "Solarized Dark",
            Self::SolarizedLight => "Solarized Light",
        }
    }

    /// Parse a stable theme name. Short family names select their dark variant.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "dark" | "picogent-dark" => Some(Self::Dark),
            "light" | "picogent-light" => Some(Self::Light),
            "ayu" | "ayu-dark" => Some(Self::AyuDark),
            "ayu-mirage" | "mirage" => Some(Self::AyuMirage),
            "ayu-light" => Some(Self::AyuLight),
            "gruvbox" | "gruvbox-dark" => Some(Self::GruvboxDark),
            "gruvbox-light" => Some(Self::GruvboxLight),
            "nord" => Some(Self::Nord),
            "solarized" | "solarized-dark" => Some(Self::SolarizedDark),
            "solarized-light" => Some(Self::SolarizedLight),
            _ => None,
        }
    }

    /// Advance to the next palette in the settings editor's order.
    #[must_use]
    pub fn next(self) -> Self {
        let index = Self::ALL.iter().position(|theme| *theme == self).unwrap_or(0);
        Self::ALL[(index + 1) % Self::ALL.len()]
    }
}
