//! Rows of the FrankenPHP section of `phpinfo()`, port of upstream `phpinfo.go`.
//!
//! C reads the tables without holding a lock, so each generation stays at a
//! fixed address until its last reader releases it.

use std::ffi::{CString, c_char};
use std::sync::Arc;

use parking_lot::Mutex;

struct Table {
    _strings: Vec<CString>,
    entries: Vec<*mut c_char>,
    modules: Vec<*mut c_char>,
    readers: usize,
}

unsafe impl Send for Table {}

struct State {
    extra: Vec<(String, String)>,
    dirty: bool,
    current: Option<Arc<Mutex<Table>>>,
    retired: Vec<Arc<Mutex<Table>>>,
}

static STATE: Mutex<State> = Mutex::new(State {
    extra: Vec::new(),
    dirty: true,
    current: None,
    retired: Vec::new(),
});

/// Adds a row to the FrankenPHP section of `phpinfo()`.
pub fn add_phpinfo_entry(key: impl Into<String>, value: impl Into<String>) {
    let mut state = STATE.lock();
    state.extra.push((key.into(), value.into()));
    state.dirty = true;
}

fn build(extra: &[(String, String)]) -> Table {
    let mut rows: Vec<(String, String)> = extra.to_vec();
    rows.push((
        "Rust".to_owned(),
        env!("FRANKENPHP_RUSTC_VERSION").to_owned(),
    ));
    rows.push((
        "rustfrankenphp".to_owned(),
        env!("CARGO_PKG_VERSION").to_owned(),
    ));

    let mut strings = Vec::new();
    let mut entries = Vec::new();
    for (key, value) in rows {
        for s in [key, value] {
            let c = CString::new(s.replace('\0', "")).expect("NUL bytes removed");
            entries.push(c.as_ptr().cast_mut());
            strings.push(c);
        }
    }
    entries.push(std::ptr::null_mut());

    Table {
        _strings: strings,
        entries,
        modules: vec![std::ptr::null_mut()],
        readers: 0,
    }
}

/// Borrows the current tables; must be followed by [`release`].
pub(crate) fn collect() -> (*mut *mut c_char, *mut *mut c_char) {
    let mut state = STATE.lock();
    if state.dirty || state.current.is_none() {
        let table = Arc::new(Mutex::new(build(&state.extra)));
        if let Some(previous) = state.current.replace(table) {
            if previous.lock().readers > 0 {
                state.retired.push(previous);
            }
        }
        state.dirty = false;
    }

    let current = state.current.as_ref().expect("built above");
    let mut table = current.lock();
    table.readers += 1;
    (table.entries.as_mut_ptr(), table.modules.as_mut_ptr())
}

pub(crate) fn release(entries: *mut *mut c_char) {
    let mut state = STATE.lock();
    let matches = |t: &Arc<Mutex<Table>>| t.lock().entries.as_ptr() == entries.cast_const();

    if let Some(current) = state.current.as_ref().filter(|t| matches(t)) {
        let mut table = current.lock();
        table.readers = table.readers.saturating_sub(1);
        return;
    }

    if let Some(pos) = state.retired.iter().position(matches) {
        let done = {
            let mut table = state.retired[pos].lock();
            table.readers = table.readers.saturating_sub(1);
            table.readers == 0
        };
        if done {
            state.retired.remove(pos);
        }
    }
}
