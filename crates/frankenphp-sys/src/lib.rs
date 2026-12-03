//! Raw FFI declarations for the FrankenPHP C layer (`csrc/frankenphp.c`) and the
//! accessors in `csrc/glue.c`.
//!
//! PHP engine structures are treated as opaque. Field access goes through C
//! helpers so that this crate does not depend on PHP struct layouts.

#![allow(non_camel_case_types)]

use std::os::raw::{c_char, c_int};

macro_rules! opaque {
	($($name:ident),* $(,)?) => {
		$(
			#[repr(C)]
			pub struct $name {
				_private: [u8; 0],
			}
		)*
	};
}

opaque!(
    zval,
    zend_string,
    zend_array,
    zend_llist,
    zend_module_entry,
    sapi_request_info
);

pub type zend_long = i64;

/// `go_string` from frankenphp.h: a borrowed, non NUL-terminated string.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct go_string {
    pub len: usize,
    pub data: *const c_char,
}

/// `force_kill_slot` from frankenphp.h. The thread id is only present on
/// platforms that define `SIGRTMIN` (Linux, FreeBSD).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct force_kill_slot {
    pub vm_interrupt: *mut u8,
    pub timed_out: *mut u8,
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    pub tid: libc::pthread_t,
}

impl force_kill_slot {
    pub const fn empty() -> Self {
        Self {
            vm_interrupt: std::ptr::null_mut(),
            timed_out: std::ptr::null_mut(),
            #[cfg(any(target_os = "linux", target_os = "freebsd"))]
            tid: 0,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.vm_interrupt.is_null()
    }
}

unsafe impl Send for force_kill_slot {}

#[repr(C)]
pub struct frankenphp_server_vars {
    pub total_num_vars: usize,
    pub remote_addr: *const c_char,
    pub remote_addr_len: usize,
    pub remote_host: *const c_char,
    pub remote_host_len: usize,
    pub remote_port: *const c_char,
    pub remote_port_len: usize,
    pub document_root: *const c_char,
    pub document_root_len: usize,
    pub path_info: *const c_char,
    pub path_info_len: usize,
    pub path_translated: *const c_char,
    pub path_translated_len: usize,
    pub php_self: *const c_char,
    pub php_self_len: usize,
    pub document_uri: *const c_char,
    pub document_uri_len: usize,
    pub script_filename: *const c_char,
    pub script_filename_len: usize,
    pub script_name: *const c_char,
    pub script_name_len: usize,
    pub server_name: *const c_char,
    pub server_name_len: usize,
    pub server_port: *const c_char,
    pub server_port_len: usize,
    pub server_addr: *const c_char,
    pub server_addr_len: usize,
    pub content_length: *const c_char,
    pub content_length_len: usize,
    pub server_protocol: *const c_char,
    pub server_protocol_len: usize,
    pub http_host: *const c_char,
    pub http_host_len: usize,
    pub request_uri: *const c_char,
    pub request_uri_len: usize,
    pub ssl_cipher: *const c_char,
    pub ssl_cipher_len: usize,
    pub request_scheme: *mut zend_string,
    pub ssl_protocol: *mut zend_string,
    pub https: *mut zend_string,
}

/// `frankenphp_interned_strings_t`; field order follows
/// `FRANKENPHP_INTERNED_STRINGS_LIST` in frankenphp.h.
#[repr(C)]
pub struct frankenphp_interned_strings_t {
    pub remote_addr: *mut zend_string,
    pub remote_host: *mut zend_string,
    pub remote_port: *mut zend_string,
    pub document_root: *mut zend_string,
    pub path_info: *mut zend_string,
    pub php_self: *mut zend_string,
    pub document_uri: *mut zend_string,
    pub script_filename: *mut zend_string,
    pub script_name: *mut zend_string,
    pub https: *mut zend_string,
    pub https_lowercase: *mut zend_string,
    pub http_lowercase: *mut zend_string,
    pub ssl_protocol: *mut zend_string,
    pub request_scheme: *mut zend_string,
    pub server_name: *mut zend_string,
    pub server_port: *mut zend_string,
    pub server_addr: *mut zend_string,
    pub content_length: *mut zend_string,
    pub server_protocol: *mut zend_string,
    pub http_host: *mut zend_string,
    pub request_uri: *mut zend_string,
    pub ssl_cipher: *mut zend_string,
    pub server_software: *mut zend_string,
    pub frankenphp: *mut zend_string,
    pub gateway_interface: *mut zend_string,
    pub cgi11: *mut zend_string,
    pub auth_type: *mut zend_string,
    pub remote_ident: *mut zend_string,
    pub content_type: *mut zend_string,
    pub path_translated: *mut zend_string,
    pub query_string: *mut zend_string,
    pub remote_user: *mut zend_string,
    pub request_method: *mut zend_string,
    pub tls1: *mut zend_string,
    pub tls11: *mut zend_string,
    pub tls12: *mut zend_string,
    pub tls13: *mut zend_string,
    pub on: *mut zend_string,
    pub empty: *mut zend_string,
}

#[repr(C)]
pub struct frankenphp_version {
    pub major_version: u8,
    pub minor_version: u8,
    pub release_version: u8,
    pub extra_version: *const c_char,
    pub version: *const c_char,
    pub version_id: std::os::raw::c_ulong,
}

#[repr(C)]
pub struct frankenphp_config {
    pub zts: bool,
    pub zend_signals: bool,
    pub zend_max_execution_timers: bool,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum frankenphp_mercure_status {
    FRANKENPHP_MERCURE_OK = 0,
    FRANKENPHP_MERCURE_NO_HUB = 1,
    FRANKENPHP_MERCURE_INVALID_UPDATE = 2,
    FRANKENPHP_MERCURE_PUBLISH_FAILED = 3,
    FRANKENPHP_MERCURE_UNSUPPORTED = 4,
}

// Return structs of the host callbacks, see csrc/frankenphp_host.h.

#[repr(C)]
pub struct go_ub_write_return {
    pub r0: usize,
    pub r1: bool,
}

#[repr(C)]
pub struct go_read_post_return {
    pub r0: usize,
    pub r1: bool,
}

#[repr(C)]
pub struct go_apache_request_headers_return {
    pub r0: *mut go_string,
    pub r1: usize,
}

#[repr(C)]
pub struct go_frankenphp_collect_phpinfo_return {
    pub r0: *mut *mut c_char,
    pub r1: *mut *mut c_char,
}

#[repr(C)]
pub struct go_mercure_publish_return {
    pub r0: *mut zend_string,
    pub r1: *mut c_char,
    pub r2: frankenphp_mercure_status,
    pub r3: u32,
}

pub type frankenphp_rs_header_cb = unsafe extern "C" fn(
    user_data: *mut std::ffi::c_void,
    header: *const c_char,
    header_len: usize,
);

unsafe extern "C" {
    pub static frankenphp_strings: frankenphp_interned_strings_t;

    pub fn frankenphp_get_version() -> frankenphp_version;
    pub fn frankenphp_get_config() -> frankenphp_config;

    pub fn frankenphp_new_main_thread(num_threads: c_int) -> c_int;
    pub fn frankenphp_new_php_thread(thread_index: usize) -> bool;

    pub fn frankenphp_shutdown_dummy_request() -> bool;
    pub fn frankenphp_update_local_thread_context(is_worker: bool);

    pub fn frankenphp_execute_script_cli(
        script: *mut c_char,
        argc: c_int,
        argv: *mut *mut c_char,
        eval: bool,
    ) -> c_int;
    pub fn frankenphp_execute_script_cli_inline(
        script: *mut c_char,
        argc: c_int,
        argv: *mut *mut c_char,
        eval: bool,
    ) -> c_int;

    pub fn frankenphp_register_known_variable(
        z_key: *mut zend_string,
        value: *const c_char,
        val_len: usize,
        track_vars_array: *mut zval,
    );
    pub fn frankenphp_register_variable_safe(
        key: *const c_char,
        var: *const c_char,
        val_len: usize,
        track_vars_array: *mut zval,
    );
    pub fn frankenphp_register_server_vars(
        track_vars_array: *mut zval,
        vars: frankenphp_server_vars,
    );
    pub fn frankenphp_add_to_prepared_env(
        name: *const c_char,
        name_len: usize,
        val: *const c_char,
        val_len: usize,
        size: usize,
    );

    pub fn frankenphp_init_persistent_string(string: *const c_char, len: usize)
    -> *mut zend_string;
    pub fn frankenphp_get_current_memory_limit() -> c_int;

    pub fn frankenphp_init_thread_metrics(max_threads: c_int);
    pub fn frankenphp_destroy_thread_metrics();
    pub fn frankenphp_get_thread_memory_usage(thread_index: usize) -> usize;

    pub fn frankenphp_force_kill_thread(slot: force_kill_slot);
    pub fn frankenphp_release_thread_for_kill(slot: force_kill_slot);

    pub fn register_extensions(m: *mut *mut zend_module_entry, len: c_int);
    pub fn frankenphp_thread_index() -> usize;

    // types.c
    pub fn __hash_update_string__(ht: *mut zend_array, k: *mut zend_string, v: *mut zend_string);

    // glue.c
    pub fn frankenphp_rs_set_request_info(
        info: *mut sapi_request_info,
        path_translated: *const c_char,
        request_method: *const c_char,
        query_string: *const c_char,
        content_length: i64,
        content_type: *const c_char,
        request_uri: *const c_char,
        proto_num: c_int,
    );
    pub fn frankenphp_rs_set_path_translated(
        info: *mut sapi_request_info,
        path_translated: *const c_char,
    );
    pub fn frankenphp_rs_each_header(
        headers: *mut zend_llist,
        callback: frankenphp_rs_header_cb,
        user_data: *mut std::ffi::c_void,
    );
    pub fn frankenphp_rs_zend_string_val(s: *mut zend_string, len: *mut usize) -> *const c_char;
}

pub const FRANKENPHP_RS_NULL: std::os::raw::c_int = 0;
pub const FRANKENPHP_RS_FALSE: std::os::raw::c_int = 1;
pub const FRANKENPHP_RS_TRUE: std::os::raw::c_int = 2;
pub const FRANKENPHP_RS_LONG: std::os::raw::c_int = 3;
pub const FRANKENPHP_RS_DOUBLE: std::os::raw::c_int = 4;
pub const FRANKENPHP_RS_STRING: std::os::raw::c_int = 5;
pub const FRANKENPHP_RS_ARRAY: std::os::raw::c_int = 6;
pub const FRANKENPHP_RS_OTHER: std::os::raw::c_int = 7;

pub type frankenphp_rs_array_cb = unsafe extern "C" fn(
    user_data: *mut std::ffi::c_void,
    is_string_key: bool,
    index: zend_long,
    key: *const c_char,
    key_len: usize,
    value: *mut zval,
);

unsafe extern "C" {
    pub fn frankenphp_rs_zval_kind(zv: *mut zval) -> c_int;
    pub fn frankenphp_rs_zval_long(zv: *mut zval) -> zend_long;
    pub fn frankenphp_rs_zval_double(zv: *mut zval) -> f64;
    pub fn frankenphp_rs_zval_string(zv: *mut zval, len: *mut usize) -> *const c_char;
    pub fn frankenphp_rs_zval_array_each(
        zv: *mut zval,
        callback: frankenphp_rs_array_cb,
        user_data: *mut std::ffi::c_void,
    ) -> bool;
    pub fn frankenphp_rs_new_string(value: *const c_char, len: usize) -> *mut zend_string;
    pub fn frankenphp_rs_zval_set_null(zv: *mut zval);
    pub fn frankenphp_rs_zval_set_bool(zv: *mut zval, value: bool);
    pub fn frankenphp_rs_zval_set_long(zv: *mut zval, value: zend_long);
    pub fn frankenphp_rs_zval_set_double(zv: *mut zval, value: f64);
    pub fn frankenphp_rs_zval_set_string(zv: *mut zval, value: *const c_char, len: usize);
    pub fn frankenphp_rs_zval_set_array(zv: *mut zval, size: u32);
    pub fn frankenphp_rs_zval_array_add_index(array: *mut zval, index: zend_long) -> *mut zval;
    pub fn frankenphp_rs_zval_array_add_key(
        array: *mut zval,
        key: *const c_char,
        key_len: usize,
    ) -> *mut zval;
}
