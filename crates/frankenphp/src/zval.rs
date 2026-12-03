//! Conversion between `zval` and [`PhpValue`]. Must run on the PHP thread
//! that owns the zval.

use std::ffi::{c_char, c_void};

use frankenphp_sys as sys;
use sys::{zend_long, zval};

use crate::value::{ArrayKey, PhpValue};

/// Reads a zval. Objects, resources and recursive arrays are not supported.
///
/// # Safety
/// `zv` must be a valid zval owned by the current thread.
pub(crate) unsafe fn from_zval(zv: *mut zval) -> Result<PhpValue, String> {
    // SAFETY: zv is valid per the caller contract.
    unsafe {
        Ok(match sys::frankenphp_rs_zval_kind(zv) {
            sys::FRANKENPHP_RS_NULL => PhpValue::Null,
            sys::FRANKENPHP_RS_FALSE => PhpValue::Bool(false),
            sys::FRANKENPHP_RS_TRUE => PhpValue::Bool(true),
            sys::FRANKENPHP_RS_LONG => PhpValue::Int(sys::frankenphp_rs_zval_long(zv)),
            sys::FRANKENPHP_RS_DOUBLE => PhpValue::Float(sys::frankenphp_rs_zval_double(zv)),
            sys::FRANKENPHP_RS_STRING => {
                let mut len = 0;
                let data = sys::frankenphp_rs_zval_string(zv, &mut len);
                PhpValue::String(std::slice::from_raw_parts(data.cast::<u8>(), len).to_vec())
            }
            sys::FRANKENPHP_RS_ARRAY => {
                let mut collector = Collector {
                    entries: Vec::new(),
                    error: None,
                };
                if !sys::frankenphp_rs_zval_array_each(
                    zv,
                    collect_entry,
                    (&mut collector as *mut Collector).cast(),
                ) {
                    return Err("cannot convert a recursive array".to_owned());
                }
                if let Some(error) = collector.error {
                    return Err(error);
                }
                PhpValue::Array(collector.entries)
            }
            _ => return Err("unsupported zval type".to_owned()),
        })
    }
}

struct Collector {
    entries: Vec<(ArrayKey, PhpValue)>,
    error: Option<String>,
}

unsafe extern "C" fn collect_entry(
    user_data: *mut c_void,
    is_string_key: bool,
    index: zend_long,
    key: *const c_char,
    key_len: usize,
    value: *mut zval,
) {
    // SAFETY: user_data is the Collector passed by from_zval; key and value are valid during the call.
    unsafe {
        let collector = &mut *user_data.cast::<Collector>();
        if collector.error.is_some() {
            return;
        }

        let key = if is_string_key {
            ArrayKey::String(std::slice::from_raw_parts(key.cast::<u8>(), key_len).to_vec())
        } else {
            ArrayKey::Int(index)
        };

        match from_zval(value) {
            Ok(value) => collector.entries.push((key, value)),
            Err(error) => collector.error = Some(error),
        }
    }
}

/// Writes a value into an uninitialized zval, allocating with the Zend memory manager.
///
/// # Safety
/// `zv` must point to writable zval storage on the current PHP thread.
pub(crate) unsafe fn into_zval(value: &PhpValue, zv: *mut zval) {
    // SAFETY: zv is writable per the caller contract.
    unsafe {
        match value {
            PhpValue::Null => sys::frankenphp_rs_zval_set_null(zv),
            PhpValue::Bool(b) => sys::frankenphp_rs_zval_set_bool(zv, *b),
            PhpValue::Int(i) => sys::frankenphp_rs_zval_set_long(zv, *i),
            PhpValue::Float(f) => sys::frankenphp_rs_zval_set_double(zv, *f),
            PhpValue::String(s) => {
                sys::frankenphp_rs_zval_set_string(zv, s.as_ptr().cast(), s.len())
            }
            PhpValue::Array(entries) => {
                sys::frankenphp_rs_zval_set_array(zv, entries.len() as u32);
                for (key, entry) in entries {
                    let slot = match key {
                        ArrayKey::Int(i) => sys::frankenphp_rs_zval_array_add_index(zv, *i),
                        ArrayKey::String(k) => {
                            sys::frankenphp_rs_zval_array_add_key(zv, k.as_ptr().cast(), k.len())
                        }
                    };
                    into_zval(entry, slot);
                }
            }
        }
    }
}
