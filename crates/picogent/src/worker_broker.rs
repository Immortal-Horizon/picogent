//! Picogent's transport for connecting sandbox workers to its daemon broker.

use futures_util::future::BoxFuture;
use neurust_tools::worker_runtime::{BoxedWorkerBrokerIo, WorkerBrokerConnector};

/// Socket path mounted into Picogent's Linux worker network namespace.
pub(crate) const WORKER_BROKER_SOCKET: &str = "/run/agent/broker.sock";

/// Opens the private IPC channel Picogent provisions for a worker.
pub struct PicogentWorkerBrokerConnector;

impl WorkerBrokerConnector for PicogentWorkerBrokerConnector {
    fn connect<'a>(&'a self) -> BoxFuture<'a, Result<BoxedWorkerBrokerIo, String>> {
        Box::pin(async {
            #[cfg(unix)]
            {
                tokio::net::UnixStream::connect(WORKER_BROKER_SOCKET)
                    .await
                    .map(|stream| Box::new(stream) as BoxedWorkerBrokerIo)
                    .map_err(|error| format!("cannot reach Picogent's egress broker: {error}"))
            }
            #[cfg(windows)]
            {
                let pipe = std::env::var("PICOGENT_WORKER_EGRESS_PIPE")
                    .map_err(|_| "Picogent did not provide the worker egress pipe".to_owned())?;
                tokio::net::windows::named_pipe::ClientOptions::new()
                    .open(&pipe)
                    .map(|stream| Box::new(stream) as BoxedWorkerBrokerIo)
                    .map_err(|error| format!("cannot reach Picogent's egress broker: {error}"))
            }
            #[cfg(not(any(unix, windows)))]
            {
                Err("Picogent's worker egress broker is unavailable on this platform".into())
            }
        })
    }
}
