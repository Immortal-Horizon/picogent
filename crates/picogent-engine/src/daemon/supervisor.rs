//! Ownership and bounded shutdown for daemon-owned long-lived tasks.

use std::future::Future;
use std::time::Duration;
use tokio::sync::watch;
use tokio::task::{JoinError, JoinSet};

const CONNECTION_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
const SCHEDULER_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);
const SCHEDULER_RESTART_INITIAL_DELAY: Duration = Duration::from_millis(250);
const SCHEDULER_RESTART_MAX_DELAY: Duration = Duration::from_secs(10);
const MAX_CONNECTION_TASKS: usize = 256;

pub(super) struct DaemonSupervisor {
    shutdown: watch::Sender<bool>,
    connections: JoinSet<()>,
    schedulers: JoinSet<()>,
}

impl DaemonSupervisor {
    pub(super) fn new() -> (Self, watch::Receiver<bool>) {
        let (shutdown, receiver) = watch::channel(false);
        (Self { shutdown, connections: JoinSet::new(), schedulers: JoinSet::new() }, receiver)
    }

    pub(super) fn subscribe(&self) -> watch::Receiver<bool> {
        self.shutdown.subscribe()
    }

    pub(super) fn shutdown_sender(&self) -> watch::Sender<bool> {
        self.shutdown.clone()
    }

    pub(super) fn request_shutdown(&self) {
        let _ = self.shutdown.send(true);
    }

    pub(super) fn spawn_connection<F>(&mut self, task: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        if self.connections.len() >= MAX_CONNECTION_TASKS {
            tracing::warn!(
                target: "picogent::daemon",
                limit = MAX_CONNECTION_TASKS,
                "daemon connection limit reached; closing accepted connection"
            );
            return;
        }
        self.connections.spawn(task);
    }

    pub(super) fn spawn_scheduler<F, Fut>(&mut self, factory: F)
    where
        F: Fn(watch::Receiver<bool>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let mut shutdown = self.subscribe();
        self.schedulers.spawn(async move {
            let mut restart_delay = SCHEDULER_RESTART_INITIAL_DELAY;
            loop {
                if *shutdown.borrow() {
                    return;
                }

                let future = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    factory(shutdown.clone())
                }));
                let mut task = match future {
                    Ok(future) => tokio::spawn(future),
                    Err(payload) => {
                        let message = payload
                            .downcast_ref::<&str>()
                            .copied()
                            .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                            .unwrap_or("scheduler factory panicked");
                        tracing::error!(
                            target: "picogent::scheduler",
                            error = message,
                            "scheduler factory failed; restarting it"
                        );
                        tokio::select! {
                            _ = tokio::time::sleep(restart_delay) => {}
                            changed = shutdown.changed() => {
                                if changed.is_err() || *shutdown.borrow() {
                                    return;
                                }
                            }
                        }
                        restart_delay =
                            restart_delay.saturating_mul(2).min(SCHEDULER_RESTART_MAX_DELAY);
                        continue;
                    }
                };
                tokio::select! {
                    result = &mut task => match result {
                        Ok(()) => tracing::warn!(
                            target: "picogent::scheduler",
                            "scheduler task exited unexpectedly; restarting it"
                        ),
                        Err(error) => tracing::error!(
                            target: "picogent::scheduler",
                            %error,
                            "scheduler task failed; restarting it"
                        ),
                    },
                    changed = shutdown.changed() => {
                        if changed.is_err() || *shutdown.borrow() {
                            // The child has the same shutdown receiver and may need
                            // to stop active runs and persist their outcomes. Give it
                            // the scheduler drain window before forcefully aborting.
                            match tokio::time::timeout(SCHEDULER_DRAIN_TIMEOUT, &mut task).await {
                                Ok(result) => log_task_result(
                                    "scheduler task failed during shutdown",
                                    result,
                                ),
                                Err(_) => {
                                    tracing::warn!(
                                        target: "picogent::scheduler",
                                        "scheduler task exceeded shutdown deadline; aborting it"
                                    );
                                    task.abort();
                                    let _ = task.await;
                                }
                            }
                            return;
                        }
                    }
                }

                if *shutdown.borrow() {
                    return;
                }
                tokio::select! {
                    _ = tokio::time::sleep(restart_delay) => {}
                    changed = shutdown.changed() => {
                        if changed.is_err() || *shutdown.borrow() {
                            return;
                        }
                    }
                }
                restart_delay = restart_delay.saturating_mul(2).min(SCHEDULER_RESTART_MAX_DELAY);
            }
        });
    }

    pub(super) async fn wait_for_completion(&mut self) {
        tokio::select! {
            Some(result) = self.connections.join_next(), if !self.connections.is_empty() => {
                log_task_result("daemon connection task failed", result);
            }
            Some(result) = self.schedulers.join_next(), if !self.schedulers.is_empty() => {
                log_task_result("scheduler task failed", result);
            }
            else => std::future::pending::<()>().await,
        }
    }

    pub(super) async fn drain(&mut self) {
        drain_set(
            &mut self.schedulers,
            SCHEDULER_DRAIN_TIMEOUT,
            "schedulers exceeded shutdown deadline; aborting remaining tasks",
        )
        .await;
        drain_set(
            &mut self.connections,
            CONNECTION_DRAIN_TIMEOUT,
            "daemon connections exceeded shutdown deadline; aborting remaining tasks",
        )
        .await;
    }
}

