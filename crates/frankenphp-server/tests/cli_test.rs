//! Tests of the `rustfrankenphp` command line, port of upstream `caddy/php-cli_test.go`.

use std::process::Command;

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_rustfrankenphp"))
}

fn tempdir() -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir =
        std::env::temp_dir().join(format!("rustfrankenphp-cli-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn test_php_cli_runs_a_script_with_arguments_and_exit_status() {
    let dir = tempdir();
    let script = dir.join("script.php");
    std::fs::write(
        &script,
        "<?php echo implode(',', array_slice($argv, 1)); exit(3);",
    )
    .unwrap();

    let output = bin()
        .arg("php-cli")
        .arg(&script)
        .args(["a", "--b"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&output.stdout), "a,--b");
    assert_eq!(output.status.code(), Some(3));
}

#[test]
fn test_php_cli_evaluates_code() {
    let output = bin()
        .args([
            "php-cli",
            "-r",
            "echo PHP_SAPI, '|', $argv[1] ?? ''; exit(5);",
            "arg",
        ])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&output.stdout), "cli|arg");
    assert_eq!(output.status.code(), Some(5));
}

#[test]
fn test_version() {
    let output = bin().arg("version").output().unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.starts_with("rustfrankenphp v"), "{stdout}");
    assert!(stdout.contains(" PHP 8."), "{stdout}");
}

#[test]
fn test_run_reports_invalid_configuration() {
    let dir = tempdir();
    let config = dir.join("bad.toml");
    std::fs::write(&config, "[frankenphp]\nmax_threads = \"lots\"\n").unwrap();
    let output = bin()
        .arg("run")
        .arg("--config")
        .arg(&config)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("max_threads"), "{stderr}");
}

fn php_server_config(args: &[&str]) -> Result<frankenphp_server::Config, String> {
    use clap::Parser;
    let cli = frankenphp_server::cli::Cli::try_parse_from(
        ["rustfrankenphp", "php-server"].iter().chain(args),
    )
    .map_err(|e| e.to_string())?;
    match cli.command {
        frankenphp_server::cli::Command::PhpServer(args) => args.to_config(),
        _ => unreachable!(),
    }
}

#[test]
fn test_php_server_domain_enables_automatic_https() {
    let config = php_server_config(&["--domain", "example.com"]).unwrap();
    let site = &config.sites[0];
    assert_eq!(site.listen, [":443"]);
    assert_eq!(site.hosts, ["example.com"]);
    let acme = site.tls.as_ref().unwrap().acme.as_ref().unwrap();
    assert_eq!(acme.domains, ["example.com"]);
    assert_eq!(config.auto_https, frankenphp_server::config::AutoHttps::On);
    config.validate().unwrap();

    let config = php_server_config(&["-d", "example.com", "--listen", ":8443"]).unwrap();
    assert_eq!(config.sites[0].listen, [":8443"]);

    let config = php_server_config(&[]).unwrap();
    assert_eq!(config.sites[0].listen, [":80"]);
    assert!(config.sites[0].tls.is_none());
}

#[test]
fn test_php_server_mercure_requires_keys() {
    let output = bin()
        .args(["php-server", "--mercure"])
        .env_remove("MERCURE_PUBLISHER_JWT_KEY")
        .env_remove("MERCURE_SUBSCRIBER_JWT_KEY")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("MERCURE_PUBLISHER_JWT_KEY"), "{stderr}");
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// Kills the server if the test fails before stopping it.
struct ChildGuard(std::process::Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Sends `GET /` (HTTP/1.0, so the body is not chunked) and returns the response body, retrying until the server answers.
fn get_body(port: u16) -> String {
    use std::io::{Read, Write};

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        if let Ok(mut stream) = std::net::TcpStream::connect(("127.0.0.1", port)) {
            stream
                .write_all(b"GET / HTTP/1.0\r\nHost: localhost\r\n\r\n")
                .unwrap();
            let mut response = String::new();
            if stream.read_to_string(&mut response).is_ok() && !response.is_empty() {
                return response
                    .split_once("\r\n\r\n")
                    .map(|(_, body)| body.to_owned())
                    .unwrap_or_default();
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "server did not answer"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// Waits until `GET /` answers `expected`.
fn wait_for_body(port: u16, expected: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let body = get_body(port);
        if body == expected {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "expected {expected:?}, got {body:?}"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

#[test]
fn test_reload_command_and_sighup() {
    let dir = tempdir();
    for name in ["a", "b", "c"] {
        std::fs::create_dir(dir.join(name)).unwrap();
        std::fs::write(
            dir.join(name).join("index.php"),
            format!("<?php echo '{name}';"),
        )
        .unwrap();
    }
    let port = free_port();
    let admin = free_port();
    let config = |root: &str| {
        format!(
            "[admin]\nlisten = \"127.0.0.1:{admin}\"\n[frankenphp]\nnum_threads = 2\n\
             [[site]]\nlisten = [\"127.0.0.1:{port}\"]\nroot = \"{}\"\n",
            dir.join(root).display()
        )
    };
    let file = dir.join("frankenphp.toml");
    std::fs::write(&file, config("a")).unwrap();

    let child = bin()
        .arg("run")
        .arg("--config")
        .arg(&file)
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut child = ChildGuard(child);
    wait_for_body(port, "a");

    // `reload` posts the file to the admin endpoint named in it.
    let next = dir.join("next.toml");
    std::fs::write(&next, config("b")).unwrap();
    let output = bin()
        .arg("reload")
        .arg("--config")
        .arg(&next)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(get_body(port), "b");

    // A rejected configuration reports the error and keeps the running one.
    let bad = dir.join("bad.toml");
    std::fs::write(
        &bad,
        format!(
            "[admin]\nlisten = \"127.0.0.1:{admin}\"\n[[site]]\nlisten = [\"127.0.0.1:{port}\"]\nroot = \"{}\"\n",
            dir.join("missing").display()
        ),
    )
    .unwrap();
    let output = bin()
        .arg("reload")
        .arg("--config")
        .arg(&bad)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("reload failed (400"), "{stderr}");
    assert_eq!(get_body(port), "b");

    // SIGHUP re-reads the file given to `run`.
    std::fs::write(&file, config("c")).unwrap();
    // SAFETY: plain kill(2) on our child process.
    unsafe { libc::kill(child.0.id() as i32, libc::SIGHUP) };
    wait_for_body(port, "c");

    // SAFETY: as above.
    unsafe { libc::kill(child.0.id() as i32, libc::SIGTERM) };
    assert!(child.0.wait().unwrap().success());
}

#[test]
fn test_php_server_serves_a_directory() {
    use std::io::{Read, Write};

    let dir = tempdir();
    std::fs::write(dir.join("index.php"), "<?php echo 'php-server ok';").unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut child = bin()
        .args([
            "php-server",
            "--listen",
            &format!("127.0.0.1:{port}"),
            "--root",
        ])
        .arg(&dir)
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let body = loop {
        if let Ok(mut stream) = std::net::TcpStream::connect(("127.0.0.1", port)) {
            stream
                .write_all(
                    b"GET /anything HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
                )
                .unwrap();
            let mut response = String::new();
            stream.read_to_string(&mut response).unwrap();
            break response;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "php-server did not start"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    };

    // SAFETY: plain kill(2) on our child process.
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    let status = child.wait().unwrap();
    assert!(
        body.starts_with("HTTP/1.1 200") && body.contains("php-server ok"),
        "{body}"
    );
    assert!(status.success());
}
