//! Thread state snapshot for debugging (admin API), port of upstream `debugstate.go`.
//! Field names match the upstream JSON output.

use std::sync::atomic::Ordering;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;

use crate::thread::ThreadState;

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct ThreadDebugState {
    pub index: usize,
    pub name: String,
    pub state: String,
    pub is_waiting: bool,
    pub is_busy: bool,
    pub waiting_since_milliseconds: i64,
    #[serde(rename = "CurrentURI")]
    pub current_uri: String,
    pub current_method: String,
    /// Unix time in milliseconds.
    pub request_started_at: i64,
    pub request_count: i64,
    pub memory_usage: i64,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct DebugState {
    pub thread_debug_states: Vec<ThreadDebugState>,
    pub reserved_thread_count: usize,
}

fn state_name(state: ThreadState) -> &'static str {
    match state {
        ThreadState::Reserved => "reserved",
        ThreadState::Booting => "booting",
        ThreadState::Inactive => "inactive",
        ThreadState::Ready => "ready",
        ThreadState::TransitionRequested => "transition requested",
        ThreadState::TransitionComplete => "transition complete",
        ThreadState::ShuttingDown => "shutting down",
        ThreadState::Done => "done",
        ThreadState::Rebooting => "rebooting",
        ThreadState::RebootReady => "reboot ready",
        ThreadState::ForceRebooting => "force rebooting",
        ThreadState::YieldingForReboot => "yielding for reboot",
    }
}

/// Snapshot of every PHP thread. Empty when the runtime is not running.
pub fn debug_state() -> DebugState {
    let Some(rt) = crate::runtime::runtime() else {
        return DebugState::default();
    };

    let mut out = DebugState::default();
    for thread in rt.threads() {
        let state = thread.state();
        if state == ThreadState::Reserved {
            out.reserved_thread_count += 1;
            continue;
        }

        let waiting = thread.waiting_for();
        let is_busy = waiting.is_none()
            && matches!(state, ThreadState::Ready | ThreadState::TransitionComplete);
        // SAFETY: reads an atomic counter of the C metrics array.
        let memory_usage =
            unsafe { frankenphp_sys::frankenphp_get_thread_memory_usage(thread.index) } as i64;

        let mut entry = ThreadDebugState {
            index: thread.index,
            name: thread.handler().name(),
            state: state_name(state).to_owned(),
            is_waiting: waiting.is_some(),
            is_busy,
            waiting_since_milliseconds: waiting.map_or(0, |d| d.as_millis() as i64),
            current_uri: String::new(),
            current_method: String::new(),
            request_started_at: 0,
            request_count: thread.total_requests.load(Ordering::Relaxed) as i64,
            memory_usage,
        };

        if is_busy && let Some(ctx) = thread.current() {
            entry.current_uri = ctx.data.request_uri.clone();
            entry.current_method = ctx.data.method.clone();
            let started = SystemTime::now() - ctx.started_at.elapsed();
            entry.request_started_at = started
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as i64);
        }

        out.thread_debug_states.push(entry);
    }

    out
}