async fn drain_set(tasks: &mut JoinSet<()>, timeout: Duration, timeout_message: &'static str) {
    if tokio::time::timeout(timeout, async {
        while let Some(result) = tasks.join_next().await {
            log_task_result("daemon task failed during shutdown", result);
        }
    })
    .await
    .is_err()
    {
        tracing::warn!(target: "picogent::daemon", "{timeout_message}");
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
    }
}

fn log_task_result(message: &'static str, result: Result<(), JoinError>) {
    if let Err(error) = result {
        tracing::warn!(target: "picogent::daemon", %error, "{message}");
    }
}

#[cfg(test)]
#[tokio::test]
async fn supervisor_reaps_completed_connection_tasks() {
    let (mut supervisor, _receiver) = DaemonSupervisor::new();
    supervisor.spawn_connection(async {});

    tokio::time::timeout(Duration::from_secs(1), supervisor.wait_for_completion())
        .await
        .expect("completion notification");

    assert!(supervisor.connections.is_empty());
}

#[cfg(test)]
#[tokio::test]
async fn supervisor_aborts_connection_tasks_after_shutdown_deadline() {
    let (mut supervisor, _receiver) = DaemonSupervisor::new();
    supervisor.spawn_connection(async {
        std::future::pending::<()>().await;
    });
    // Keep the test fast while exercising the same drain path as daemon shutdown.
    drain_set(
        &mut supervisor.connections,
        Duration::from_millis(10),
        "test task exceeded its deadline",
    )
    .await;
    assert!(supervisor.connections.is_empty());
}

#[cfg(test)]
#[tokio::test]
async fn supervisor_bounds_slow_connection_tasks() {
    let (mut supervisor, _receiver) = DaemonSupervisor::new();
    for _ in 0..MAX_CONNECTION_TASKS + 1 {
        supervisor.spawn_connection(async {
            std::future::pending::<()>().await;
        });
    }

    assert_eq!(supervisor.connections.len(), MAX_CONNECTION_TASKS);
}

#[cfg(test)]
#[tokio::test]
async fn supervisor_restarts_a_panicked_scheduler_and_stops_it_on_shutdown() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let (mut supervisor, _receiver) = DaemonSupervisor::new();
    let starts = Arc::new(AtomicUsize::new(0));
    let observed_starts = Arc::clone(&starts);
    supervisor.spawn_scheduler(move |mut shutdown| {
        let attempt = observed_starts.fetch_add(1, Ordering::AcqRel);
        async move {
            if attempt == 0 {
                panic!("exercise scheduler restart");
            }
            let _ = shutdown.changed().await;
        }
    });

    tokio::time::timeout(Duration::from_secs(2), async {
        while starts.load(Ordering::Acquire) < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("scheduler restarted after a panic");

    supervisor.request_shutdown();
    tokio::time::timeout(Duration::from_secs(1), supervisor.drain())
        .await
        .expect("scheduler supervisor stopped within the deadline");
    assert!(supervisor.schedulers.is_empty());
}

#[cfg(test)]
#[tokio::test]
async fn supervisor_restarts_a_scheduler_factory_that_panics_synchronously() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let (mut supervisor, _receiver) = DaemonSupervisor::new();
    let starts = Arc::new(AtomicUsize::new(0));
    let observed_starts = Arc::clone(&starts);
    supervisor.spawn_scheduler(move |mut shutdown| {
        let attempt = observed_starts.fetch_add(1, Ordering::AcqRel);
        assert_ne!(attempt, 0, "exercise synchronous scheduler factory panic");
        async move {
            let _ = shutdown.changed().await;
        }
    });

    tokio::time::timeout(Duration::from_secs(2), async {
        while starts.load(Ordering::Acquire) < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("scheduler factory restarted after a synchronous panic");

    supervisor.request_shutdown();
    tokio::time::timeout(Duration::from_secs(1), supervisor.drain())
        .await
        .expect("scheduler supervisor stopped within the deadline");
    assert!(supervisor.schedulers.is_empty());
}

#[cfg(test)]
#[tokio::test]
async fn supervisor_waits_for_scheduler_cleanup_after_shutdown_signal() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let (mut supervisor, _receiver) = DaemonSupervisor::new();
    let cleanup_finished = Arc::new(AtomicBool::new(false));
    let observed_cleanup = Arc::clone(&cleanup_finished);
    supervisor.spawn_scheduler(move |mut shutdown| {
        let cleanup_finished = Arc::clone(&observed_cleanup);
        async move {
            if shutdown.changed().await.is_ok() {
                tokio::time::sleep(Duration::from_millis(20)).await;
                cleanup_finished.store(true, Ordering::Release);
            }
        }
    });

    tokio::task::yield_now().await;
    supervisor.request_shutdown();
    tokio::time::timeout(Duration::from_secs(1), supervisor.drain())
        .await
        .expect("scheduler cleanup completes within its deadline");

    assert!(cleanup_finished.load(Ordering::Acquire));
    assert!(supervisor.schedulers.is_empty());
}
