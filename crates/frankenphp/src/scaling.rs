//! Autoscaling of PHP threads, port of upstream `scaling.go`.
//!
//! Upscaling: when a request waited at least 5ms for a thread and the process
//! CPU usage is below 80%, an inactive or reserved thread is assigned to the
//! pool of that request. Downscaling: every 5s, autoscaled threads idle for
//! longer than `max_idle_time` become inactive. Threads are never stopped
//! completely, since some extensions leak memory on thread shutdown.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread::JoinHandle;
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender};

use crate::runtime::Runtime;
use crate::thread::{Handler, ThreadState};
use crate::worker::Worker;

const CPU_PROBE_TIME: Duration = Duration::from_millis(120);
const MAX_CPU_USAGE_FOR_SCALING: f64 = 0.8;
const DOWNSCALE_CHECK_INTERVAL: Duration = Duration::from_secs(5);
const MAX_TERMINATION_COUNT: usize = 10;
/// Interval between two upscales.
const UPSCALE_INTERVAL: Duration = Duration::from_millis(5);

pub(crate) struct Scaler {
    requests: Sender<Option<Arc<Worker>>>,
    stop: Sender<()>,
    threads: Vec<JoinHandle<()>>,
}

impl Scaler {
    pub fn start(rt: Arc<Runtime>) -> Self {
        let (requests, requests_rx) = crossbeam_channel::bounded(64);
        let (stop, stop_rx) = crossbeam_channel::bounded::<()>(0);

        let up = {
            let rt = rt.clone();
            let stop_rx = stop_rx.clone();
            std::thread::Builder::new()
                .name("php-upscaler".into())
                .spawn(move || upscale_loop(&rt, &requests_rx, &stop_rx))
                .expect("spawn upscaler")
        };
        let down = std::thread::Builder::new()
            .name("php-downscaler".into())
            .spawn(move || downscale_loop(&rt, &stop_rx))
            .expect("spawn downscaler");

        Self {
            requests,
            stop,
            threads: vec![up, down],
        }
    }

    /// Asks for one more thread for the pool of `worker` (or the regular pool).
    pub fn request(&self, worker: Option<Arc<Worker>>) {
        let _ = self.requests.try_send(worker);
    }

    pub fn stop(self) {
        drop(self.stop);
        drop(self.requests);
        for thread in self.threads {
            let _ = thread.join();
        }
    }
}

fn upscale_loop(rt: &Arc<Runtime>, requests: &Receiver<Option<Arc<Worker>>>, stop: &Receiver<()>) {
    loop {
        let worker = crossbeam_channel::select! {
            recv(requests) -> msg => match msg {
                Ok(worker) => worker,
                Err(_) => return,
            },
            recv(stop) -> _ => return,
        };

        // The request may have been served while the probe was pending.
        let queued = match &worker {
            Some(w) => w.pool.queue_len(),
            None => rt.regular.queue_len(),
        };
        if queued == 0 {
            continue;
        }

        if !cpu_is_available(CPU_PROBE_TIME) {
            continue;
        }

        let handler = match &worker {
            Some(w) if w.is_at_thread_limit() || w.is_stopped() => continue,
            Some(w) => Handler::Worker(w.clone()),
            None => Handler::Regular,
        };

        let added = {
            let _scaling = crate::runtime::SCALING.lock();
            if rt.is_accepting() {
                Some(rt.add_thread(handler))
            } else {
                None
            }
        };
        match added {
            None => continue,
            Some(Ok(thread)) => {
                thread.autoscaled.store(true, Ordering::Relaxed);
                tracing::debug!(
                    thread = thread.index,
                    worker = worker.as_ref().map(|w| w.name.as_str()),
                    "upscaling"
                );
            }
            Some(Err(e)) => tracing::debug!(error = %e, "cannot scale up"),
        }

        // Requests queued while this thread was added asked for the same thing.
        while requests.try_recv().is_ok() {}
        std::thread::sleep(UPSCALE_INTERVAL);
    }
}

fn downscale_loop(rt: &Arc<Runtime>, stop: &Receiver<()>) {
    loop {
        match stop.recv_timeout(DOWNSCALE_CHECK_INTERVAL) {
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
            _ => return,
        }

        let _scaling = crate::runtime::SCALING.lock();
        let mut stopped = 0;
        for thread in rt.threads() {
            if stopped >= MAX_TERMINATION_COUNT {
                break;
            }
            if !thread.autoscaled.load(Ordering::Relaxed) || thread.state() != ThreadState::Ready {
                continue;
            }
            if thread.waiting_for().is_some_and(|idle| idle > rt.max_idle)
                && thread.request_transition(rt, Handler::Inactive)
            {
                thread.autoscaled.store(false, Ordering::Relaxed);
                tracing::debug!(thread = thread.index, "downscaling");
                stopped += 1;
            }
        }
    }
}

/// Process CPU time spent per available CPU during `probe` is below 80%.
fn cpu_is_available(probe: Duration) -> bool {
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1) as f64;
    let start = process_cpu_time();
    std::thread::sleep(probe);
    let used = process_cpu_time().saturating_sub(start);

    used.as_secs_f64() / (probe.as_secs_f64() * cpus) < MAX_CPU_USAGE_FOR_SCALING
}

fn process_cpu_time() -> Duration {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: writes into the provided timespec.
    unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut ts) };
    Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
}
