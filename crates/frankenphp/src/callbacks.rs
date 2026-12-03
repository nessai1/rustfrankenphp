//! Host callbacks called by the FrankenPHP C layer (see
//! `frankenphp-sys/csrc/frankenphp_host.h`).
//!
//! Rules for every function here:
//! - never unwind: the workspace builds with `panic = "abort"`;
//! - never call back into PHP userland code, so a PHP bailout (`longjmp`)
//!   cannot cross Rust frames;
//! - strings handed to C stay valid until the end of the script (thread arena)
//!   or are allocated with `malloc` when C frees them.

#![allow(clippy::missing_safety_doc)]

use std::ffi::{CStr, c_char, c_int};
use std::ptr;
use std::slice;

use frankenphp_sys as sys;
use sys::{zend_array, zend_llist, zend_long, zend_string, zval};

use crate::cgi;
use crate::context::RequestContext;
use crate::headers;
use crate::runtime;
use crate::thread::PhpThread;

/// Runs a callback body, aborting the process if it panics: unwinding into the
/// C stack is undefined behavior.
fn ffi_guard<R>(name: &str, f: impl FnOnce() -> R) -> R {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(result) => result,
        Err(_) => {
            eprintln!("frankenphp: panic in host callback {name}, aborting");
            std::process::abort();
        }
    }
}

fn thread(index: usize) -> Option<std::sync::Arc<PhpThread>> {
    runtime::thread(index)
}

fn current(index: usize) -> Option<std::sync::Arc<RequestContext>> {
    thread(index)?.current()
}

/// Copies a Rust string into a `malloc`'ed C string that C releases with `free()`.
fn malloc_c_string(s: &str) -> *mut c_char {
    let bytes: Vec<u8> = s.bytes().filter(|&b| b != 0).collect();
    // SAFETY: allocation of len + 1 bytes, filled and NUL-terminated below.
    unsafe {
        let ptr = libc::malloc(bytes.len() + 1).cast::<u8>();
        if ptr.is_null() {
            return ptr::null_mut();
        }
        ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
        *ptr.add(bytes.len()) = 0;
        ptr.cast()
    }
}

unsafe fn zend_string_bytes<'a>(s: *mut zend_string) -> &'a [u8] {
    if s.is_null() {
        return &[];
    }
    let mut len = 0;
    // SAFETY: s is a valid zend_string for the duration of the callback.
    unsafe {
        let data = sys::frankenphp_rs_zend_string_val(s, &mut len);
        slice::from_raw_parts(data.cast(), len)
    }
}

// ---------------------------------------------------------------------------
// Thread lifecycle

