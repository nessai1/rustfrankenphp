//! Compiles the FrankenPHP C layer against a ZTS libphp built with the embed SAPI.
//!
//! The PHP installation is located through `php-config`:
//! 1. `FRANKENPHP_PHP_CONFIG` environment variable (path to php-config);
//! 2. `<workspace>/.php/current/bin/php-config` (see scripts/build-php.sh);
//! 3. `php-config` from `PATH`.

use std::path::{Path, PathBuf};
use std::process::Command;

fn php_config_path() -> PathBuf {
    if let Ok(path) = std::env::var("FRANKENPHP_PHP_CONFIG") {
        return PathBuf::from(path);
    }

    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let local = manifest_dir.join("../../.php/current/bin/php-config");
    if local.exists() {
        return local;
    }

    PathBuf::from("php-config")
}

fn php_config(php_config: &Path, arg: &str) -> String {
    let output = Command::new(php_config)
        .arg(arg)
        .output()
        .unwrap_or_else(|e| panic!("failed to run {} {arg}: {e}", php_config.display()));
    assert!(
        output.status.success(),
        "{} {arg} failed",
        php_config.display()
    );

    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn main() {
    println!("cargo:rerun-if-env-changed=FRANKENPHP_PHP_CONFIG");
    println!("cargo:rerun-if-changed=csrc");

    let php_config_bin = php_config_path();
    let includes = php_config(&php_config_bin, "--includes");
    let prefix = php_config(&php_config_bin, "--prefix");
    let ldflags = php_config(&php_config_bin, "--ldflags");
    let libs = php_config(&php_config_bin, "--libs");
    let version = php_config(&php_config_bin, "--version");

    let mut build = cc::Build::new();
    build
        .files([
            "csrc/frankenphp.c",
            "csrc/types.c",
            "csrc/emulate_php_cli.c",
            "csrc/glue.c",
        ])
        .include("csrc")
        .define("FRANKENPHP_VERSION", "rust-dev")
        .flag_if_supported("-Wno-unused-parameter")
        .flag_if_supported("-Wno-missing-field-initializers")
        .flag_if_supported("-Wno-sign-compare");

    if std::env::var("CARGO_FEATURE_TEST_HOOKS").is_ok() {
        build.define("FRANKENPHP_TEST", None);
    }

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap();
    if target_os == "linux" {
        build.define("_GNU_SOURCE", None);
    }

    for flag in includes.split_whitespace() {
        build.flag(flag);
    }

    build.compile("frankenphp_c");

    let lib_dir = PathBuf::from(&prefix).join("lib");
    println!("cargo:rustc-link-search=native={}", lib_dir.display());
    println!("cargo:rustc-link-lib=dylib=php");
    // For this crate's own test binary; dependents add the rpath themselves.
    println!("cargo:rustc-link-arg=-Wl,-rpath,{}", lib_dir.display());

    for flag in ldflags.split_whitespace().chain(libs.split_whitespace()) {
        if let Some(dir) = flag.strip_prefix("-L") {
            println!("cargo:rustc-link-search=native={dir}");
        } else if let Some(lib) = flag.strip_prefix("-l") {
            println!("cargo:rustc-link-lib={lib}");
        }
    }

    if target_os == "linux" {
        println!("cargo:rustc-link-lib=dl");
        println!("cargo:rustc-link-lib=resolv");
    }

    // Exposed to dependent build scripts as DEP_PHP_LIBDIR / DEP_PHP_VERSION.
    println!("cargo:libdir={}", lib_dir.display());
    // PHP include flags and the C sources, for crates compiling PHP extensions.
    println!("cargo:includes={includes}");
    println!(
        "cargo:csrc={}",
        PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("csrc").display()
    );
    println!("cargo:version={version}");
}
