//! Picogent's transport for connecting sandbox workers to its daemon broker.

use futures_util::future::BoxFuture;
use picogent_tools::worker_runtime::{BoxedWorkerBrokerIo, WorkerBrokerConnector};

/// Socket path mounted into Picogent's Linux worker network namespace.
/// Opens the private IPC channel Picogent provisions for a worker.
pub struct PicogentWorkerBrokerConnector;

#[cfg(windows)]
fn inherited_pipe_handle(name: &str) -> Result<std::os::windows::io::OwnedHandle, String> {
    use std::os::windows::io::FromRawHandle;

    let value = std::env::var(name).map_err(|_| format!("Picogent did not provide {name}"))?;
    let raw = value.parse::<usize>().map_err(|_| format!("Picogent provided an invalid {name}"))?;
    if raw == 0 || raw == usize::MAX {
        return Err(format!("Picogent provided an invalid {name}"));
    }
    // SAFETY: the launcher placed this inheritable handle in the exact child
    // handle list and transfers ownership to the worker runtime once.
    Ok(unsafe { std::os::windows::io::OwnedHandle::from_raw_handle(raw as *mut _) })
}

impl WorkerBrokerConnector for PicogentWorkerBrokerConnector {
    fn connect<'a>(&'a self) -> BoxFuture<'a, Result<BoxedWorkerBrokerIo, String>> {
        Box::pin(async {
            #[cfg(target_os = "linux")]
            {
                let socket = std::env::var_os("PICOGENT_WORKER_BROKER_SOCKET")
                    .unwrap_or_else(|| picogent_sandbox_linux::WORKER_BROKER_SOCKET.into());
                tokio::net::UnixStream::connect(socket)
                    .await
                    .map(|stream| Box::new(stream) as BoxedWorkerBrokerIo)
                    .map_err(|error| format!("cannot reach Picogent's egress broker: {error}"))
            }
            #[cfg(all(unix, not(target_os = "linux")))]
            {
                Err("Picogent's worker egress broker is unavailable on this platform".into())
            }
            #[cfg(windows)]
            {
                use std::sync::OnceLock;
                use tokio::sync::Mutex;

                static MUX: OnceLock<
                    Result<Mutex<picogent_sandbox_windows::worker_pipe_mux::WorkerPipeMux>, String>,
                > = OnceLock::new();
                let mux = MUX.get_or_init(|| {
                    let read = inherited_pipe_handle("PICOGENT_EGRESS_READ_HANDLE")?;
                    let write = inherited_pipe_handle("PICOGENT_EGRESS_WRITE_HANDLE")?;
                    let read = tokio::fs::File::from_std(std::fs::File::from(read));
                    let write = tokio::fs::File::from_std(std::fs::File::from(write));
                    Ok(Mutex::new(
                        picogent_sandbox_windows::worker_pipe_mux::WorkerPipeMux::client(
                            read, write,
                        ),
                    ))
                });
                let mux = mux.as_ref().map_err(|error| error.clone())?;
                let stream = mux.lock().await.open().await?;
                Ok(Box::new(stream) as BoxedWorkerBrokerIo)
            }
            #[cfg(not(any(unix, windows)))]
            {
                Err("Picogent's worker egress broker is unavailable on this platform".into())
            }
        })
    }
}
