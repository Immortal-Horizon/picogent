//! Resolved TUI settings, read once from config.
//!
//! This module owns Picogent's terminal preferences. They live in the generic
//! config's `extensions.picogent.tui` namespace, so Neurust preserves the host
//! config without learning about a particular frontend.

use crate::theme::Theme;
use neurust::config::Config;
use serde::Deserialize;
use std::fmt::Write;
use toml::Value as TomlValue;

/// Picogent's terminal-only preferences, decoded from its host extension.
#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct TuiConfig {
    theme: Option<String>,
    theme_mode: Option<String>,
    mouse: bool,
    sidebar: String,
    diff_view: String,
    show_thinking: bool,
    thinking_expanded: bool,
    animations: bool,
    sessions: usize,
}

impl Default for TuiConfig {
    fn default() -> Self {
        TuiConfig {
            theme: None,
            theme_mode: None,
            mouse: true,
            sidebar: "auto".to_string(),
            diff_view: "auto".to_string(),
            show_thinking: true,
            thinking_expanded: false,
            animations: true,
            sessions: 20,
        }
    }
}

/// Whether the session list can be opened at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sidebar {
    /// The panel opens on demand, as it always has.
    Auto,
    /// No session panel. The session list is still reachable by index; what is
    /// gone is the full-screen view of it.
    Hidden,
}

/// How a change is shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffView {
    /// One column, with `-` and `+` gutters, chosen from the terminal's width.
    Auto,
    Unified,
    /// Old on the left, new on the right, side by side.
    Split,
}

impl DiffView {
    /// Renders a change in this style, resolving `Auto` against the width.
    #[must_use]
    pub fn render(self, before: &str, after: &str, width: u16) -> String {
        self.resolve(width).render_fixed(before, after, width)
    }

    /// Whether this is the two-column layout, after resolving `Auto`.
    ///
    /// Named because a test needs to assert the decision `Auto` makes without a
    /// terminal, and comparing against `DiffView::Split` is the clearest way to
    /// say what was meant.
    #[must_use]
    pub fn is_split(self) -> bool {
        matches!(self, DiffView::Split)
    }

    /// The style to use at a given terminal width.
    ///
    /// `Auto` is a decision about the terminal, not a third format: config
    /// resolution cannot know the width, so it is decided here.
    #[must_use]
    pub fn resolve(self, width: u16) -> DiffView {
        match self {
            // A split view needs roughly 100 columns to show two 45-wide halves
            // plus a gutter. Below that the reader gets two truncated stubs,
            // which is less use than a unified diff.
            DiffView::Auto if width < 100 => DiffView::Unified,
            DiffView::Auto => DiffView::Split,
            other => other,
        }
    }

    fn render_fixed(self, before: &str, after: &str, width: u16) -> String {
        match self {
            DiffView::Unified => neurust::util::diff::unified_diff(before, after, 3),
            _ => render_split(before, after, width),
        }
    }
}

/// Two columns: old on the left, new on the right.
///
/// A free function rather than a method because it needs no `self` once the
/// choice is made, and `clip` is shared with nothing else.
fn render_split(before: &str, after: &str, width: u16) -> String {
    use neurust::util::diff::DiffOp;

    let half = (width.saturating_sub(3) / 2).max(8) as usize;
    let diff = neurust::util::diff::diff_lines(before, after);
    let mut out = String::new();
    for line in diff.lines {
        // The old side shows deletions, the new side insertions; an equal line
        // appears on both, which is what makes the columns readable across a
        // block rather than as two unrelated lists.
        let (old_text, new_text) = match line.op {
            DiffOp::Equal => (line.text.clone(), line.text.clone()),
            DiffOp::Delete => (line.text.clone(), String::new()),
            DiffOp::Insert => (String::new(), line.text.clone()),
        };
        writeln!(
            out,
            "{:<width$} | {:<width$}",
            clip(&old_text, half),
            clip(&new_text, half),
            width = half
        )
        .ok();
    }
    if out.trim().is_empty() {
        out.push_str("(no change)\n");
    }
    out
}

