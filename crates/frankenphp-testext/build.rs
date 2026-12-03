//! Compiles the test PHP extensions of upstream `internal/testext`.

fn main() {
	println!("cargo:rerun-if-changed=csrc");

	let includes = std::env::var("DEP_PHP_INCLUDES").expect("frankenphp-sys exposes the PHP includes");
	let csrc = std::env::var("DEP_PHP_CSRC").expect("frankenphp-sys exposes its C sources");

	let mut build = cc::Build::new();
	build
		.file("csrc/extensions.c")
		.include("csrc")
		.include(&csrc)
		.flag_if_supported("-Wno-unused-parameter")
		.flag_if_supported("-Wno-missing-field-initializers");
	for flag in includes.split_whitespace() {
		build.flag(flag);
	}
	if std::env::var("CARGO_CFG_TARGET_OS").unwrap() == "linux" {
		build.define("_GNU_SOURCE", None);
	}
	build.compile("frankenphp_testext");

	if let Ok(lib_dir) = std::env::var("DEP_PHP_LIBDIR") {
		println!("cargo:rustc-link-arg=-Wl,-rpath,{lib_dir}");
	}
}
