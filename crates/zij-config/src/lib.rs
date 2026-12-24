//! Zij Agent's product configuration and policy definitions.
//!
//! This crate owns identity and paths, layered config loading and editing,
//! extension bundles, credential backend settings, prompt layers, and policy
//! values shared by the daemon and client-side applications. It does not
//! depend on daemon lifecycle, databases, or tool execution.

#[allow(unsafe_code)]
pub mod config_model;
pub mod credential_store;
pub mod extensions;
pub mod identity;
pub mod network;
pub mod paths;
pub mod prompt_layers;
pub mod prompt_policy;
pub mod security_policy;