/// Truncates to `width` columns, marking that it did.
///
/// Without the marker a truncated line reads as the whole line, which is worse
/// than a long one: the reader would conclude the change ends there.
fn clip(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_string();
    }
    let mut out: String = text.chars().take(width.saturating_sub(1)).collect();
    out.push('\u{2026}');
    out
}

/// Settings resolved from config, in the shapes the UI actually uses.
///
/// A struct rather than the config itself so a value like `sidebar` is one
/// enum instead of a `String` re-parsed on every keypress, and so an
/// unrecognised value is rejected at load rather than at use.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub theme: Theme,
    pub mouse: bool,
    pub sidebar: Sidebar,
    pub diff_view: DiffView,
    pub show_thinking: bool,
    /// Whether reasoning blocks begin expanded in the transcript.
    pub thinking_expanded: bool,
    /// Whether the interface marks state changes with motion.
    ///
    /// Was parsed and never read, under a comment saying so. It now gates
    /// exactly three things, all of which are also correct without it: a newly
    /// arrived row is marked for a moment, the working indicator rotates, and a
    /// toast expires. With this off the first is never marked, the second is a
    /// static dot, and the third stays until something else replaces it.
    pub animations: bool,
    /// How many recent sessions the sidebar lists.
    pub sessions: usize,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            theme: Theme::Dark,
            mouse: true,
            sidebar: Sidebar::Auto,
            diff_view: DiffView::Auto,
            show_thinking: true,
            thinking_expanded: false,
            animations: true,
            sessions: 20,
        }
    }
}

impl Settings {
    /// Resolves the named TUI theme and preferences from config.
    ///
    /// A non-`auto` `theme_mode` wins, followed by `theme` in Picogent's
    /// `extensions.picogent.tui` table.
    #[must_use]
    pub fn from_config(config: &Config) -> (Settings, Vec<String>) {
        let parsed = config
            .extension("picogent")
            .and_then(|extension| extension.get("tui"))
            .cloned()
            .map(TomlValue::try_into)
            .transpose();
        let (tui, mut problems) = match parsed {
            Ok(Some(tui)) => (tui, Vec::new()),
            Ok(None) => (TuiConfig::default(), Vec::new()),
            Err(error) => (
                TuiConfig::default(),
                vec![format!("extensions.picogent.tui: {error}; using defaults.")],
            ),
        };
        let (mut settings, resolution_problems) = Self::resolve(&tui);
        settings.thinking_expanded = tui.thinking_expanded;
        problems.extend(resolution_problems);
        (settings, problems)
    }

    fn resolve(tui: &TuiConfig) -> (Settings, Vec<String>) {
        let mut problems = Vec::new();
        let mut settings = Settings::default();

        // `theme_mode` is the explicit override; "auto" means no preference.
        let mode = tui.theme_mode.as_deref().map(str::trim).filter(|m| !m.is_empty());
        let named = tui.theme.as_deref().map(str::trim).filter(|t| !t.is_empty());

        // "auto" and absent both defer to the named theme.
        let chosen = match mode {
            Some(value) if !value.eq_ignore_ascii_case("auto") => {
                Some((value, "extensions.picogent.tui.theme_mode"))
            }
            _ => named.map(|value| (value, "extensions.picogent.tui.theme")),
        };

        if let Some((value, field)) = chosen {
            if let Some(theme) = Theme::from_name(value) {
                settings.theme = theme;
            } else {
                problems.push(format!(
                    "{field}: `{value}` is not a theme. Use dark, light, ayu-dark, ayu-mirage, ayu-light, gruvbox-dark, gruvbox-light, nord, solarized-dark or solarized-light; using dark."
                ));
            }
        }

        settings.sidebar = match tui.sidebar.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Sidebar::Auto,
            "hidden" | "off" | "none" => Sidebar::Hidden,
            other => {
                problems.push(format!(
                    "extensions.picogent.tui.sidebar: `{other}` is not a mode. Use \"auto\" or \"hidden\"; using auto."
                ));
                Sidebar::Auto
            }
        };

