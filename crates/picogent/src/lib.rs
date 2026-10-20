//! Picogent: the product.
//!
//! One binary, two front ends. The terminal interface and the headless
//! commands are two views of one runtime, not two programs with two wirings:
//! they differ in what they do with the runtime, never in how it was built.
//!
//! The pieces are:
//!
//! - [`cli`] — the command tree, and the choice of front end.
//! - [`runtime`] — the wiring every front end shares.
//! - [`commands`] — the headless commands.
//! - [`tui`] — the terminal interface.
//! - [`settings`] — interface preferences, resolved from the config file once.
//! - [`theme`] — the product's theme, which the interface renders.

pub mod cli;
pub mod commands;
pub mod identity;
pub mod paths;
pub mod runtime;
pub mod settings;
pub mod theme;
pub mod tui;
