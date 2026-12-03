//! A PHP thread: an OS thread running `php_thread()` in C, driven by the host
//! callbacks.
//!
//! Each thread has a handler (inactive, regular or worker) and a state. The C
//! loop asks the handler which script to run next
//! ([`PhpThread::before_script`]); the handler blocks until there is work or
//! the thread must stop.
//!
//! State changes requested from outside (transitions, reboots, shutdown) set
//! the state first, then the drain flag, then wake the thread.

use std::ffi::CString;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

use crate::context::RequestContext;
use crate::error::Error;
use crate::metrics::{self, StopReason};
use crate::pool::Take;
use crate::runtime::Runtime;
use crate::value::PhpValue;
use crate::worker::Worker;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ThreadState {
    /// Slot without an OS thread.
    Reserved,
    /// OS thread starting.
    Booting,
    /// Parked, no handler work.
    Inactive,
    /// Serving requests.
    Ready,
    /// A new handler is pending.
    TransitionRequested,
    /// Worker script started, `frankenphp_handle_request()` not reached yet.
    TransitionComplete,
    /// The thread must exit.
    ShuttingDown,
    /// The OS thread exited.
    Done,
    /// The OS thread exits to free its ZTS state, then restarts (max_requests).
    Rebooting,
    /// The OS thread was restarted after a reboot.
    RebootReady,
    /// The OS thread exits for a full runtime reboot.
    ForceRebooting,
    /// The OS thread exited and waits for the runtime reboot.
    YieldingForReboot,
}

#[derive(Clone)]
pub(crate) enum Handler {
    Inactive,
    Regular,
    Worker(Arc<Worker>),
}

impl Handler {
    fn entry_state(&self) -> ThreadState {
        match self {
            Handler::Inactive => ThreadState::Inactive,
            Handler::Regular => ThreadState::Ready,
            Handler::Worker(_) => ThreadState::TransitionComplete,
        }
    }

    pub fn name(&self) -> String {
        match self {
            Handler::Inactive => "Inactive PHP Thread".to_owned(),
            Handler::Regular => "Regular PHP Thread".to_owned(),
            Handler::Worker(w) => format!("Worker PHP Thread - {}", w.file_name),
        }
    }
}

#[derive(Default)]
struct WorkerThreadState {
    /// The worker script has not reached `frankenphp_handle_request()` yet.
    booting: bool,
    /// Consecutive boot failures.
    failures: u32,
}

pub(crate) struct PhpThread {
    pub index: usize,
    state: Mutex<ThreadState>,
    state_changed: Condvar,
    handler: Mutex<Handler>,
    next_handler: Mutex<Option<Handler>>,
    drain: AtomicBool,
    pub current: Mutex<Option<Arc<RequestContext>>>,
    worker_state: Mutex<WorkerThreadState>,
    /// Requests since the OS thread started (for max_requests).
    request_count: AtomicU64,
    pub total_requests: AtomicU64,
    waiting_since: Mutex<Option<Instant>>,
    pub autoscaled: AtomicBool,
    /// C strings handed to PHP for the duration of a script.
    arena: Mutex<Vec<CString>>,
    /// `go_string` arrays handed to PHP, stored as `[len, ptr]` pairs (same layout).
    string_arrays: Mutex<Vec<Vec<[usize; 2]>>>,
    pub kill_slot: Mutex<frankenphp_sys::force_kill_slot>,
}

impl PhpThread {
    pub fn new(index: usize) -> Self {
        Self {
            index,
            state: Mutex::new(ThreadState::Reserved),
            state_changed: Condvar::new(),
            handler: Mutex::new(Handler::Inactive),
            next_handler: Mutex::new(None),
            drain: AtomicBool::new(false),
            current: Mutex::new(None),
            worker_state: Mutex::new(WorkerThreadState::default()),
            request_count: AtomicU64::new(0),
            total_requests: AtomicU64::new(0),
            waiting_since: Mutex::new(None),
            autoscaled: AtomicBool::new(false),
            arena: Mutex::new(Vec::new()),
            string_arrays: Mutex::new(Vec::new()),
            kill_slot: Mutex::new(frankenphp_sys::force_kill_slot::empty()),
        }
    }

    // -----------------------------------------------------------------------
    // State

    pub fn state(&self) -> ThreadState {
        *self.state.lock()
    }

    pub fn set_state(&self, state: ThreadState) {
        *self.state.lock() = state;
        self.state_changed.notify_all();
    }

