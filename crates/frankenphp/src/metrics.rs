//! Runtime metrics hooks, port of upstream `Metrics`.

use std::sync::Arc;
use std::time::Duration;

use parking_lot::RwLock;

/// Why a worker script stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopReason {
    /// The script exited with a non-zero status after it was ready.
    Crash,
    /// The script ended normally and is restarted.
    Restart,
    /// The script failed before reaching `frankenphp_handle_request()`.
    BootFailure,
}

/// Receives runtime events. All methods have empty default implementations.
pub trait Metrics: Send + Sync {
    fn total_threads(&self, _num: usize) {}
    fn total_workers(&self, _name: &str, _num: usize) {}
    fn start_worker(&self, _name: &str) {}
    fn ready_worker(&self, _name: &str) {}
    fn stop_worker(&self, _name: &str, _reason: StopReason) {}
    fn start_request(&self) {}
    fn stop_request(&self) {}
    fn start_worker_request(&self, _name: &str) {}
    fn stop_worker_request(&self, _name: &str, _duration: Duration) {}
    fn queued_request(&self) {}
    fn dequeued_request(&self) {}
    fn queued_worker_request(&self, _name: &str) {}
    fn dequeued_worker_request(&self, _name: &str) {}
    fn opcache_restart(&self, _reason: &str) {}
    fn shutdown(&self) {}
}

struct NoopMetrics;
impl Metrics for NoopMetrics {}

static METRICS: RwLock<Option<Arc<dyn Metrics>>> = RwLock::new(None);

pub(crate) fn set(metrics: Option<Arc<dyn Metrics>>) {
    *METRICS.write() = metrics;
}

/// The configured metrics sink, or a no-op one.
pub(crate) fn get() -> Arc<dyn Metrics> {
    METRICS
        .read()
        .clone()
        .unwrap_or_else(|| Arc::new(NoopMetrics))
}
