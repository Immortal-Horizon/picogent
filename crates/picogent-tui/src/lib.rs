//! Picogent's terminal frontend, implemented as a daemon IPC client.

pub use picogent_client::{
    checkpoints, coding_plan, config_model, daemon, paths, prompt_layers, security_policy,
    settings, theme,
};

pub mod runtime {
    pub use picogent_client::runtime::UiRuntime;
}

pub mod tui;