    pub fn compare_and_swap(&self, from: ThreadState, to: ThreadState) -> bool {
        let mut state = self.state.lock();
        if *state != from {
            return false;
        }
        *state = to;
        self.state_changed.notify_all();
        true
    }

    pub fn wait_for(&self, wanted: &[ThreadState]) -> ThreadState {
        let mut state = self.state.lock();
        while !wanted.contains(&state) {
            self.state_changed.wait(&mut state);
        }
        *state
    }

    /// Waits for one of the states; returns `None` on timeout.
    pub fn wait_for_timeout(
        &self,
        wanted: &[ThreadState],
        timeout: Duration,
    ) -> Option<ThreadState> {
        let deadline = Instant::now() + timeout;
        let mut state = self.state.lock();
        while !wanted.contains(&state) {
            if self
                .state_changed
                .wait_until(&mut state, deadline)
                .timed_out()
            {
                return wanted.contains(&state).then_some(*state);
            }
        }
        Some(*state)
    }

    pub fn handler(&self) -> Handler {
        self.handler.lock().clone()
    }

    /// How long the thread has been waiting for a request.
    pub fn waiting_for(&self) -> Option<Duration> {
        self.waiting_since.lock().map(|since| since.elapsed())
    }

    fn mark_waiting(&self, waiting: bool) {
        *self.waiting_since.lock() = waiting.then(Instant::now);
    }

    /// Wakes the thread wherever it waits: its pool or its state.
    fn wake(&self, rt: &Runtime) {
        match &*self.handler.lock() {
            Handler::Regular => rt.regular.wake_all(),
            Handler::Worker(w) => w.pool.wake_all(),
            Handler::Inactive => {}
        }
        self.state_changed.notify_all();
    }

    /// Moves the thread to `to` once it is in a stable state, then wakes it.
    /// Returns false if the thread is reserved, done or shutting down.
    fn request_safe_state_change(&self, rt: &Runtime, to: ThreadState) -> bool {
        {
            let mut state = self.state.lock();
            loop {
                match *state {
                    ThreadState::Reserved | ThreadState::Done | ThreadState::ShuttingDown => {
                        return false;
                    }
                    ThreadState::Ready
                    | ThreadState::Inactive
                    | ThreadState::TransitionComplete => {
                        *state = to;
                        break;
                    }
                    _ => self.state_changed.wait(&mut state),
                }
            }
        }
        self.drain.store(true, Ordering::Release);
        self.wake(rt);
        true
    }

    /// Asks the thread to switch to another handler. The new handler is
    /// attached immediately so thread counts account for it.
    pub fn request_transition(&self, rt: &Runtime, handler: Handler) -> bool {
        match &handler {
            Handler::Worker(w) => w.attach_thread(self.index),
            Handler::Regular => rt.attach_regular(self.index),
            Handler::Inactive => {}
        }
        *self.next_handler.lock() = Some(handler.clone());

        if !self.request_safe_state_change(rt, ThreadState::TransitionRequested) {
            match &handler {
                Handler::Worker(w) => w.detach_thread(self.index),
                Handler::Regular => rt.detach_regular(self.index),
                Handler::Inactive => {}
            }
            self.next_handler.lock().take();
            return false;
        }

        true
    }

    pub fn request_shutdown(&self, rt: &Runtime) -> bool {
        self.request_safe_state_change(rt, ThreadState::ShuttingDown)
    }

    pub fn request_force_reboot(&self, rt: &Runtime) -> bool {
        self.request_safe_state_change(rt, ThreadState::ForceRebooting)
    }

    /// Interrupts the thread at the next opcode and wakes blocking syscalls.
    pub fn force_kill(&self) {
        let slot = *self.kill_slot.lock();
        if !slot.is_empty() {
            // SAFETY: the slot points to the executor globals of a live thread;
            // it is cleared under the same lock before the thread frees them.
            unsafe { frankenphp_sys::frankenphp_force_kill_thread(slot) };
        }
    }

    // -----------------------------------------------------------------------
    // Memory handed to C

    /// Keeps a C string alive until the end of the current script and returns its address.
    pub fn pin_c_string(&self, s: &[u8]) -> *const std::os::raw::c_char {
        let end = s.iter().position(|&b| b == 0).unwrap_or(s.len());
        let c_string = CString::new(&s[..end]).expect("NUL bytes were stripped");
        let ptr = c_string.as_ptr();
        self.arena.lock().push(c_string);
        ptr
    }

