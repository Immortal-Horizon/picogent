//! Picogent's terminal frontend, implemented as a daemon IPC client.

pub use picogent_client::{
    checkpoints, config_model, daemon, paths, security_policy, settings, theme,
};

pub mod runtime {
    pub use picogent_client::runtime::UiRuntime;
}

pub mod tui;
