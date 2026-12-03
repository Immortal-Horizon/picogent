//! Linux executor for the closed Neurust worker protocol.
//!
//! This module is the only path from an admitted tool call to a sandboxed
//! process. Unsupported hosts keep Neurust's fail-closed compatibility
//! executor.

use crate::egress_broker::{self, ExecutionGrant};
use crate::worker_sandbox::ToolExecutionRoute;
use crate::worker_sandbox::execution_route;
use crate::worker_sandbox::{
    BrokerSocket, CgroupLease, GatedWorker, VerifiedBubblewrap, VerifiedWorker, WorkerLimits,
    WorkspaceGrant, bubblewrap_arguments, spawn_gated,
};
use futures_util::future::BoxFuture;
use neurust::error::Error;
use neurust::tool::worker::{WorkerOutcome, read_response, write_request};
use neurust::tool::{Tool, ToolContext, ToolExecutionCapabilities, ToolExecutor, ToolOutput};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::net::UnixListener;
use tokio::task::JoinSet;

pub(crate) struct LinuxSandboxExecutor {
    bubblewrap: tokio::sync::OnceCell<VerifiedBubblewrap>,
}

impl LinuxSandboxExecutor {
    pub(crate) fn new() -> Self {
        Self { bubblewrap: tokio::sync::OnceCell::new() }
    }

    async fn bubblewrap(&self) -> Result<&VerifiedBubblewrap, String> {
        self.bubblewrap.get_or_try_init(VerifiedBubblewrap::discover_and_verify).await
    }

    pub(crate) async fn verify_backend(&self) -> Result<(), String> {
        self.bubblewrap().await?;
        CgroupLease::create(WorkerLimits {
            memory_bytes: 256 * 1024 * 1024,
            process_count: 1,
            timeout: Duration::from_secs(5),
            output_bytes: 1,
        })?
        .kill_and_remove()
        .await
    }

    async fn execute_worker(
        &self,
        tool: Arc<dyn Tool>,
        context: &ToolContext,
        input: Value,
        capabilities: ToolExecutionCapabilities,
    ) -> Result<ToolOutput, String> {
        let execution_id = format!("exec_{}", neurust::id::ascending());
        let request = capabilities.worker_request(
            tool.as_ref(),
            input,
            execution_id.clone(),
            1,
            context.session_id.clone(),
            capabilities.policy_generation,
            context.call_id.clone(),
        )?;
        let limits = WorkerLimits {
            memory_bytes: request.capabilities.memory_bytes,
            process_count: request.capabilities.process_count,
            timeout: Duration::from_millis(request.capabilities.timeout_ms),
            output_bytes: request.capabilities.output_bytes as usize,
        }
        .validate()?;
        let deadline = tokio::time::Instant::now() + limits.timeout;
        let policy = capabilities.egress_policy(tool.name());
        let mut endpoint = create_broker_listener(&execution_id)?;
        let broker = BrokerSocket::verify(&endpoint.socket_path)?;
        let workspace = WorkspaceGrant::from_admitted_path(
            &context.workspace_root,
            request.capabilities.workspace,
            &capabilities.approved_external_paths,
        )?;
        let worker = VerifiedWorker::current_executable()?;
        let bwrap = tokio::time::timeout_at(deadline, self.bubblewrap())
            .await
            .map_err(|_| "sandbox worker timed out during sandbox verification".to_owned())??;
        let plan = bubblewrap_arguments(bwrap, &worker, &workspace, &broker)?;
        let cgroup = CgroupLease::create(limits)?;
        let mut process = tokio::time::timeout_at(deadline, spawn_gated(&plan, cgroup))
            .await
            .map_err(|_| "sandbox worker timed out during startup".to_owned())??;

        let stdin = process
            .take_stdin()
            .ok_or_else(|| "sandbox worker stdin was not created".to_owned())?;
        let stdout = process
            .take_stdout()
            .ok_or_else(|| "sandbox worker stdout was not created".to_owned())?;
        let stderr = process.take_stderr();
        let stderr_task = stderr.map(|stream| tokio::spawn(drain_capped(stream, 64 * 1024)));
        let (stop_broker, broker_stop) = tokio::sync::oneshot::channel();
        let broker_task = tokio::spawn(serve_broker(
            endpoint.listener.take().expect("broker listener is present"),
            policy,
            tool.name().to_owned(),
            execution_id,
            request.fence_generation,
            broker_stop,
        ));

        let exchange = async {
            let mut stdin = stdin;
            let mut stdout = stdout;
            write_request(&mut stdin, &request).await?;
            drop(stdin);
            let response = read_response(&mut stdout, &request).await?;
            Ok::<_, String>(response)
        };
        tokio::pin!(exchange);

        let outcome = tokio::select! {
            response = &mut exchange => response,
            () = tokio::time::sleep_until(deadline) => Err("sandbox worker timed out".to_owned()),
            () = wait_interrupt(context.interrupt.as_deref()) => Err("sandbox worker was cancelled".to_owned()),
        };

        if outcome.is_err() {
            let _ = stop_broker.send(());
            let _ = process.terminate_and_reap().await;
            let _ = broker_task.await;
            if let Some(stderr_task) = stderr_task {
                let _ = stderr_task.await;
            }
            return outcome.and_then(|_| unreachable!());
        }

        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let status = process.wait_and_reap(remaining).await;
        let _ = stop_broker.send(());
        let broker_result = broker_task.await.map_err(|error| error.to_string())?;
        if let Some(stderr_task) = stderr_task {
            let _ = stderr_task.await;
        }
        let status = status?;
        if !status.success() {
            return Err(format!("sandbox worker exited with status {status}"));
        }
        let response = outcome?;
        match response.outcome {
            WorkerOutcome::Completed { output } => Ok(output),
            WorkerOutcome::Failed { kind, message } => Err(format!("{kind:?}: {message}")),
        }
        .and_then(|output| broker_result.map(|()| output))
    }
}