    /// Keeps a `go_string` array alive until the end of the current script.
    pub fn pin_go_strings(
        &self,
        strings: Vec<frankenphp_sys::go_string>,
    ) -> *mut frankenphp_sys::go_string {
        let raw: Vec<[usize; 2]> = strings.iter().map(|s| [s.len, s.data as usize]).collect();
        let ptr = raw.as_ptr().cast_mut().cast::<frankenphp_sys::go_string>();
        self.string_arrays.lock().push(raw);
        ptr
    }

    pub fn release_arena(&self) {
        self.arena.lock().clear();
        self.string_arrays.lock().clear();
    }

    pub fn current(&self) -> Option<Arc<RequestContext>> {
        self.current.lock().clone()
    }

    // -----------------------------------------------------------------------
    // Called by the C thread loop

    /// Returns the script to execute next, or `None` when the OS thread must exit.
    pub fn before_script(&self, rt: &Runtime) -> Option<String> {
        loop {
            let state = self.state();
            match state {
                ThreadState::ShuttingDown => {
                    self.leave_handler(rt);
                    return None;
                }
                ThreadState::Rebooting | ThreadState::ForceRebooting => return None,
                ThreadState::Reserved | ThreadState::Done | ThreadState::YieldingForReboot => {
                    return None;
                }
                ThreadState::TransitionRequested => {
                    self.apply_transition(rt);
                }
                ThreadState::Booting => {
                    let entry = self.handler.lock().entry_state();
                    self.drain.store(false, Ordering::Release);
                    self.compare_and_swap(ThreadState::Booting, entry);
                }
                ThreadState::RebootReady => {
                    self.request_count.store(0, Ordering::Relaxed);
                    let entry = match &*self.handler.lock() {
                        Handler::Inactive => ThreadState::Inactive,
                        _ => ThreadState::Ready,
                    };
                    self.drain.store(false, Ordering::Release);
                    self.compare_and_swap(ThreadState::RebootReady, entry);
                }
                ThreadState::Inactive => {
                    self.mark_waiting(true);
                    self.wait_for(&[
                        ThreadState::TransitionRequested,
                        ThreadState::ShuttingDown,
                        ThreadState::Rebooting,
                        ThreadState::ForceRebooting,
                    ]);
                    self.mark_waiting(false);
                }
                ThreadState::Ready | ThreadState::TransitionComplete => match self.handler() {
                    Handler::Inactive => {
                        self.compare_and_swap(state, ThreadState::Inactive);
                    }
                    Handler::Regular => {
                        if let Some(script) = self.wait_for_regular_request(rt) {
                            return Some(script);
                        }
                    }
                    Handler::Worker(worker) => return Some(self.start_worker_script(&worker)),
                },
            }
        }
    }

    fn apply_transition(&self, rt: &Runtime) {
        let Some(next) = self.next_handler.lock().take() else {
            // Nothing pending: go back to the current handler.
            let entry = self.handler.lock().entry_state();
            self.drain.store(false, Ordering::Release);
            self.compare_and_swap(ThreadState::TransitionRequested, entry);
            return;
        };

        self.leave_handler(rt);
        let entry = next.entry_state();
        *self.handler.lock() = next;
        self.drain.store(false, Ordering::Release);
        self.compare_and_swap(ThreadState::TransitionRequested, entry);
    }

    /// Detaches the thread from its current handler.
    fn leave_handler(&self, rt: &Runtime) {
        match &*self.handler.lock() {
            Handler::Worker(w) => {
                if let Some(hook) = &w.on_thread_shutdown {
                    hook(self.index);
                }
                w.detach_thread(self.index);
            }
            Handler::Regular => rt.detach_regular(self.index),
            Handler::Inactive => {}
        }
    }

    fn max_requests_reached(&self, rt: &Runtime) -> bool {
        let max = rt.max_requests;
        max > 0 && self.request_count.load(Ordering::Relaxed) >= max
    }

