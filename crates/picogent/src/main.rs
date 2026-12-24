//! The one entry point.
//!
//! `picogent` with no arguments opens the terminal interface; `picogent run
//! "..."` is headless. They are the same program, built the same way, and
//! they differ only in what they do with the runtime.
//!
//! The dispatch itself is in the library, so that the wiring is testable and
//! the binary is only the shell around it.

use clap::Parser;
use picogent::cli::Cli;

fn main() {
    #[cfg(target_os = "linux")]
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("__checkpoint_worker")) {
        init_tracing();
        if let Err(error) = picogent::checkpoint_worker::run_stdio() {
            eprintln!("picogent checkpoint worker: {error}");
            std::process::exit(1);
        }
        return;
    }

    #[cfg(any(target_os = "linux", windows))]
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("__browser_worker")) {
        let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(runtime) => runtime,
            Err(error) => {
                eprintln!("picogent browser worker: cannot start async runtime: {error}");
                std::process::exit(1);
            }
        };
        if let Err(error) = runtime.block_on(picogent::browser_worker::run_stdio()) {
            eprintln!("picogent browser worker: {error}");
            std::process::exit(1);
        }
        return;
    }

    #[cfg(any(target_os = "linux", windows))]
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("__lsp_worker")) {
        let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(runtime) => runtime,
            Err(error) => {
                eprintln!("picogent LSP worker: cannot start async runtime: {error}");
                std::process::exit(1);
            }
        };
        if let Err(error) = runtime.block_on(picogent_tools::tool::lsp::run_stdio()) {
            eprintln!("picogent LSP worker: {error}");
            std::process::exit(1);
        }
        return;
    }

    #[cfg(target_os = "linux")]
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("__worker")) {
        let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(runtime) => runtime,
            Err(error) => {
                eprintln!("picogent worker: cannot start async runtime: {error}");
                std::process::exit(1);
            }
        };
        if let Err(error) =
            runtime.block_on(picogent_tools::worker_runtime::run_stdio_with_broker_and_host(
                std::sync::Arc::new(picogent_engine::PicogentWorkerBrokerConnector),
                std::sync::Arc::new(picogent_engine::LinuxWorkerRuntimeHost),
            ))
        {
            eprintln!("picogent worker: {error}");
            std::process::exit(1);
        }
        return;
    }

    #[cfg(windows)]
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("__worker")) {
        let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(runtime) => runtime,
            Err(error) => {
                eprintln!("picogent worker: cannot start async runtime: {error}");
                std::process::exit(1);
            }
        };
        if let Err(error) =
            runtime.block_on(picogent_tools::worker_runtime::run_stdio_with_broker_and_host(
                std::sync::Arc::new(picogent_engine::PicogentWorkerBrokerConnector),
                std::sync::Arc::new(picogent_engine::WindowsWorkerRuntimeHost::new()),
            ))
        {
            eprintln!("picogent worker: {error}");
            std::process::exit(1);
        }
        return;
    }

    #[cfg(target_os = "linux")]
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("__shell_job")) {
        let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(runtime) => runtime,
            Err(error) => {
                eprintln!("picogent shell worker: cannot start async runtime: {error}");
                std::process::exit(1);
            }
        };
        match runtime.block_on(
            picogent_tools::worker_runtime::run_shell_job_stdio_with_broker_and_host(
                std::sync::Arc::new(picogent_engine::PicogentWorkerBrokerConnector),
                std::sync::Arc::new(picogent_engine::LinuxWorkerRuntimeHost),
            ),
        ) {
            Ok(0) => {}
            Ok(code) => std::process::exit(code),
            Err(error) => {
                eprintln!("picogent shell worker: {error}");
                std::process::exit(1);
            }
        }
        return;
    }

    #[cfg(target_os = "linux")]
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("__mcp_worker")) {
        let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(runtime) => runtime,
            Err(error) => {
                eprintln!("picogent MCP worker: cannot start async runtime: {error}");
                std::process::exit(1);
            }
        };
        if let Err(error) =
            runtime.block_on(picogent_tools::worker_runtime::run_mcp_stdio_with_broker_and_host(
                std::sync::Arc::new(picogent_engine::PicogentWorkerBrokerConnector),
                std::sync::Arc::new(picogent_engine::LinuxWorkerRuntimeHost),
            ))
        {
            eprintln!("picogent MCP worker: {error}");
            std::process::exit(1);
        }
        return;
    }

    #[cfg(target_os = "freebsd")]
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("__worker")) {
        if let Err(error) = picogent_engine::freebsd_worker::enter_worker_capability_mode() {
            eprintln!("picogent worker: {error}");
            std::process::exit(1);
        }
        let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(runtime) => runtime,
            Err(error) => {
                eprintln!("picogent worker: cannot start async runtime: {error}");
                std::process::exit(1);
            }
        };
        if let Err(error) =
            runtime.block_on(picogent_tools::worker_runtime::run_stdio_with_broker_and_host(
                std::sync::Arc::new(picogent_engine::PicogentWorkerBrokerConnector),
                std::sync::Arc::new(picogent_engine::BsdWorkerRuntimeHost),
            ))
        {
            eprintln!("picogent worker: {error}");
            std::process::exit(1);
        }
        return;
    }

    #[cfg(target_os = "openbsd")]
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("__worker")) {
        if let Err(error) = picogent_engine::openbsd_worker::enter_worker_capability_mode() {
            eprintln!("picogent worker: {error}");
            std::process::exit(1);
        }
        let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(runtime) => runtime,
            Err(error) => {
                eprintln!("picogent worker: cannot start async runtime: {error}");
                std::process::exit(1);
            }
        };
        if let Err(error) =
            runtime.block_on(picogent_tools::worker_runtime::run_stdio_with_broker_and_host(
                std::sync::Arc::new(picogent_engine::PicogentWorkerBrokerConnector),
                std::sync::Arc::new(picogent_engine::BsdWorkerRuntimeHost),
            ))
        {
            eprintln!("picogent worker: {error}");
            std::process::exit(1);
        }
        return;
    }

    init_tracing();

    let parser = std::thread::Builder::new()
        .name("picogent-cli-parse".into())
        .stack_size(8 * 1024 * 1024)
        .spawn(Cli::parse)
        .unwrap_or_else(|error| {
            eprintln!("picogent: cannot start CLI parser: {error}");
            std::process::exit(1);
        });
    let cli = parser.join().unwrap_or_else(|_| {
        eprintln!("picogent: CLI parser thread failed");
        std::process::exit(1);
    });

    match picogent::dispatch(cli) {
        Ok(()) => {}
        Err(message) => {
            eprintln!("picogent: {message}");
            std::process::exit(1);
        }
    }
}

/// `PICOGENT_LOG` enables diagnostics; stdout stays reserved for output.
///
/// The subscriber is installed here and not in the library: a library that
/// installs one takes the choice away from whoever uses it, and two libraries
/// in one process both installing one is a panic at startup.
fn init_tracing() {
    let Ok(filter) = std::env::var("PICOGENT_LOG") else {
        return;
    };
    if filter.is_empty() {
        return;
    }
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new(filter))
        .with_writer(std::io::stderr)
        .init();
}
