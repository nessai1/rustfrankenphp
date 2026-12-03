//! Adds an rpath to libphp for the test binaries of this crate and records
//! the compiler version shown by phpinfo().

fn main() {
    if let Ok(lib_dir) = std::env::var("DEP_PHP_LIBDIR") {
        println!("cargo:rustc-link-arg=-Wl,-rpath,{lib_dir}");
    }

    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
    let version = std::process::Command::new(rustc)
        .arg("--version")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|v| v.trim().to_owned())
        .unwrap_or_else(|| "unknown".into());
    println!("cargo:rustc-env=FRANKENPHP_RUSTC_VERSION={version}");
}
