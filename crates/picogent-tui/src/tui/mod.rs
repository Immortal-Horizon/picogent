//! The terminal interface.
//!
//! Split into modules so the view logic can be tested without a terminal:
//! `state` (the model), `jobs` (background output), `palette` (colour),
//! `layout` (geometry), `ui` (rendering), `loop_` (events).
//!
//! `layout` is separate from `ui` because it holds no `Frame` and no `App`. Every
//! size a rectangle can be built from is decided there, which is what lets the
//! awkward ones — a terminal one row tall, a dialog wider than the screen — be
//! tested directly rather than discovered by someone with a small window.

pub mod context;
pub mod instruction_graph;
pub mod jobs;
pub mod layout;
pub mod loop_;
pub mod motion;
pub mod palette;
pub mod pending_prompts;
pub mod providers;
pub mod state;
pub mod ui;

pub use loop_::run;