#[unsafe(no_mangle)]
pub extern "C" fn go_frankenphp_before_script_execution(thread_index: usize) -> *mut c_char {
    ffi_guard("go_frankenphp_before_script_execution", || {
        let Some(rt) = runtime::runtime() else {
            return ptr::null_mut();
        };
        let Some(thread) = rt.thread(thread_index) else {
            return ptr::null_mut();
        };

        match thread.before_script(&rt) {
            Some(script) => thread.pin_c_string(script.as_bytes()).cast_mut(),
            None => ptr::null_mut(),
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn go_frankenphp_after_script_execution(thread_index: usize, exit_status: c_int) {
    ffi_guard("go_frankenphp_after_script_execution", || {
        let Some(rt) = runtime::runtime() else {
            return;
        };
        if let Some(thread) = rt.thread(thread_index) {
            thread.after_script(&rt, exit_status);
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn go_frankenphp_store_force_kill_slot(
    thread_index: usize,
    slot: sys::force_kill_slot,
) {
    ffi_guard("go_frankenphp_store_force_kill_slot", || {
        if let Some(thread) = thread(thread_index) {
            let previous = std::mem::replace(&mut *thread.kill_slot.lock(), slot);
            if !previous.is_empty() {
                // SAFETY: releases OS resources of the previous slot (no-op on POSIX).
                unsafe { sys::frankenphp_release_thread_for_kill(previous) };
            }
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn go_frankenphp_clear_force_kill_slot(thread_index: usize) {
    ffi_guard("go_frankenphp_clear_force_kill_slot", || {
        if let Some(thread) = thread(thread_index) {
            let previous =
                std::mem::replace(&mut *thread.kill_slot.lock(), sys::force_kill_slot::empty());
            if !previous.is_empty() {
                // SAFETY: see above.
                unsafe { sys::frankenphp_release_thread_for_kill(previous) };
            }
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn go_frankenphp_on_thread_shutdown(thread_index: usize) {
    ffi_guard("go_frankenphp_on_thread_shutdown", || {
        if let Some(thread) = thread(thread_index) {
            thread.on_os_thread_exit();
        }
    })
}

// ---------------------------------------------------------------------------
// Main thread

#[unsafe(no_mangle)]
pub extern "C" fn go_frankenphp_main_thread_is_ready() {
    ffi_guard("go_frankenphp_main_thread_is_ready", || {
        runtime::main_thread_ready();
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn go_frankenphp_shutdown_main_thread() {
    ffi_guard("go_frankenphp_shutdown_main_thread", || {
        runtime::main_thread_stopped();
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn go_is_hot_reload_enabled() -> bool {
    ffi_guard("go_is_hot_reload_enabled", || {
        runtime::runtime().is_some_and(|rt| rt.hot_reload())
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn go_get_custom_php_ini(disable_timeouts: bool) -> *mut c_char {
    ffi_guard("go_get_custom_php_ini", || {
        malloc_c_string(&runtime::php_ini_overrides(disable_timeouts))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn go_init_os_env(main_thread_env: *mut zend_array) {
    ffi_guard("go_init_os_env", || {
        use std::os::unix::ffi::OsStrExt;

        for (key, value) in std::env::vars_os() {
            let key = key.as_bytes();
            let value = value.as_bytes();
            // SAFETY: persistent strings are copied by C; the hash table is persistent.
            unsafe {
                let zkey = sys::frankenphp_init_persistent_string(key.as_ptr().cast(), key.len());
                let zval =
                    sys::frankenphp_init_persistent_string(value.as_ptr().cast(), value.len());
                sys::__hash_update_string__(main_thread_env, zkey, zval);
            }
        }
    })
}

// ---------------------------------------------------------------------------
// Request

#[unsafe(no_mangle)]
pub unsafe extern "C" fn go_update_request_info(
    thread_index: usize,
    info: *mut sys::sapi_request_info,
) -> *mut c_char {
    ffi_guard("go_update_request_info", || {
        let Some(thread) = thread(thread_index) else {
            return ptr::null_mut();
        };
        let Some(ctx) = thread.current() else {
            return ptr::null_mut();
        };
        let data = &ctx.data;

        let path_translated = thread.pin_c_string(data.script_filename.as_bytes());

        if data.kind == crate::context::RequestKind::Message {
            // No HTTP request: only the executed script is known.
            // SAFETY: info is SG(request_info) of this thread; the string lives in the arena.
            unsafe { sys::frankenphp_rs_set_path_translated(info, path_translated) };
            return ptr::null_mut();
        }

        let env_len = data.env.len();
        for (key, value) in &data.env {
            // SAFETY: C copies the key and value into the prepared environment.
            unsafe {
                sys::frankenphp_add_to_prepared_env(
                    key.as_ptr().cast(),
                    key.len(),
                    value.as_ptr().cast(),
                    value.len(),
                    env_len,
                );
            }
        }

        let method = thread.pin_c_string(data.method.as_bytes());
        let query = thread.pin_c_string(data.raw_query.as_bytes());
        let content_type = match data.headers.get(http::header::CONTENT_TYPE) {
            Some(value) if !value.is_empty() => thread.pin_c_string(value.as_bytes()),
            _ => ptr::null(),
        };
        let request_uri = thread.pin_c_string(data.request_uri.as_bytes());

        // SAFETY: info is SG(request_info) of this thread; the strings live in the arena.
        unsafe {
            sys::frankenphp_rs_set_request_info(
                info,
                path_translated,
                method,
                query,
                data.content_length,
                content_type,
                request_uri,
                data.proto_num(),
            );
        }

        match data.headers.get(http::header::AUTHORIZATION) {
            Some(value) if !value.is_empty() => thread.pin_c_string(value.as_bytes()).cast_mut(),
            _ => ptr::null_mut(),
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn go_register_server_variables(
    thread_index: usize,
    track_vars_array: *mut zval,
) -> bool {
    ffi_guard("go_register_server_variables", || {
        let Some(ctx) = current(thread_index) else {
            return false;
        };
        let data = &ctx.data;

        if data.kind == crate::context::RequestKind::Message {
            return false;
        }

        let (ip, port) = match data.connection.remote_addr {
            Some(addr) => (addr.ip().to_string(), addr.port().to_string()),
            None => (String::new(), String::new()),
        };

        // SAFETY: frankenphp_strings is initialized at module startup and never changes.
        let strings = unsafe { &sys::frankenphp_strings };
        let (scheme, https, ssl_protocol, ssl_cipher) = match &data.connection.tls {
            None => (
                strings.http_lowercase,
                strings.empty,
                strings.empty,
                String::new(),
            ),
            Some(tls) => {
                let protocol = match tls.protocol.as_str() {
                    "TLSv1" => strings.tls1,
                    "TLSv1.1" => strings.tls11,
                    "TLSv1.2" => strings.tls12,
                    "TLSv1.3" => strings.tls13,
                    _ => strings.empty,
                };
                (
                    strings.https_lowercase,
                    strings.on,
                    protocol,
                    tls.cipher.clone(),
                )
            }
        };

        let (server_name, server_port) = match cgi::split_host_port(&data.host) {
            Some((host, port)) if !host.is_empty() => (host.to_owned(), port.to_owned()),
            Some((_, port)) => (data.host.clone(), port.to_owned()),
            None => (data.host.clone(), String::new()),
        };
        let server_port = if server_port.is_empty() {
            if data.connection.tls.is_some() {
                "443".to_owned()
            } else {
                "80".to_owned()
            }
        } else {
            server_port
        };

        let server_addr = data
            .connection
            .local_addr
            .map(|a| a.ip().to_string())
            .unwrap_or_default();

        let content_length = data
            .headers
            .get(http::header::CONTENT_LENGTH)
            .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
            .unwrap_or_default();

        let php_self = format!("{}{}", data.script_name, data.path_info);
        let path_translated = if data.path_info.is_empty() {
            String::new()
        } else {
            cgi::sanitized_path_join(&data.document_root, &data.path_info)
        };

        let protocol = data.protocol();

        macro_rules! s {
            ($value:expr) => {
                ($value.as_ptr().cast::<c_char>(), $value.len())
            };
        }

        let (remote_addr, remote_addr_len) = s!(ip);
        let (remote_port, remote_port_len) = s!(port);
        let (document_root, document_root_len) = s!(data.document_root);
        let (path_info, path_info_len) = s!(data.path_info);
        let (path_translated_ptr, path_translated_len) = s!(path_translated);
        let (php_self_ptr, php_self_len) = s!(php_self);
        let (document_uri, document_uri_len) = s!(data.doc_uri);
        let (script_filename, script_filename_len) = s!(data.script_filename);
        let (script_name, script_name_len) = s!(data.script_name);
        let (server_name_ptr, server_name_len) = s!(server_name);
        let (server_port_ptr, server_port_len) = s!(server_port);
        let (server_addr_ptr, server_addr_len) = s!(server_addr);
        let (content_length_ptr, content_length_len) = s!(content_length);
        let (server_protocol, server_protocol_len) = s!(protocol);
        let (http_host, http_host_len) = s!(data.host);
        let (request_uri, request_uri_len) = s!(data.request_uri);
        let (ssl_cipher_ptr, ssl_cipher_len) = s!(ssl_cipher);

        let vars = sys::frankenphp_server_vars {
            total_num_vars: 29 + data.headers.keys_len() + data.env.len(),
            remote_addr,
            remote_addr_len,
            remote_host: remote_addr,
            remote_host_len: remote_addr_len,
            remote_port,
            remote_port_len,
            document_root,
            document_root_len,
            path_info,
            path_info_len,
            path_translated: path_translated_ptr,
            path_translated_len,
            php_self: php_self_ptr,
            php_self_len,
            document_uri,
            document_uri_len,
            script_filename,
            script_filename_len,
            script_name,
            script_name_len,
            server_name: server_name_ptr,
            server_name_len,
            server_port: server_port_ptr,
            server_port_len,
            server_addr: server_addr_ptr,
            server_addr_len,
            content_length: content_length_ptr,
            content_length_len,
            server_protocol,
            server_protocol_len,
            http_host,
            http_host_len,
            request_uri,
            request_uri_len,
            ssl_cipher: ssl_cipher_ptr,
            ssl_cipher_len,
            request_scheme: scheme,
            ssl_protocol,
            https,
        };

        // SAFETY: C copies every string synchronously.
        unsafe { sys::frankenphp_register_server_vars(track_vars_array, vars) };

        for name in data.headers.keys() {
            if name == http::header::HOST {
                // HTTP_HOST comes from the request authority.
                continue;
            }

            let value = data.header_joined(name, ", ");
            // SAFETY: C copies the value; keys are persistent or NUL-terminated.
            unsafe {
                if let Some(key) = headers::common_key(name.as_str()) {
                    sys::frankenphp_register_known_variable(
                        key,
                        value.as_ptr().cast(),
                        value.len(),
                        track_vars_array,
                    );
                } else {
                    let key = headers::uncommon_header_key(name.as_str());
                    sys::frankenphp_register_variable_safe(
                        key.as_ptr().cast(),
                        value.as_ptr().cast(),
                        value.len(),
                        track_vars_array,
                    );
                }
            }
        }

        !data.env.is_empty()
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn go_read_post(
    thread_index: usize,
    buf: *mut c_char,
    count_bytes: usize,
) -> sys::go_read_post_return {
    ffi_guard("go_read_post", || {
        let Some(ctx) = current(thread_index) else {
            return sys::go_read_post_return { r0: 0, r1: false };
        };

        // SAFETY: C provides a writable buffer of count_bytes bytes.
        let buf = unsafe { slice::from_raw_parts_mut(buf.cast::<u8>(), count_bytes) };
        let (read, too_large) = ctx.read_body(buf);

        sys::go_read_post_return {
            r0: read,
            r1: too_large,
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn go_read_cookies(thread_index: usize) -> *mut c_char {
    ffi_guard("go_read_cookies", || {
        let Some(ctx) = current(thread_index) else {
            return ptr::null_mut();
        };

        let cookie = ctx.data.header_joined(&http::header::COOKIE, "; ");
        if cookie.is_empty() {
            return ptr::null_mut();
        }

        // Freed by C in frankenphp_free_request_context(); NUL bytes are removed.
        malloc_c_string(&cookie)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn go_apache_request_headers(
    thread_index: usize,
) -> sys::go_apache_request_headers_return {
    ffi_guard("go_apache_request_headers", || {
        let empty = sys::go_apache_request_headers_return {
            r0: ptr::null_mut(),
            r1: 0,
        };
        let Some(thread) = thread(thread_index) else {
            return empty;
        };
        let Some(ctx) = thread.current() else {
            return empty;
        };
        let data = &ctx.data;

        let mut pairs: Vec<(String, String)> = Vec::new();
        if !data.host.is_empty() {
            pairs.push(("Host".to_owned(), data.host.clone()));
        }
        for name in data.headers.keys() {
            if name == http::header::HOST {
                continue;
            }
            pairs.push((
                canonical_header_name(name.as_str()),
                data.header_joined(name, ", "),
            ));
        }

        let mut strings = Vec::with_capacity(pairs.len() * 2);
        for (key, value) in &pairs {
            for s in [key, value] {
                let ptr = thread.pin_c_string(s.as_bytes());
                strings.push(sys::go_string {
                    len: s.len(),
                    data: ptr,
                });
            }
        }

        let count = pairs.len();
        let array = thread.pin_go_strings(strings);

        sys::go_apache_request_headers_return {
            r0: array,
            r1: count,
        }
    })
}

/// Canonical form of a header name as Go's net/http exposes it: `content-type` becomes `Content-Type`.
fn canonical_header_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut upper = true;
    for c in name.chars() {
        if upper {
            out.extend(c.to_uppercase());
        } else {
            out.push(c);
        }
        upper = c == '-';
    }
    out
}

#[unsafe(no_mangle)]
pub extern "C" fn go_is_context_done(thread_index: usize) -> bool {
    ffi_guard("go_is_context_done", || {
        current(thread_index).is_some_and(|ctx| ctx.is_done())
    })
}

// ---------------------------------------------------------------------------
// Response

#[unsafe(no_mangle)]
pub unsafe extern "C" fn go_ub_write(
    thread_index: usize,
    buf: *mut c_char,
    length: usize,
) -> sys::go_ub_write_return {
    ffi_guard("go_ub_write", || {
        let Some(ctx) = current(thread_index) else {
            // No request (e.g. worker startup): log the output.
            // SAFETY: buf holds length bytes.
            let output = unsafe { slice::from_raw_parts(buf.cast::<u8>(), length) };
            tracing::info!("{}", String::from_utf8_lossy(output));
            return sys::go_ub_write_return {
                r0: length,
                r1: false,
            };
        };

        // SAFETY: buf holds length bytes for the duration of the call.
        let data = unsafe { slice::from_raw_parts(buf.cast::<u8>(), length) };
        let (written, aborted) = ctx.write_body(data);

        sys::go_ub_write_return {
            r0: written,
            r1: aborted,
        }
    })
}

unsafe extern "C" fn collect_header(
    user_data: *mut std::ffi::c_void,
    header: *const c_char,
    header_len: usize,
) {
    // SAFETY: user_data is the &RequestContext passed by go_write_headers.
    let ctx = unsafe { &*user_data.cast::<RequestContext>() };
    let raw = unsafe { slice::from_raw_parts(header.cast::<u8>(), header_len) };
    ctx.add_raw_header(raw);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn go_write_headers(
    thread_index: usize,
    status: c_int,
    headers: *mut zend_llist,
) -> bool {
    ffi_guard("go_write_headers", || {
        let Some(ctx) = current(thread_index) else {
            // Worker script between requests: pretend the headers were sent.
            return true;
        };

        if ctx.is_done() {
            return false;
        }

        // SAFETY: headers is SG(sapi_headers).headers, valid during the call.
        unsafe {
            sys::frankenphp_rs_each_header(
                headers,
                collect_header,
                std::sync::Arc::as_ptr(&ctx).cast_mut().cast(),
            );
        }

        ctx.write_head(status)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn go_sapi_flush(thread_index: usize) -> bool {
    ffi_guard("go_sapi_flush", || {
        let Some(ctx) = current(thread_index) else {
            return false;
        };

        let state = ctx.state.lock();
        if state.is_done {
            return state.client_had_closed;
        }
        drop(state);

        // Chunks are forwarded as soon as PHP writes them, so flushing only
        // reports a client disconnect.
        ctx.client_has_closed()
    })
}

// ---------------------------------------------------------------------------
// Worker mode (not implemented yet)

#[unsafe(no_mangle)]
pub unsafe extern "C" fn go_frankenphp_worker_handle_request_start(
    thread_index: usize,
    parameters: *mut zval,
) -> bool {
    ffi_guard("go_frankenphp_worker_handle_request_start", || {
        let Some(rt) = runtime::runtime() else {
            return false;
        };
        let Some(thread) = rt.thread(thread_index) else {
            return false;
        };

        match thread.wait_for_worker_request(&rt) {
            Some(message) => {
                if let Some(message) = message {
                    // Built on the worker thread, released by frankenphp_handle_request().
                    // SAFETY: parameters is a zval owned by this thread.
                    unsafe { crate::zval::into_zval(&message, parameters) };
                }
                true
            }
            None => false,
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn go_frankenphp_finish_worker_request(
    thread_index: usize,
    retval: *mut zval,
) {
    ffi_guard("go_frankenphp_finish_worker_request", || {
        let Some(thread) = thread(thread_index) else {
            return;
        };

        let handler_return = if retval.is_null() {
            None
        } else {
            // SAFETY: retval is the handler return value, valid during the call.
            match unsafe { crate::zval::from_zval(retval) } {
                Ok(value) => Some(value),
                Err(error) => {
                    tracing::error!(thread = thread_index, %error, "cannot convert return value");
                    None
                }
            }
        };

        thread.finish_worker_request(handler_return);
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn go_frankenphp_finish_php_request(thread_index: usize) {
    ffi_guard("go_frankenphp_finish_php_request", || {
        if let Some(ctx) = current(thread_index) {
            ctx.close();
        }
    })
}

// ---------------------------------------------------------------------------
// Logging

fn syslog_to_tracing(level: c_int, message: &str) {
    // Syslog levels: 0 emerg .. 7 debug.
    match level {
        0..=3 => tracing::error!(syslog_level = level, "{message}"),
        4 => tracing::warn!(syslog_level = level, "{message}"),
        7 => tracing::debug!(syslog_level = level, "{message}"),
        _ => tracing::info!(syslog_level = level, "{message}"),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn go_log(_thread_index: usize, message: *mut c_char, level: c_int) {
    ffi_guard("go_log", || {
        if message.is_null() {
            return;
        }
        // SAFETY: message is a NUL-terminated string valid during the call.
        let message = unsafe { CStr::from_ptr(message) }.to_string_lossy();
        syslog_to_tracing(level, &message);
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn go_log_attrs(
    _thread_index: usize,
    message: *mut zend_string,
    level: zend_long,
    attrs: *mut zval,
) -> *mut c_char {
    ffi_guard("go_log_attrs", || {
        // SAFETY: message is a valid zend_string during the call.
        let message = String::from_utf8_lossy(unsafe { zend_string_bytes(message) });

        let attrs = if attrs.is_null() {
            String::new()
        } else {
            // SAFETY: attrs is a zval owned by this thread.
            match unsafe { crate::zval::from_zval(attrs) } {
                Ok(value) => crate::logfmt::render_attrs(&value),
                // Thrown as a PHP exception by the caller.
                Err(error) => {
                    return malloc_c_string(&format!(
                        "Failed to log message: converting attrs: {error}"
                    ));
                }
            }
        };

        // slog levels: -4 debug, 0 info, 4 warn, 8 error.
        match level {
            i64::MIN..=-1 => tracing::debug!(attrs = %attrs, "{message}"),
            0..=3 => tracing::info!(attrs = %attrs, "{message}"),
            4..=7 => tracing::warn!(attrs = %attrs, "{message}"),
            _ => tracing::error!(attrs = %attrs, "{message}"),
        }

        ptr::null_mut()
    })
}

// ---------------------------------------------------------------------------
// Opcache

#[unsafe(no_mangle)]
pub extern "C" fn go_schedule_opcache_reset(_thread_index: usize) {
    ffi_guard("go_schedule_opcache_reset", || {
        // Asynchronous: the reboot waits for this very thread to yield.
        std::thread::spawn(|| {
            crate::runtime::restart_workers();
        });
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn go_opcache_restart_scheduled(reason: c_int) {
    ffi_guard("go_opcache_restart_scheduled", || {
        let reason = match reason {
            0 => "oom",
            1 => "hash",
            2 => "manual",
            _ => "unknown",
        };
        crate::metrics::get().opcache_restart(reason);
        tracing::warn!(
            reason,
            "opcache restart scheduled: raise opcache.memory_consumption, opcache.max_accelerated_files or opcache.max_wasted_percentage"
        );
    })
}

// ---------------------------------------------------------------------------
// phpinfo()

#[unsafe(no_mangle)]
pub extern "C" fn go_frankenphp_collect_phpinfo() -> sys::go_frankenphp_collect_phpinfo_return {
    ffi_guard("go_frankenphp_collect_phpinfo", || {
        let (entries, modules) = crate::phpinfo::collect();
        sys::go_frankenphp_collect_phpinfo_return {
            r0: entries,
            r1: modules,
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn go_frankenphp_release_phpinfo(
    entries: *mut *mut c_char,
    _modules: *mut *mut c_char,
) {
    ffi_guard("go_frankenphp_release_phpinfo", || {
        crate::phpinfo::release(entries)
    })
}

// ---------------------------------------------------------------------------
// Mercure (not supported)

#[unsafe(no_mangle)]
pub unsafe extern "C" fn go_mercure_publish(
    thread_index: usize,
    topics: *mut zval,
    data: *mut zend_string,
    is_private: bool,
    id: *mut zend_string,
    event_type: *mut zend_string,
    retry: u64,
) -> sys::go_mercure_publish_return {
    ffi_guard("go_mercure_publish", || {
        use crate::mercure::{MercureError, MercureUpdate};

        let status = |r2, r1: *mut c_char, r3| sys::go_mercure_publish_return {
            r0: ptr::null_mut(),
            r1,
            r2,
            r3,
        };

        let hub = current(thread_index)
            .and_then(|ctx| ctx.data.mercure_hub.clone())
            .or_else(|| runtime::runtime().and_then(|rt| rt.mercure_hub.clone()));
        let Some(hub) = hub else {
            tracing::error!("No Mercure hub configured");
            return status(sys::frankenphp_mercure_status::FRANKENPHP_MERCURE_NO_HUB, ptr::null_mut(), 0);
        };

        let text = |s: *mut zend_string| {
            // SAFETY: optional zend_string arguments, valid during the call.
            String::from_utf8_lossy(unsafe { zend_string_bytes(s) }).into_owned()
        };

        // SAFETY: topics is a string or an array of strings (checked by C).
        let topics = match unsafe { crate::zval::from_zval(topics) } {
            Ok(crate::value::PhpValue::String(topic)) => vec![String::from_utf8_lossy(&topic).into_owned()],
            Ok(crate::value::PhpValue::Array(entries)) => entries
                .into_iter()
                .filter_map(|(_, v)| match v {
                    crate::value::PhpValue::String(t) => Some(String::from_utf8_lossy(&t).into_owned()),
                    _ => None,
                })
                .collect(),
            Ok(_) | Err(_) => Vec::new(),
        };

        let mut update = MercureUpdate {
            topics,
            data: text(data),
            private: is_private,
            id: text(id),
            event_type: text(event_type),
            retry,
        };
        if update.id.is_empty() {
            update.id = crate::mercure::generate_id();
        }

        let result = crate::mercure::validate(&update).and_then(|()| hub.publish(&update));
        match result {
            Ok(()) => sys::go_mercure_publish_return {
                // SAFETY: request-scoped string returned to PHP.
                r0: unsafe { sys::frankenphp_rs_new_string(update.id.as_ptr().cast(), update.id.len()) },
                r1: ptr::null_mut(),
                r2: sys::frankenphp_mercure_status::FRANKENPHP_MERCURE_OK,
                r3: 0,
            },
            Err(MercureError::InvalidUpdate { argument, message }) => status(
                sys::frankenphp_mercure_status::FRANKENPHP_MERCURE_INVALID_UPDATE,
                malloc_c_string(&message),
                argument,
            ),
            Err(MercureError::PublishFailed(message)) => {
                tracing::error!(error = %message, "Unable to publish Mercure update");
                status(
                    sys::frankenphp_mercure_status::FRANKENPHP_MERCURE_PUBLISH_FAILED,
                    malloc_c_string(&message),
                    0,
                )
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::canonical_header_name;

    #[test]
    fn canonical_names() {
        assert_eq!(canonical_header_name("content-type"), "Content-Type");
        assert_eq!(canonical_header_name("x-a-b"), "X-A-B");
        assert_eq!(canonical_header_name("host"), "Host");
    }
}