    fn wait_for_regular_request(&self, rt: &Runtime) -> Option<String> {
        // SAFETY: runs on this PHP thread.
        unsafe { frankenphp_sys::frankenphp_update_local_thread_context(false) };

        if self.max_requests_reached(rt) {
            tracing::debug!(
                thread = self.index,
                max_requests = rt.max_requests,
                "max requests reached, restarting thread"
            );
            if self.compare_and_swap(ThreadState::Ready, ThreadState::Rebooting) {
                return None;
            }
        }

        self.mark_waiting(true);
        let taken = rt.regular.take(&self.drain);
        self.mark_waiting(false);

        match taken {
            Take::Request(ctx) => {
                self.request_count.fetch_add(1, Ordering::Relaxed);
                self.total_requests.fetch_add(1, Ordering::Relaxed);
                let script = ctx.data.script_filename.clone();
                *self.current.lock() = Some(ctx);
                Some(script)
            }
            Take::Drained => {
                // A drain without a state change is stale.
                if self.state() == ThreadState::Ready {
                    self.drain.store(false, Ordering::Release);
                }
                None
            }
        }
    }

    fn start_worker_script(&self, worker: &Arc<Worker>) -> String {
        // SAFETY: runs on this PHP thread.
        unsafe { frankenphp_sys::frankenphp_update_local_thread_context(true) };

        if let Some(hook) = &worker.on_thread_ready {
            hook(self.index);
        }

        metrics::get().start_worker(&worker.name);

        let (ctx, _done) =
            RequestContext::headless(worker.boot_request_data(), Some(worker.clone()));
        *self.current.lock() = Some(ctx);
        {
            let mut ws = self.worker_state.lock();
            ws.booting = true;
        }
        self.request_count.store(0, Ordering::Relaxed);

        tracing::debug!(worker = %worker.name, thread = self.index, "starting");

        worker.file_name.clone()
    }

    /// Called after each script. `exit_status` is `EG(exit_status)`.
    pub fn after_script(&self, rt: &Runtime, exit_status: i32) {
        match self.handler() {
            Handler::Worker(worker) => self.tear_down_worker_script(rt, &worker, exit_status),
            Handler::Regular | Handler::Inactive => {
                if let Some(ctx) = self.current.lock().take() {
                    ctx.close();
                    metrics::get().stop_request();
                }
            }
        }
        self.release_arena();
    }

    fn tear_down_worker_script(&self, rt: &Runtime, worker: &Arc<Worker>, exit_status: i32) {
        // A request in flight was killed with the script.
        if let Some(ctx) = self.current.lock().take() {
            ctx.close();
            if ctx.data.kind != crate::context::RequestKind::WorkerBoot {
                metrics::get().stop_worker_request(&worker.name, ctx.started_at.elapsed());
            }
        }

        let metrics = metrics::get();
        let mut ws = self.worker_state.lock();

        if exit_status == 0 && !ws.booting {
            metrics.stop_worker(&worker.name, StopReason::Restart);
            tracing::debug!(worker = %worker.name, thread = self.index, exit_status, "restarting");
            return;
        }

        if !ws.booting {
            metrics.stop_worker(&worker.name, StopReason::Crash);
            tracing::warn!(worker = %worker.name, thread = self.index, exit_status, "unexpected termination, restarting");
            return;
        }

        metrics.stop_worker(&worker.name, StopReason::BootFailure);

        let watcher = rt.watcher_enabled();
        if worker.max_consecutive_failures >= 0
			&& !watcher
			&& ws.failures as i64 >= i64::from(worker.max_consecutive_failures)
			&& rt.report_startup_failure(Error::Config(format!(
				"too many consecutive failures: worker {} has not reached frankenphp_handle_request()",
				worker.file_name
			))) {
			self.set_state(ThreadState::ShuttingDown);
			return;
		}

        if watcher {
            tracing::error!(worker = %worker.name, thread = self.index, "(watcher enabled) worker script has not reached frankenphp_handle_request()");
        } else {
            tracing::warn!(worker = %worker.name, thread = self.index, failures = ws.failures, "worker script has failed on restart");
        }

        let backoff = Duration::from_millis(u64::from(ws.failures * ws.failures) * 100)
            .min(Duration::from_secs(1));
        ws.failures += 1;
        drop(ws);
        std::thread::sleep(backoff);
    }

