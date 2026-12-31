//! Background worker panic supervision, exponential backoff, crash-loop readiness
//! degradation, and graceful shutdown draining.
use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use futures_util::FutureExt;
use serde::Serialize;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

#[derive(Clone, Copy, Debug)]
pub struct SupervisionPolicy {
    pub initial_backoff: Duration,
    pub max_backoff: Duration,
    pub crash_loop_threshold: u32,
    pub crash_loop_window: Duration,
}

impl Default for SupervisionPolicy {
    fn default() -> Self {
        Self {
            initial_backoff: Duration::from_millis(250),
            max_backoff: Duration::from_secs(30),
            crash_loop_threshold: 3,
            crash_loop_window: Duration::from_secs(60),
        }
    }
}

pub fn compute_backoff(policy: &SupervisionPolicy, consecutive_panics: u32) -> Duration {
    let shift = consecutive_panics.saturating_sub(1).min(20);
    let factor = 1_u32 << shift;
    policy
        .initial_backoff
        .saturating_mul(factor)
        .min(policy.max_backoff)
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct SupervisedWorkerSnapshot {
    pub name: String,
    pub running: bool,
    pub degraded: bool,
    pub panic_count: u64,
    pub restart_count: u64,
    pub consecutive_panics: u32,
    pub heartbeat_age_ms: Option<u64>,
    pub consecutive_errors: u64,
    pub last_success_age_ms: Option<u64>,
}

struct WorkerState {
    running: bool,
    stopped_for_shutdown: bool,
    degraded: bool,
    panic_count: u64,
    restart_count: u64,
    consecutive_panics: u32,
    recent_panics: VecDeque<Instant>,
    last_heartbeat: Option<Instant>,
    consecutive_errors: u64,
    last_success: Option<Instant>,
}

impl WorkerState {
    fn new() -> Self {
        Self {
            running: true,
            stopped_for_shutdown: false,
            degraded: false,
            panic_count: 0,
            restart_count: 0,
            consecutive_panics: 0,
            recent_panics: VecDeque::new(),
            last_heartbeat: Some(Instant::now()),
            consecutive_errors: 0,
            last_success: None,
        }
    }

    fn is_healthy(&self, shutting_down: bool) -> bool {
        !self.degraded && (self.running || self.stopped_for_shutdown || shutting_down)
    }

    fn record_completion(&mut self, result: Result<(), ()>) {
        // A returned error still proves the worker is running. Only panics
        // trigger backoff and crash-loop readiness degradation.
        self.degraded = false;
        self.consecutive_panics = 0;
        self.recent_panics.clear();
        let now = Instant::now();
        self.last_heartbeat = Some(now);
        if result.is_ok() {
            self.last_success = Some(now);
            self.consecutive_errors = 0;
        } else {
            self.consecutive_errors = self.consecutive_errors.saturating_add(1);
        }
    }

    fn record_panic(&mut self, policy: &SupervisionPolicy) -> Duration {
        let now = Instant::now();
        self.panic_count = self.panic_count.saturating_add(1);
        self.restart_count = self.restart_count.saturating_add(1);
        self.consecutive_panics = self.consecutive_panics.saturating_add(1);
        while self
            .recent_panics
            .front()
            .is_some_and(|at| now.saturating_duration_since(*at) > policy.crash_loop_window)
        {
            self.recent_panics.pop_front();
        }
        self.recent_panics.push_back(now);
        if self.recent_panics.len() >= policy.crash_loop_threshold.max(1) as usize {
            self.degraded = true;
        }
        compute_backoff(policy, self.consecutive_panics)
    }

    fn snapshot(&self, name: &str) -> SupervisedWorkerSnapshot {
        let now = Instant::now();
        let age_ms = |at| now.duration_since(at).as_millis().min(u128::from(u64::MAX)) as u64;
        SupervisedWorkerSnapshot {
            name: name.to_owned(),
            running: self.running,
            degraded: self.degraded,
            panic_count: self.panic_count,
            restart_count: self.restart_count,
            consecutive_panics: self.consecutive_panics,
            heartbeat_age_ms: self.last_heartbeat.map(age_ms),
            consecutive_errors: self.consecutive_errors,
            last_success_age_ms: self.last_success.map(age_ms),
        }
    }
}

struct WorkerRecord {
    name: String,
    state: Mutex<WorkerState>,
}

struct RunningWorkerGuard {
    record: Arc<WorkerRecord>,
    clean_shutdown: bool,
}

impl Drop for RunningWorkerGuard {
    fn drop(&mut self) {
        let mut state = self
            .record
            .state
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        state.running = false;
        if self.clean_shutdown {
            state.stopped_for_shutdown = true;
        }
    }
}

pub struct Supervisor {
    workers: Mutex<BTreeMap<String, Arc<WorkerRecord>>>,
    handles: Mutex<Vec<(String, JoinHandle<()>)>>,
    shutdown_flag: AtomicBool,
    shutdown_notify: Notify,
    observe_global_shutdown: bool,
}

impl Supervisor {
    pub const fn new_global() -> Self {
        Self {
            workers: Mutex::new(BTreeMap::new()),
            handles: Mutex::new(Vec::new()),
            shutdown_flag: AtomicBool::new(false),
            shutdown_notify: Notify::const_new(),
            observe_global_shutdown: true,
        }
    }

    pub fn new_isolated() -> Arc<Self> {
        Arc::new(Self {
            workers: Mutex::new(BTreeMap::new()),
            handles: Mutex::new(Vec::new()),
            shutdown_flag: AtomicBool::new(false),
            shutdown_notify: Notify::new(),
            observe_global_shutdown: false,
        })
    }

    pub fn is_shutting_down(&self) -> bool {
        AtomicBool::load(&self.shutdown_flag, Ordering::Acquire)
            || (self.observe_global_shutdown
                && AtomicBool::load(&crate::SHUTDOWN, Ordering::Acquire))
    }

    pub fn notify_shutdown(&self) {
        self.shutdown_flag.store(true, Ordering::Release);
        self.shutdown_notify.notify_waiters();
    }

    async fn sleep_or_shutdown(&self, duration: Duration) -> bool {
        if self.is_shutting_down() {
            return true;
        }
        let notified = self.shutdown_notify.notified();
        if self.observe_global_shutdown {
            let rotate = crate::ROTATE.watch();
            tokio::select! {
                biased;
                _ = notified => true,
                _ = rotate => self.is_shutting_down(),
                _ = tokio::time::sleep(duration) => self.is_shutting_down(),
            }
        } else {
            tokio::select! {
                biased;
                _ = notified => true,
                _ = tokio::time::sleep(duration) => self.is_shutting_down(),
            }
        }
    }

    pub fn all_healthy(&self) -> bool {
        let shutting_down = self.is_shutting_down();
        let workers = self.workers.lock().unwrap_or_else(|err| err.into_inner());
        workers.values().all(|record| {
            record
                .state
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .is_healthy(shutting_down)
        })
    }

    pub fn snapshots(&self) -> Vec<SupervisedWorkerSnapshot> {
        let workers = self.workers.lock().unwrap_or_else(|err| err.into_inner());
        workers
            .values()
            .map(|record| {
                record
                    .state
                    .lock()
                    .unwrap_or_else(|err| err.into_inner())
                    .snapshot(&record.name)
            })
            .collect()
    }

    pub fn spawn_periodic<F, Fut>(
        self: &Arc<Self>,
        name: impl Into<String>,
        interval: Duration,
        run_immediately: bool,
        policy: SupervisionPolicy,
        mut step: F,
    ) where
        F: FnMut() -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send,
    {
        self.spawn_fallible_periodic(name, interval, run_immediately, policy, move || {
            step().map(|()| Ok(()))
        });
    }

    fn spawn_fallible_periodic<F, Fut>(
        self: &Arc<Self>,
        name: impl Into<String>,
        interval: Duration,
        run_immediately: bool,
        policy: SupervisionPolicy,
        mut step: F,
    ) where
        F: FnMut() -> Fut + Send + 'static,
        Fut: Future<Output = Result<(), ()>> + Send,
    {
        let name = name.into();
        let record = Arc::new(WorkerRecord {
            name: name.clone(),
            state: Mutex::new(WorkerState::new()),
        });
        self.workers
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .insert(name.clone(), Arc::clone(&record));

        let supervisor = Arc::clone(self);
        let worker_name = name.clone();
        let handle = tokio::spawn(async move {
            let mut guard = RunningWorkerGuard {
                record: Arc::clone(&record),
                clean_shutdown: false,
            };
            let mut delay_before_step = !run_immediately;

            loop {
                if supervisor.is_shutting_down() {
                    guard.clean_shutdown = true;
                    break;
                }

                if delay_before_step && supervisor.sleep_or_shutdown(interval).await {
                    guard.clean_shutdown = true;
                    break;
                }
                delay_before_step = true;

                if supervisor.is_shutting_down() {
                    guard.clean_shutdown = true;
                    break;
                }

                let outcome = AssertUnwindSafe(step()).catch_unwind().await;
                match outcome {
                    Ok(result) => {
                        record
                            .state
                            .lock()
                            .unwrap_or_else(|err| err.into_inner())
                            .record_completion(result);
                    }
                    Err(payload) => {
                        let panic_msg = panic_payload_message(payload.as_ref());
                        let (backoff, panic_count, degraded) = {
                            let mut state =
                                record.state.lock().unwrap_or_else(|err| err.into_inner());
                            let backoff = state.record_panic(&policy);
                            (backoff, state.panic_count, state.degraded)
                        };
                        tracing::error!(
                            worker = %worker_name,
                            panic = %panic_msg,
                            panic_count,
                            degraded,
                            backoff_ms = backoff.as_millis() as u64,
                            "supervised background worker panicked; backing off before restart"
                        );
                        if supervisor.sleep_or_shutdown(backoff).await {
                            guard.clean_shutdown = true;
                            break;
                        }
                        // Retry immediately after the backoff delay rather than waiting an
                        // additional full interval before attempting recovery.
                        delay_before_step = false;
                    }
                }
            }
        });

        let mut handles = self.handles.lock().unwrap_or_else(|err| err.into_inner());
        handles.retain(|(_, existing)| !existing.is_finished());
        handles.push((name, handle));
    }

    pub async fn stop_and_remove_worker(&self, name: &str) {
        self.workers
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .remove(name);
        let matching: Vec<JoinHandle<()>> = {
            let mut handles = self.handles.lock().unwrap_or_else(|err| err.into_inner());
            let mut removed = Vec::new();
            let mut kept = Vec::with_capacity(handles.len());
            for (worker_name, handle) in handles.drain(..) {
                if worker_name == name {
                    removed.push(handle);
                } else {
                    kept.push((worker_name, handle));
                }
            }
            *handles = kept;
            removed
        };
        for handle in matching {
            handle.abort();
            let _ = handle.await;
        }
    }

    pub async fn shutdown_and_drain(&self, timeout: Duration) -> bool {
        self.notify_shutdown();
        let handles: Vec<(String, JoinHandle<()>)> =
            std::mem::take(&mut *self.handles.lock().unwrap_or_else(|err| err.into_inner()));
        if handles.is_empty() {
            return true;
        }

        let deadline = tokio::time::Instant::now() + timeout;
        let mut all_drained = true;
        for (name, mut handle) in handles {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            match tokio::time::timeout(remaining, &mut handle).await {
                Ok(Ok(())) => {}
                Ok(Err(join_err)) => {
                    tracing::warn!(worker = %name, error = %join_err, "supervised worker exited with join error during shutdown");
                }
                Err(_) => {
                    all_drained = false;
                    tracing::warn!(worker = %name, "supervised worker exceeded shutdown drain timeout; aborting");
                    handle.abort();
                    let _ = handle.await;
                }
            }
        }
        all_drained
    }
}

fn panic_payload_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(msg) = payload.downcast_ref::<&'static str>() {
        (*msg).to_owned()
    } else if let Some(msg) = payload.downcast_ref::<String>() {
        msg.clone()
    } else {
        "non-string panic payload".to_owned()
    }
}

