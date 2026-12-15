//! Linux worker runtime support for Picogent’s portable sandbox service.
//!
//! Bubblewrap and cgroup worker leases are implemented by the service adapter;
//! this crate owns Linux namespace setup needed by the worker runtime.

#[allow(unsafe_code)]
mod runtime;

pub use runtime::LinuxWorkerRuntimeHost;