    /// Called from `frankenphp_handle_request()`: waits for the next request.
    /// Returns `None` when the worker script must end, else the message for
    /// the handler (if any).
    pub fn wait_for_worker_request(&self, rt: &Runtime) -> Option<Option<PhpValue>> {
        let Handler::Worker(worker) = self.handler() else {
            return None;
        };

        let was_booting = {
            let mut ws = self.worker_state.lock();
            let booting = ws.booting;
            if booting {
                ws.booting = false;
                ws.failures = 0;
            }
            booting
        };

        if was_booting {
            // SAFETY: runs on this PHP thread, inside the worker script.
            if !unsafe { frankenphp_sys::frankenphp_shutdown_dummy_request() } {
                tracing::error!(
                    thread = self.index,
                    "cannot shut down the worker boot request"
                );
            }
            if let Some(ctx) = self.current.lock().take() {
                ctx.close();
            }
            metrics::get().ready_worker(&worker.name);
        }

        // The previous request (or the boot request) is fully shut down.
        self.release_arena();

        if self.max_requests_reached(rt) {
            tracing::debug!(worker = %worker.name, thread = self.index, max_requests = rt.max_requests, "max requests reached, restarting");
            if self.compare_and_swap(ThreadState::Ready, ThreadState::Rebooting) {
                return None;
            }
        }

        self.compare_and_swap(ThreadState::TransitionComplete, ThreadState::Ready);

        loop {
            self.mark_waiting(true);
            let taken = worker.pool.take(&self.drain);
            self.mark_waiting(false);

            match taken {
                Take::Request(ctx) => {
                    self.request_count.fetch_add(1, Ordering::Relaxed);
                    self.total_requests.fetch_add(1, Ordering::Relaxed);
                    let message = ctx.message.lock().take();
                    *self.current.lock() = Some(ctx);
                    return Some(message);
                }
                Take::Drained => {
                    if self.state() == ThreadState::Ready {
                        // Stale drain flag.
                        self.drain.store(false, Ordering::Release);
                        continue;
                    }
                    tracing::debug!(worker = %worker.name, thread = self.index, "shutting down");
                    return None;
                }
            }
        }
    }

    /// Called at the end of each worker request.
    pub fn finish_worker_request(&self, handler_return: Option<PhpValue>) {
        let Some(ctx) = self.current.lock().take() else {
            return;
        };

        *ctx.handler_return.lock() = handler_return;
        ctx.close();

        if let Some(worker) = &ctx.worker {
            metrics::get().stop_worker_request(&worker.name, ctx.started_at.elapsed());
        }
    }

    /// Called by C once the OS thread freed its PHP state.
    pub fn on_os_thread_exit(self: &Arc<Self>) {
        self.release_arena();

        let mut state = self.state.lock();
        match *state {
            ThreadState::Rebooting => {
                *state = ThreadState::RebootReady;
                self.state_changed.notify_all();
                drop(state);
                self.restart_os_thread();
            }
            ThreadState::ForceRebooting => {
                *state = ThreadState::YieldingForReboot;
                self.state_changed.notify_all();
            }
            _ => {
                *state = ThreadState::Done;
                self.state_changed.notify_all();
            }
        }
    }

    /// Starts a new OS thread for this slot, retrying while the OS refuses:
    /// an exiting thread still counts towards RLIMIT_NPROC.
    pub fn restart_os_thread(&self) {
        let mut delay = Duration::from_millis(1);
        for _ in 0..10 {
            // SAFETY: starts a detached PHP thread running php_thread() for this slot.
            if unsafe { frankenphp_sys::frankenphp_new_php_thread(self.index) } {
                return;
            }
            std::thread::sleep(delay);
            delay = (delay * 2).min(Duration::from_millis(256));
        }

        tracing::error!(thread = self.index, "failed to restart PHP thread");
        self.set_state(ThreadState::Done);
    }

    /// Starts the OS thread of a reserved slot with the given handler.
    pub fn boot(&self, rt: &Runtime, handler: Handler) -> Result<(), Error> {
        match &handler {
            Handler::Worker(w) => w.attach_thread(self.index),
            Handler::Regular => rt.attach_regular(self.index),
            Handler::Inactive => {}
        }
        *self.handler.lock() = handler;

        if !self.compare_and_swap(ThreadState::Reserved, ThreadState::Booting) {
            return Err(Error::ThreadCreation);
        }

        // SAFETY: starts a detached PHP thread running php_thread() for this slot.
        if !unsafe { frankenphp_sys::frankenphp_new_php_thread(self.index) } {
            self.set_state(ThreadState::Reserved);
            self.leave_handler(rt);
            *self.handler.lock() = Handler::Inactive;
            return Err(Error::ThreadCreation);
        }

        Ok(())
    }
}