        settings.diff_view = match tui.diff_view.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => DiffView::Auto,
            "unified" => DiffView::Unified,
            "split" => DiffView::Split,
            other => {
                problems.push(format!(
                    "extensions.picogent.tui.diff_view: `{other}` is not a mode. \
                     Use \"auto\", \"unified\" or \"split\"; using auto."
                ));
                DiffView::Auto
            }
        };

        settings.mouse = tui.mouse;
        settings.show_thinking = tui.show_thinking;
        settings.animations = tui.animations;
        settings.sessions = tui.sessions.max(1);

        (settings, problems)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tui() -> TuiConfig {
        TuiConfig::default()
    }

    #[test]
    fn the_defaults_are_the_previous_behaviour() {
        let (settings, problems) = Settings::resolve(&tui());
        assert!(problems.is_empty(), "the default config must report nothing: {problems:?}");
        assert_eq!(settings, Settings::default());
    }

    #[test]
    fn theme_mode_beats_the_named_theme() {
        let config =
            TuiConfig { theme_mode: Some("light".into()), theme: Some("dark".into()), ..tui() };
        let (settings, _) = Settings::resolve(&config);
        assert_eq!(settings.theme, Theme::Light);
    }

    #[test]
    fn auto_defers_to_the_named_theme() {
        let config =
            TuiConfig { theme_mode: Some("auto".into()), theme: Some("light".into()), ..tui() };
        let (settings, _) = Settings::resolve(&config);
        assert_eq!(settings.theme, Theme::Light);
    }

    #[test]
    fn a_named_theme_is_honoured() {
        let config = TuiConfig { theme: Some("light".into()), ..tui() };
        let (settings, _) = Settings::resolve(&config);
        assert_eq!(settings.theme, Theme::Light);
    }

    /// An unrecognised value must be *named*, not silently defaulted.
    ///
    /// The failure mode of a settings file is a value that parses as a string
    /// and does nothing; the user then cannot tell which setting is wrong.
    #[test]
    fn an_unknown_value_is_named_rather_than_silently_defaulted() {
        let config = TuiConfig { theme: Some("neon".into()), sidebar: "narrow".into(), ..tui() };
        let (settings, problems) = Settings::resolve(&config);
        assert_eq!(settings.theme, Theme::Dark);
        assert_eq!(settings.sidebar, Sidebar::Auto);
        assert_eq!(problems.len(), 2, "both bad values must be reported: {problems:?}");
        assert!(problems[0].contains("neon"), "the bad theme must be named: {problems:?}");
        assert!(problems[1].contains("narrow"), "the bad sidebar must be named: {problems:?}");
    }

    #[test]
    fn booleans_and_counts_pass_through() {
        let config = TuiConfig { mouse: false, show_thinking: false, sessions: 5, ..tui() };
        let (settings, problems) = Settings::resolve(&config);
        assert!(problems.is_empty());
        assert!(!settings.mouse);
        assert!(!settings.show_thinking);
        assert_eq!(settings.sessions, 5);
    }

    #[test]
    fn reasoning_expansion_comes_from_the_typed_config() {
        let config: Config = toml::from_str("[extensions.picogent.tui]\nthinking_expanded = true")
            .expect("host extension table parses");

        let (settings, problems) = Settings::from_config(&config);

        assert!(problems.is_empty());
        assert!(settings.thinking_expanded);
    }

    /// Zero sessions would be a sidebar that shows nothing and a `Tab` that
    /// goes nowhere, so it is floored rather than honoured.
    #[test]
    fn a_zero_session_count_is_floored() {
        let (settings, _) = Settings::resolve(&TuiConfig { sessions: 0, ..tui() });
        assert_eq!(settings.sessions, 1);
    }

    #[test]
    fn a_blank_value_is_not_an_unknown_one() {
        let config = TuiConfig { theme: Some("  ".into()), sidebar: "  ".into(), ..tui() };
        let (settings, problems) = Settings::resolve(&config);
        assert!(problems.is_empty(), "blank means unset, not wrong: {problems:?}");
        assert_eq!(settings.theme, Theme::Dark);
        assert_eq!(settings.sidebar, Sidebar::Auto);
    }
}