static GLOBAL_SUPERVISOR: LazyLock<Arc<Supervisor>> =
    LazyLock::new(|| Arc::new(Supervisor::new_global()));

pub fn global() -> &'static Arc<Supervisor> {
    &GLOBAL_SUPERVISOR
}

pub fn spawn_periodic<F, Fut>(
    name: &'static str,
    interval: Duration,
    run_immediately: bool,
    step: F,
) where
    F: FnMut() -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send,
{
    GLOBAL_SUPERVISOR.spawn_periodic(
        name,
        interval,
        run_immediately,
        SupervisionPolicy::default(),
        step,
    );
}

/// Tasks log the specific cause locally and report one outcome per iteration.
pub(crate) fn spawn_fallible_periodic<F, Fut>(
    name: &'static str,
    interval: Duration,
    run_immediately: bool,
    step: F,
) where
    F: FnMut() -> Fut + Send + 'static,
    Fut: Future<Output = Result<(), ()>> + Send,
{
    GLOBAL_SUPERVISOR.spawn_fallible_periodic(
        name,
        interval,
        run_immediately,
        SupervisionPolicy::default(),
        step,
    );
}

pub fn spawn_periodic_with_policy<F, Fut>(
    name: &'static str,
    interval: Duration,
    run_immediately: bool,
    policy: SupervisionPolicy,
    step: F,
) where
    F: FnMut() -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send,
{
    GLOBAL_SUPERVISOR.spawn_periodic(name, interval, run_immediately, policy, step);
}

pub fn all_healthy() -> bool {
    GLOBAL_SUPERVISOR.all_healthy()
}

pub fn snapshots() -> Vec<SupervisedWorkerSnapshot> {
    GLOBAL_SUPERVISOR.snapshots()
}

pub fn notify_shutdown() {
    GLOBAL_SUPERVISOR.notify_shutdown();
}

pub async fn shutdown_and_drain(timeout: Duration) -> bool {
    GLOBAL_SUPERVISOR.shutdown_and_drain(timeout).await
}

#[cfg(test)]
mod multi_instance_ops_review_tests;
