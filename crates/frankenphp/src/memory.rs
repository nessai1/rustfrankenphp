//! Memory available to the process: the smaller of the system memory and the
//! cgroup limit. Upstream reads the cgroup limit through the Go memory limit;
//! without a Go runtime it is read directly.

/// Available memory in bytes, or 0 if unknown.
pub(crate) fn available() -> u64 {
    let system = total_system_memory();
    match (system, cgroup_limit()) {
        (0, Some(limit)) => limit,
        (system, Some(limit)) => system.min(limit),
        (system, None) => system,
    }
}

#[cfg(target_os = "linux")]
fn total_system_memory() -> u64 {
    // SAFETY: sysinfo fills the provided struct.
    unsafe {
        let mut info: libc::sysinfo = std::mem::zeroed();
        if libc::sysinfo(&mut info) != 0 {
            return 0;
        }
        info.totalram as u64 * u64::from(info.mem_unit)
    }
}

#[cfg(target_os = "macos")]
fn total_system_memory() -> u64 {
    let mut size: u64 = 0;
    let mut len = std::mem::size_of::<u64>();
    let name = c"hw.memsize";
    // SAFETY: sysctlbyname writes at most len bytes into size.
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            (&mut size as *mut u64).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc == 0 { size } else { 0 }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn total_system_memory() -> u64 {
    0
}

/// Memory limit of the cgroup (v2 then v1), if any.
fn cgroup_limit() -> Option<u64> {
    for path in [
        "/sys/fs/cgroup/memory.max",
        "/sys/fs/cgroup/memory/memory.limit_in_bytes",
    ] {
        if let Ok(content) = std::fs::read_to_string(path) {
            let value = content.trim();
            if value == "max" {
                return None;
            }
            if let Ok(limit) = value.parse::<u64>() {
                // cgroup v1 reports a huge number when unlimited.
                return (limit < u64::MAX / 2).then_some(limit);
            }
        }
    }
    None
}
