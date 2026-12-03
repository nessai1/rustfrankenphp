//! Adds an rpath to libphp so that the binary and the tests find it at runtime.

fn main() {
    if let Ok(lib_dir) = std::env::var("DEP_PHP_LIBDIR") {
        println!("cargo:rustc-link-arg=-Wl,-rpath,{lib_dir}");
    }
}
