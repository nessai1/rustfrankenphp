//! Request queues shared by the threads of a pool (regular threads or the
//! threads of one worker).
//!
//! The async side enqueues a request and waits until a PHP thread accepts it.
//! Threads take requests in FIFO order. A request whose client went away
//! before a thread accepted it is skipped; a request waiting longer than
//! `max_wait_time` is rejected with 503.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use parking_lot::{Condvar, Mutex};
use tokio::sync::oneshot;

use crate::context::RequestContext;
use crate::error::Rejection;

pub(crate) struct Pending {
    ctx: Arc<RequestContext>,
    accepted: Mutex<Option<oneshot::Sender<()>>>,
    cancelled: AtomicBool,
}

struct PoolState {
    queue: VecDeque<Arc<Pending>>,
}

pub(crate) struct Pool {
    state: Mutex<PoolState>,
    available: Condvar,
}

/// Why a thread stopped waiting for a request.
pub(crate) enum Take {
    Request(Arc<RequestContext>),
    Drained,
}

impl Pool {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(PoolState {
                queue: VecDeque::new(),
            }),
            available: Condvar::new(),
        })
    }

    pub fn queue_len(&self) -> usize {
        self.state.lock().queue.len()
    }

    fn push(&self, ctx: Arc<RequestContext>) -> (Arc<Pending>, oneshot::Receiver<()>) {
        let (tx, rx) = oneshot::channel();
        let pending = Arc::new(Pending {
            ctx,
            accepted: Mutex::new(Some(tx)),
            cancelled: AtomicBool::new(false),
        });

        self.state.lock().queue.push_back(pending.clone());
        self.available.notify_one();

        (pending, rx)
    }

    /// Removes a request that no thread accepted yet. Returns false if a thread already took it.
    fn remove(&self, pending: &Arc<Pending>) -> bool {
        let mut state = self.state.lock();
        match state.queue.iter().position(|p| Arc::ptr_eq(p, pending)) {
            Some(i) => {
                state.queue.remove(i);
                true
            }
            None => false,
        }
    }

    /// Blocks the calling PHP thread until a request arrives or `drain` is set.
    pub fn take(&self, drain: &AtomicBool) -> Take {
        let mut state = self.state.lock();
        loop {
            if drain.load(Ordering::Acquire) {
                return Take::Drained;
            }

            while let Some(pending) = state.queue.pop_front() {
                if pending.cancelled.load(Ordering::Acquire) {
                    continue;
                }
                if let Some(tx) = pending.accepted.lock().take() {
                    let _ = tx.send(());
                }
                return Take::Request(pending.ctx.clone());
            }

            self.available.wait(&mut state);
        }
    }

    /// Wakes every waiting thread so it re-checks its drain flag.
    pub fn wake_all(&self) {
        let _state = self.state.lock();
        self.available.notify_all();
    }

    /// Queues a request and waits until a thread accepts it.
    ///
    /// `on_stall` is called when the request waited at least
    /// [`MIN_STALL_TIME`], then periodically, so the caller can request more
    /// threads.
    pub async fn dispatch(
        self: &Arc<Self>,
        ctx: Arc<RequestContext>,
        max_wait: Option<Duration>,
        on_stall: impl Fn(),
    ) -> Result<(), Rejection> {
        let (pending, mut accepted) = self.push(ctx);

        // Marks the request as cancelled if the caller stops waiting (client gone).
        struct CancelOnDrop<'a> {
            pool: &'a Pool,
            pending: Arc<Pending>,
            armed: bool,
        }
        impl Drop for CancelOnDrop<'_> {
            fn drop(&mut self) {
                if self.armed {
                    self.pending.cancelled.store(true, Ordering::Release);
                    self.pool.remove(&self.pending);
                }
            }
        }
        let mut guard = CancelOnDrop {
            pool: self,
            pending: pending.clone(),
            armed: true,
        };

        let deadline = max_wait.map(|d| tokio::time::Instant::now() + d);
        let mut stall = tokio::time::interval_at(
            tokio::time::Instant::now() + MIN_STALL_TIME,
            STALL_RETRY_INTERVAL,
        );

        loop {
            tokio::select! {
                biased;
                result = &mut accepted => {
                    guard.armed = false;
                    return match result {
                        Ok(()) => Ok(()),
                        // The pool was dropped without serving the request.
                        Err(_) => Err(Rejection::MaxWaitTimeExceeded),
                    };
                }
                _ = sleep_until(deadline) => {
                    if self.remove(&pending) {
                        guard.armed = false;
                        pending.ctx.reject_if_headers_not_sent(Rejection::MaxWaitTimeExceeded);
                        return Err(Rejection::MaxWaitTimeExceeded);
                    }
                    // A thread took it in the meantime.
                    guard.armed = false;
                    let _ = accepted.await;
                    return Ok(());
                }
                _ = stall.tick() => on_stall(),
            }
        }
    }
}

/// Minimum time a request waits in the queue before more threads are requested.
pub(crate) const MIN_STALL_TIME: Duration = Duration::from_millis(5);
const STALL_RETRY_INTERVAL: Duration = Duration::from_millis(10);

async fn sleep_until(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}
