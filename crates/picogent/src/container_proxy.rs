//! In-container proxy supervisor for network-enabled container calls.
//!
//! The container has no network interface. This process exposes loopback-only
//! HTTP and SOCKS5 listeners and forwards every requested destination through
//! the daemon's private egress socket.

use std::ffi::OsString;
use std::net::Ipv4Addr;
use tokio::net::{TcpListener, UnixStream};
use tokio::process::Command;
use tokio::task::JoinSet;

const BROKER_SOCKET: &str = "/run/picogent/egress.sock";
const MAX_ARGUMENTS: usize = 4096;
const MAX_ARGUMENT_BYTES: usize = 1024 * 1024;

struct ProxyCommand {
    execution_id: String,
    fence_generation: u64,
    command: Vec<OsString>,
}

fn parse_command(mut args: impl Iterator<Item = OsString>) -> Result<ProxyCommand, String> {
    let broker_flag = args.next().ok_or("container proxy is missing its broker path")?;
    let broker_path = args.next().ok_or("container proxy is missing its broker path")?;
    if broker_flag != "--broker" || broker_path != BROKER_SOCKET {
        return Err("container proxy broker path is invalid".into());
    }
    let execution_flag = args.next().ok_or("container proxy is missing its execution ID")?;
    let execution_id = args.next().ok_or("container proxy is missing its execution ID")?;
    let execution_id = execution_id
        .into_string()
        .map_err(|_| "container proxy execution ID is not valid UTF-8")?;
    if execution_flag != "--execution-id"
        || execution_id.len() > 128
        || !execution_id.starts_with("exec_")
        || !execution_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
    {
        return Err("container proxy execution ID is invalid".into());
    }
    let fence_flag = args.next().ok_or("container proxy is missing its fence generation")?;
    let fence = args.next().ok_or("container proxy is missing its fence generation")?;
    if fence_flag != "--fence-generation" {
        return Err("container proxy fence argument is invalid".into());
    }
    let fence_generation = fence
        .into_string()
        .map_err(|_| "container proxy fence generation is not valid UTF-8")?
        .parse::<u64>()
        .map_err(|_| "container proxy fence generation is invalid")?;
    if fence_generation == 0 || args.next().as_deref() != Some(std::ffi::OsStr::new("--")) {
        return Err("container proxy command separator is missing".into());
    }
    let command = args.collect::<Vec<_>>();
    if command.is_empty() || command.len() > MAX_ARGUMENTS {
        return Err("container proxy command has an invalid argument count".into());
    }
    let byte_count = command
        .iter()
        .try_fold(0usize, |sum, value| sum.checked_add(value.len()))
        .ok_or("container proxy command size overflow")?;
    if byte_count > MAX_ARGUMENT_BYTES || command[0].is_empty() {
        return Err("container proxy command exceeds the argument limit".into());
    }
    Ok(ProxyCommand { execution_id, fence_generation, command })
}

/// Run the in-container proxy supervisor and return the user command's exit code.
pub(crate) async fn run_stdio() -> Result<i32, String> {
    let command = parse_command(std::env::args_os().skip(1))?;
    let socks = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .map_err(|error| format!("cannot bind sandbox SOCKS proxy: {error}"))?;
    let http = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .map_err(|error| format!("cannot bind sandbox HTTP proxy: {error}"))?;
    let socks_address = socks.local_addr().map_err(|error| error.to_string())?;
    let http_address = http.local_addr().map_err(|error| error.to_string())?;

    // Prove the mounted socket is reachable before launching model-supplied code.
    drop(
        UnixStream::connect(BROKER_SOCKET)
            .await
            .map_err(|error| format!("cannot connect to the daemon egress broker: {error}"))?,
    );

    let (stop_proxy, stop_signal) = tokio::sync::oneshot::channel();
    let proxy_task = tokio::spawn(serve_proxies(
        socks,
        http,
        command.execution_id.clone(),
        command.fence_generation,
        stop_signal,
    ));

    let child = Command::new(&command.command[0])
        .args(command.command.iter().skip(1))
        .env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("HOME", "/tmp")
        .env("HTTP_PROXY", format!("http://{http_address}"))
        .env("HTTPS_PROXY", format!("http://{http_address}"))
        .env("ALL_PROXY", format!("socks5h://{socks_address}"))
        .env("http_proxy", format!("http://{http_address}"))
        .env("https_proxy", format!("http://{http_address}"))
        .env("all_proxy", format!("socks5h://{socks_address}"))
        .env("NO_PROXY", "localhost,127.0.0.1,::1")
        .env("no_proxy", "localhost,127.0.0.1,::1")
        .kill_on_drop(true)
        .spawn();
    let mut child = match child {
        Ok(child) => child,
        Err(error) => {
            let _ = stop_proxy.send(());
            let _ = proxy_task.await;
            return Err(format!("cannot start the admitted container command: {error}"));
        }
    };
    let status = child.wait().await;
    let _ = stop_proxy.send(());
    proxy_task.await.map_err(|error| format!("sandbox proxy task failed: {error}"))?;
    let status =
        status.map_err(|error| format!("cannot wait for the container command: {error}"))?;
    Ok(status.code().unwrap_or(1))
}

async fn serve_proxies(
    socks: TcpListener,
    http: TcpListener,
    execution_id: String,
    fence_generation: u64,
    mut stop: tokio::sync::oneshot::Receiver<()>,
) {
    let mut handlers = JoinSet::new();
    loop {
        tokio::select! {
            _ = &mut stop => break,
            accepted = socks.accept() => match accepted {
                Ok((client, _)) => {
                    let execution_id = execution_id.clone();
                    handlers.spawn(async move {
                        let broker = UnixStream::connect(BROKER_SOCKET)
                            .await
                            .map_err(|error| format!("cannot connect to egress broker: {error}"))?;
                        neurust::tool::worker::serve_socks5_connection(
                            client, broker, &execution_id, fence_generation,
                        ).await
                    });
                }
                Err(_) => break,
            },
            accepted = http.accept() => match accepted {
                Ok((client, _)) => {
                    let execution_id = execution_id.clone();
                    handlers.spawn(async move {
                        let broker = UnixStream::connect(BROKER_SOCKET)
                            .await
                            .map_err(|error| format!("cannot connect to egress broker: {error}"))?;
                        neurust::tool::worker::serve_http_proxy_connection(
                            client, broker, &execution_id, fence_generation,
                        ).await
                    });
                }
                Err(_) => break,
            },
            Some(_) = handlers.join_next(), if !handlers.is_empty() => {}
        }
    }
    handlers.abort_all();
    while handlers.join_next().await.is_some() {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_command_requires_fixed_broker_and_fenced_command() {
        let good = [
            "--broker",
            BROKER_SOCKET,
            "--execution-id",
            "exec_123",
            "--fence-generation",
            "1",
            "--",
            "/bin/sh",
            "-c",
            "printf ok",
        ]
        .into_iter()
        .map(OsString::from);
        let parsed = parse_command(good).expect("fixed proxy envelope");
        assert_eq!(parsed.execution_id, "exec_123");
        assert_eq!(parsed.fence_generation, 1);
        assert_eq!(parsed.command.len(), 3);

        let bad_socket = ["--broker", "/tmp/attacker.sock"].into_iter().map(OsString::from);
        assert!(parse_command(bad_socket).is_err());
    }
}
