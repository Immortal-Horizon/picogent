//! Picogent terminal UI.
//!
//! Split into modules so the view logic can be tested without a terminal:
//! `runtime` (wiring), `state` (the model), `palette` (colour), `ui` (rendering),
//! `loop_` (events).

pub mod loop_;
pub mod palette;
pub mod runtime;
pub mod state;
pub mod ui;