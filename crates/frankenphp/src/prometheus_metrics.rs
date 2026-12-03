//! Prometheus implementation of [`Metrics`], port of upstream
//! `PrometheusMetrics`. Metric names and labels are identical to upstream.

use std::time::Duration;

use parking_lot::RwLock;
use prometheus::{CounterVec, Gauge, GaugeVec, Opts, Registry};

use crate::metrics::{Metrics, StopReason};

struct WorkerMetrics {
    total_workers: GaugeVec,
    ready_workers: GaugeVec,
    busy_workers: GaugeVec,
    worker_crashes: CounterVec,
    worker_restarts: CounterVec,
    worker_request_time: CounterVec,
    worker_request_count: CounterVec,
    worker_queue_depth: GaugeVec,
}

pub struct PrometheusMetrics {
    registry: Registry,
    total_threads: Gauge,
    busy_threads: Gauge,
    queue_depth: Gauge,
    opcache_restarts: CounterVec,
    workers: RwLock<Option<WorkerMetrics>>,
}

fn register<C: prometheus::core::Collector + Clone + 'static>(
    registry: &Registry,
    collector: C,
) -> C {
    if let Err(e) = registry.register(Box::new(collector.clone()))
        && !matches!(e, prometheus::Error::AlreadyReg)
    {
        tracing::warn!(error = %e, "cannot register metric");
    }
    collector
}

impl PrometheusMetrics {
    /// Creates the metrics in `registry` (a new registry if `None`).
    pub fn new(registry: Option<Registry>) -> Self {
        let registry = registry.unwrap_or_default();

        let total_threads = register(
            &registry,
            Gauge::with_opts(
                Opts::new("total_threads", "Total number of PHP threads").namespace("frankenphp"),
            )
            .expect("valid metric"),
        );
        let busy_threads = register(
            &registry,
            Gauge::with_opts(
                Opts::new("busy_threads", "Number of busy PHP threads").namespace("frankenphp"),
            )
            .expect("valid metric"),
        );
        let queue_depth = register(
            &registry,
            Gauge::with_opts(
                Opts::new("queue_depth", "Number of regular queued requests")
                    .namespace("frankenphp"),
            )
            .expect("valid metric"),
        );
        let opcache_restarts = register(
            &registry,
            CounterVec::new(
                Opts::new(
                    "opcache_restarts",
                    "Number of opcache restarts scheduled, by reason",
                )
                .namespace("frankenphp"),
                &["reason"],
            )
            .expect("valid metric"),
        );

        Self {
            registry,
            total_threads,
            busy_threads,
            queue_depth,
            opcache_restarts,
            workers: RwLock::new(None),
        }
    }

    pub fn registry(&self) -> &Registry {
        &self.registry
    }

    /// Renders every metric in the Prometheus text format.
    pub fn render(&self) -> String {
        use prometheus::Encoder;
        let mut buffer = Vec::new();
        let _ = prometheus::TextEncoder::new().encode(&self.registry.gather(), &mut buffer);
        String::from_utf8(buffer).unwrap_or_default()
    }

    fn worker_metrics(&self) -> WorkerMetrics {
        let gauge = |name: &str, help: &str, subsystem: Option<&str>| {
            let mut opts = Opts::new(name, help).namespace("frankenphp");
            if let Some(subsystem) = subsystem {
                opts = opts.subsystem(subsystem);
            }
            register(
                &self.registry,
                GaugeVec::new(opts, &["worker"]).expect("valid metric"),
            )
        };
        let counter = |name: &str, help: &str| {
            let opts = Opts::new(name, help)
                .namespace("frankenphp")
                .subsystem("worker");
            register(
                &self.registry,
                CounterVec::new(opts, &["worker"]).expect("valid metric"),
            )
        };

        WorkerMetrics {
            total_workers: gauge(
                "total_workers",
                "Total number of PHP workers for this worker",
                None,
            ),
            ready_workers: gauge(
                "ready_workers",
                "Running workers that have successfully called frankenphp_handle_request at least once",
                None,
            ),
            busy_workers: gauge(
                "busy_workers",
                "Number of busy PHP workers for this worker",
                None,
            ),
            worker_crashes: counter("crashes", "Number of PHP worker crashes for this worker"),
            worker_restarts: counter("restarts", "Number of PHP worker restarts for this worker"),
            worker_request_time: counter(
                "request_time",
                "Time spent handling requests, in seconds",
            ),
            worker_request_count: counter("request_count", "Number of requests handled"),
            worker_queue_depth: gauge(
                "queue_depth",
                "Number of queued requests for this worker",
                Some("worker"),
            ),
        }
    }
}

impl Metrics for PrometheusMetrics {
    fn total_threads(&self, num: usize) {
        self.total_threads.set(num as f64);
    }

    fn total_workers(&self, _name: &str, _num: usize) {
        let mut workers = self.workers.write();
        if workers.is_none() {
            *workers = Some(self.worker_metrics());
        }
    }

    fn start_worker(&self, name: &str) {
        self.busy_threads.inc();
        if let Some(w) = &*self.workers.read() {
            w.total_workers.with_label_values(&[name]).inc();
        }
    }

    fn ready_worker(&self, name: &str) {
        if let Some(w) = &*self.workers.read() {
            w.ready_workers.with_label_values(&[name]).inc();
        }
    }

