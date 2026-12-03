//! Running PHP scripts in CLI mode, port of upstream `cli.go`.

use std::ffi::CString;
use std::os::raw::c_char;

/// Runs PHP like the `php` CLI with the given `argv` (program name first):
/// `[prog, "script.php", args...]` or `[prog, "-r", "code", args...]`.
/// `script` is the program path reported as the executable. Returns the exit
/// status.
///
/// The runtime does not need to be started. The script runs on the calling
/// thread, which keeps the signal mask the script sets.
pub fn execute_script_cli(script: &str, args: &[String]) -> i32 {
    execute(script, args)
}

/// Runs PHP code like `php -r code args...`.
pub fn execute_code_cli(code: &str, args: &[String]) -> i32 {
    let mut argv = vec!["php".to_owned(), "-r".to_owned(), code.to_owned()];
    argv.extend(args.iter().cloned());
    execute("php", &argv)
}

fn execute(script: &str, args: &[String]) -> i32 {
    let Ok(script) = CString::new(script) else {
        eprintln!("script must not contain NUL bytes");
        return 1;
    };

    let mut args: Vec<CString> = args
        .iter()
        .map(|a| CString::new(a.replace('\0', "")).expect("NUL bytes removed"))
        .collect();
    if args.is_empty() {
        args.push(CString::new("php").expect("static"));
    }

    crate::runtime::register_extensions();

    let mut argv: Vec<*mut c_char> = args.iter().map(|a| a.as_ptr().cast_mut()).collect();
    argv.push(std::ptr::null_mut());

    // Runs on the calling thread, see frankenphp-sys/csrc/PATCHES.md.
    // SAFETY: script and argv outlive the call.
    unsafe {
        frankenphp_sys::frankenphp_execute_script_cli_inline(
            script.as_ptr().cast_mut(),
            args.len() as i32,
            argv.as_mut_ptr(),
            false,
        )
    }
}
