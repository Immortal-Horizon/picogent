//! Resolved TUI settings, read once from config.
//!
//! `TuiConfig` was parsed, validated and serialised by the config layer and
//! then dropped: `Runtime::with_store` loaded it, wired the store and the MCP
//! servers from it, and let it go. Every one of its seven fields was dead, so a
//! user who set `tui.showThinking: false` got a config file that read back
//! correctly and a UI that ignored it.
//!
//! This module is the other half of the fix. It resolves the strings to values
//! **once**, at startup, and says what it did with anything it did not
//! understand — because the failure mode of a settings file is a value that
//! validates as a string and silently does nothing, which is exactly what
//! happened here.
//!
//! Unknown values fall back to the default and are reported in
//! [`Settings::problems`], so `/config` or a warning can name them. Silently
//! substituting a default for `"sidebar": "narrow"` would leave the user
//! hunting for a setting that appears to be set.

use crate::state::Theme;
use picogent_core::config::{Config, TuiConfig};

/// Whether the session list can be opened at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sidebar {
    /// The panel opens on demand, as it always has.
    Auto,
    /// No session panel. The session list is still reachable by index; what is
    /// gone is the full-screen view of it.
    Hidden,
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
    pub show_thinking: bool,
    /// How many recent sessions the sidebar lists.
    pub sessions: usize,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            theme: Theme::Dark,
            mouse: true,
            sidebar: Sidebar::Auto,
            show_thinking: true,
            sessions: 20,
        }
    }
}

impl Settings {
    /// Resolves `tui` from config, falling back to the top-level `theme`.
    ///
    /// `tui.theme` wins, then the top-level `theme`, then dark. Two places to
    /// name a theme looks redundant, and it is — but both fields already
    /// existed and were both dead, so deleting one is a schema change and
    /// honouring both is a bug fix. The precedence is documented here so it is
    /// not a surprise.
    pub fn from_config(config: &Config) -> (Settings, Vec<String>) {
        Self::resolve(&config.tui, config.theme.as_deref())
    }

    fn resolve(tui: &TuiConfig, top_level_theme: Option<&str>) -> (Settings, Vec<String>) {
        let mut problems = Vec::new();
        let mut settings = Settings::default();

        // `theme_mode` names the same choice as `theme` and is the more explicit
        // of the two, so it wins. "auto" means "no preference" and defers.
        let mode = tui.theme_mode.as_deref().map(str::trim).filter(|m| !m.is_empty());
        let named =
            tui.theme.as_deref().or(top_level_theme).map(str::trim).filter(|t| !t.is_empty());

        // "auto" and "absent" both mean "no preference expressed here", so both defer
        // to the named theme. Treating "auto" as "use the default" instead would
        // make it silently override an explicit `tui.theme`.
        let chosen = match mode {
            Some(value) if !value.eq_ignore_ascii_case("auto") => Some((value, "tui.themeMode")),
            _ => named.map(|value| (value, "tui.theme")),
        };

        if let Some((value, field)) = chosen {
            match value.to_ascii_lowercase().as_str() {
                "dark" => settings.theme = Theme::Dark,
                "light" => settings.theme = Theme::Light,
                other => problems.push(format!(
                    "{field}: `{other}` is not a theme. Use \"dark\" or \"light\"; using dark."
                )),
            }
        }

        settings.sidebar = match tui.sidebar.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Sidebar::Auto,
            "hidden" | "off" | "none" => Sidebar::Hidden,
            other => {
                problems.push(format!(
                    "tui.sidebar: `{other}` is not a mode. Use \"auto\" or \"hidden\"; using auto."
                ));
                Sidebar::Auto
            }
        };

        settings.mouse = tui.mouse;
        settings.show_thinking = tui.show_thinking;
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
        let (settings, problems) = Settings::resolve(&tui(), None);
        assert!(problems.is_empty(), "the default config must report nothing: {problems:?}");
        assert_eq!(settings, Settings::default());
    }

    #[test]
    fn theme_mode_beats_theme_and_the_top_level() {
        let config =
            TuiConfig { theme_mode: Some("light".into()), theme: Some("dark".into()), ..tui() };
        let (settings, _) = Settings::resolve(&config, Some("dark"));
        assert_eq!(settings.theme, Theme::Light);
    }

    #[test]
    fn auto_defers_to_the_named_theme() {
        let config =
            TuiConfig { theme_mode: Some("auto".into()), theme: Some("light".into()), ..tui() };
        let (settings, _) = Settings::resolve(&config, None);
        assert_eq!(settings.theme, Theme::Light);
    }

    #[test]
    fn the_top_level_theme_is_honoured_when_the_tui_has_none() {
        let (settings, _) = Settings::resolve(&tui(), Some("light"));
        assert_eq!(settings.theme, Theme::Light);
    }

    /// An unrecognised value must be *named*, not silently defaulted.
    ///
    /// The failure mode of a settings file is a value that parses as a string
    /// and does nothing; the user then cannot tell which setting is wrong.
    #[test]
    fn an_unknown_value_is_named_rather_than_silently_defaulted() {
        let config = TuiConfig { theme: Some("neon".into()), sidebar: "narrow".into(), ..tui() };
        let (settings, problems) = Settings::resolve(&config, None);
        assert_eq!(settings.theme, Theme::Dark);
        assert_eq!(settings.sidebar, Sidebar::Auto);
        assert_eq!(problems.len(), 2, "both bad values must be reported: {problems:?}");
        assert!(problems[0].contains("neon"), "the bad theme must be named: {problems:?}");
        assert!(problems[1].contains("narrow"), "the bad sidebar must be named: {problems:?}");
    }

    #[test]
    fn booleans_and_counts_pass_through() {
        let config = TuiConfig { mouse: false, show_thinking: false, sessions: 5, ..tui() };
        let (settings, problems) = Settings::resolve(&config, None);
        assert!(problems.is_empty());
        assert!(!settings.mouse);
        assert!(!settings.show_thinking);
        assert_eq!(settings.sessions, 5);
    }

    /// Zero sessions would be a sidebar that shows nothing and a `Tab` that
    /// goes nowhere, so it is floored rather than honoured.
    #[test]
    fn a_zero_session_count_is_floored() {
        let (settings, _) = Settings::resolve(&TuiConfig { sessions: 0, ..tui() }, None);
        assert_eq!(settings.sessions, 1);
    }

    #[test]
    fn a_blank_value_is_not_an_unknown_one() {
        let config = TuiConfig { theme: Some("  ".into()), sidebar: "  ".into(), ..tui() };
        let (settings, problems) = Settings::resolve(&config, None);
        assert!(problems.is_empty(), "blank means unset, not wrong: {problems:?}");
        assert_eq!(settings.theme, Theme::Dark);
        assert_eq!(settings.sidebar, Sidebar::Auto);
    }
}