    fn stop_worker(&self, name: &str, reason: StopReason) {
        self.busy_threads.dec();
        let workers = self.workers.read();
        let Some(w) = &*workers else {
            return;
        };
        w.total_workers.with_label_values(&[name]).dec();
        if reason != StopReason::BootFailure {
            w.ready_workers.with_label_values(&[name]).dec();
        }
        match reason {
            StopReason::Crash | StopReason::BootFailure => {
                w.worker_crashes.with_label_values(&[name]).inc()
            }
            StopReason::Restart => w.worker_restarts.with_label_values(&[name]).inc(),
        }
    }

    fn start_request(&self) {
        self.busy_threads.inc();
    }

    fn stop_request(&self) {
        self.busy_threads.dec();
    }

    fn start_worker_request(&self, name: &str) {
        if let Some(w) = &*self.workers.read() {
            w.busy_workers.with_label_values(&[name]).inc();
        }
    }

    fn stop_worker_request(&self, name: &str, duration: Duration) {
        if let Some(w) = &*self.workers.read() {
            w.worker_request_count.with_label_values(&[name]).inc();
            w.busy_workers.with_label_values(&[name]).dec();
            w.worker_request_time
                .with_label_values(&[name])
                .inc_by(duration.as_secs_f64());
        }
    }

    fn queued_request(&self) {
        self.queue_depth.inc();
    }

    fn dequeued_request(&self) {
        self.queue_depth.dec();
    }

    fn queued_worker_request(&self, name: &str) {
        if let Some(w) = &*self.workers.read() {
            w.worker_queue_depth.with_label_values(&[name]).inc();
        }
    }

    fn dequeued_worker_request(&self, name: &str) {
        if let Some(w) = &*self.workers.read() {
            w.worker_queue_depth.with_label_values(&[name]).dec();
        }
    }

    fn opcache_restart(&self, reason: &str) {
        self.opcache_restarts.with_label_values(&[reason]).inc();
    }

    fn shutdown(&self) {
        let _ = self
            .registry
            .unregister(Box::new(self.total_threads.clone()));
        let _ = self
            .registry
            .unregister(Box::new(self.busy_threads.clone()));
        let _ = self.registry.unregister(Box::new(self.queue_depth.clone()));
        let _ = self
            .registry
            .unregister(Box::new(self.opcache_restarts.clone()));
        if let Some(w) = self.workers.write().take() {
            let _ = self.registry.unregister(Box::new(w.total_workers));
            let _ = self.registry.unregister(Box::new(w.ready_workers));
            let _ = self.registry.unregister(Box::new(w.busy_workers));
            let _ = self.registry.unregister(Box::new(w.worker_crashes));
            let _ = self.registry.unregister(Box::new(w.worker_restarts));
            let _ = self.registry.unregister(Box::new(w.worker_request_time));
            let _ = self.registry.unregister(Box::new(w.worker_request_count));
            let _ = self.registry.unregister(Box::new(w.worker_queue_depth));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn total_threads_reports_current_value() {
        let m = PrometheusMetrics::new(None);
        m.total_threads(3);
        m.total_threads(2);
        assert!(m.render().contains("frankenphp_total_threads 2\n"), "{}", m.render());
    }

    #[test]
    fn worker_metrics_are_created_lazily() {
        let m = PrometheusMetrics::new(None);
        assert!(!m.render().contains("frankenphp_total_workers"));
        m.total_workers("test_worker", 2);
        m.start_worker("test_worker");
        assert!(m.render().contains(r#"frankenphp_total_workers{worker="test_worker"} 1"#), "{}", m.render());
    }

    #[test]
    fn stop_worker_request() {
        let m = PrometheusMetrics::new(None);
        m.total_workers("test_worker", 2);
        m.stop_worker_request("test_worker", Duration::from_secs(2));
        let out = m.render();
        assert!(out.contains(r#"frankenphp_worker_request_count{worker="test_worker"} 1"#), "{out}");
        assert!(out.contains(r#"frankenphp_busy_workers{worker="test_worker"} -1"#), "{out}");
        assert!(out.contains(r#"frankenphp_worker_request_time{worker="test_worker"} 2"#), "{out}");
    }

    #[test]
    fn start_worker_request() {
        let m = PrometheusMetrics::new(None);
        m.total_workers("test_worker", 2);
        m.start_worker_request("test_worker");
        assert!(m.render().contains(r#"frankenphp_busy_workers{worker="test_worker"} 1"#));
    }

    #[test]
    fn stop_worker_reasons() {
        let m = PrometheusMetrics::new(None);
        m.total_workers("w", 1);
        m.start_worker("w");
        m.ready_worker("w");
        m.stop_worker("w", StopReason::Restart);
        m.start_worker("w");
        m.stop_worker("w", StopReason::BootFailure);
        let out = m.render();
        assert!(out.contains(r#"frankenphp_worker_restarts{worker="w"} 1"#), "{out}");
        assert!(out.contains(r#"frankenphp_worker_crashes{worker="w"} 1"#), "{out}");
        assert!(out.contains(r#"frankenphp_ready_workers{worker="w"} 0"#), "{out}");
    }

    #[test]
    fn queue_depth_and_opcache() {
        let m = PrometheusMetrics::new(None);
        m.queued_request();
        m.queued_request();
        m.dequeued_request();
        m.opcache_restart("oom");
        let out = m.render();
        assert!(out.contains("frankenphp_queue_depth 1"), "{out}");
        assert!(out.contains(r#"frankenphp_opcache_restarts{reason="oom"} 1"#), "{out}");
    }
}
