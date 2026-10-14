//! Picogent terminal UI.
//!
//! Split into modules so the view logic can be tested without a terminal:
//! `runtime` (wiring), `state` (the model), `jobs` (background output),
//! `palette` (colour), `ui` (rendering), `loop_` (events).

pub mod jobs;
pub mod loop_;
pub mod palette;
pub mod runtime;
pub mod settings;
pub mod state;
pub mod ui;
