//! Test PHP extensions (`ext1`, `ext2`) compiled from upstream
//! `internal/testext/extensions.c`.

unsafe extern "C" {
	pub static mut module1_entry: [u8; 0];
	pub static mut module2_entry: [u8; 0];
	pub fn test_signal_handler() -> std::os::raw::c_int;
}

/// Address of `ext1`'s `zend_module_entry`.
pub fn module1() -> *mut std::ffi::c_void {
	// SAFETY: only the address of the static is taken.
	unsafe { std::ptr::addr_of_mut!(module1_entry).cast() }
}

/// Address of `ext2`'s `zend_module_entry`.
pub fn module2() -> *mut std::ffi::c_void {
	// SAFETY: only the address of the static is taken.
	unsafe { std::ptr::addr_of_mut!(module2_entry).cast() }
}