impl ToolExecutor for LinuxSandboxExecutor {
    fn execute<'a>(
        &'a self,
        tool: Arc<dyn Tool>,
        context: &'a ToolContext,
        input: Value,
        capabilities: ToolExecutionCapabilities,
    ) -> BoxFuture<'a, neurust::Result<ToolOutput>> {
        Box::pin(async move {
            match execution_route(tool.as_ref()) {
                ToolExecutionRoute::DaemonService => return tool.execute(context, input).await,
                ToolExecutionRoute::Reject => {
                    return Err(Error::tool(
                        tool.name(),
                        "has no verified isolated worker contract",
                    ));
                }
                ToolExecutionRoute::Worker => {}
            }
            self.execute_worker(tool.clone(), context, input, capabilities)
                .await
                .map_err(|error| Error::tool(tool.name(), error))
        })
    }
}

struct BrokerEndpoint {
    socket_path: PathBuf,
    listener: Option<UnixListener>,
}

impl Drop for BrokerEndpoint {
    fn drop(&mut self) {
        self.listener.take();
        if let Some(directory) = self.socket_path.parent() {
            let _ = std::fs::remove_dir_all(directory);
        }
    }
}

fn create_broker_listener(execution_id: &str) -> Result<BrokerEndpoint, String> {
    use std::os::unix::fs::PermissionsExt;

    let directory = crate::paths::state_dir().join("runtime").join("workers").join(execution_id);
    std::fs::create_dir_all(&directory)
        .map_err(|error| format!("cannot create private broker directory: {error}"))?;
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))
        .map_err(|error| format!("cannot secure private broker directory: {error}"))?;
    let socket_path = directory.join("broker.sock");
    let listener = UnixListener::bind(&socket_path)
        .map_err(|error| format!("cannot create worker broker socket: {error}"))?;
    if let Err(error) =
        std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600))
    {
        drop(listener);
        let _ = std::fs::remove_dir_all(&directory);
        return Err(format!("cannot secure worker broker socket: {error}"));
    }
    Ok(BrokerEndpoint { socket_path, listener: Some(listener) })
}

async fn serve_broker(
    listener: UnixListener,
    policy: neurust::permission::ToolAccessPolicy,
    tool: String,
    execution_id: String,
    fence_generation: u64,
    mut stop: tokio::sync::oneshot::Receiver<()>,
) -> Result<(), String> {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            _ = &mut stop => break,
            accepted = listener.accept() => {
                let (stream, _) = accepted.map_err(|error| format!("worker broker accept failed: {error}"))?;
                let policy = policy.clone();
                let tool = tool.clone();
                let execution_id = execution_id.clone();
                connections.spawn(async move {
                    egress_broker::serve_connection(
                        stream,
                        ExecutionGrant {
                            execution_id: &execution_id,
                            fence_generation,
                            tool: &tool,
                            policy: &policy,
                        },
                    )
                    .await
                });
            }
            Some(result) = connections.join_next(), if !connections.is_empty() => {
                if let Err(error) = result {
                    tracing::debug!(target: "picogent::worker", %error, "egress broker connection task failed");
                }
            }
        }
    }
    connections.abort_all();
    while connections.join_next().await.is_some() {}
    Ok(())
}

async fn wait_interrupt(interrupt: Option<&std::sync::atomic::AtomicBool>) {
    use std::sync::atomic::Ordering;
    loop {
        if interrupt.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn drain_capped<R>(mut reader: R, limit: usize)
where
    R: AsyncRead + Unpin,
{
    let mut retained = Vec::with_capacity(limit);
    let mut buffer = [0_u8; 4096];
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(count) => {
                let remaining = limit.saturating_sub(retained.len());
                retained.extend_from_slice(&buffer[..count.min(remaining)]);
            }
        }
    }
}
