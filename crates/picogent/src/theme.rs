//! The theme.
//!
//! Dark or light, and nothing else. The choice belongs to the product because
//! the configuration file names it — there is a top-level `theme` key as well as
//! the one under `tui` — and the interface renders it.

/// Which of the two colour schemes to draw with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Theme {
    /// The dark scheme.
    Dark,
    /// The light scheme.
    Light,
}
