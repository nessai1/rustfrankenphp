//! Port of upstream `cli_test.go`, using the `testcli` example binary.

use std::path::PathBuf;
use std::process::{Command, Output};

fn testcli() -> Command {
    let exe = std::env::current_exe().unwrap();
    let debug_dir = exe.parent().unwrap().parent().unwrap();
    let binary = debug_dir.join("examples").join("testcli");
    if !binary.exists() {
        let status = Command::new(env!("CARGO"))
            .args(["build", "-p", "frankenphp", "--example", "testcli"])
            .status()
            .expect("cargo runs");
        assert!(status.success(), "cannot build the testcli example");
    }

    let mut cmd = Command::new(binary);
    // Fixtures are referenced as testdata/... like upstream.
    cmd.current_dir(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.."));
    cmd
}

fn combined(output: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr))
}

fn run(args: &[&str]) -> Output {
    testcli().args(args).output().expect("testcli runs")
}

#[test]
fn execute_script_cli() {
    let output = run(&["testdata/command.php", "foo", "bar"]);
    assert_eq!(output.status.code(), Some(3));
    let out = combined(&output);
    assert!(out.contains(r#""foo""#), "{out}");
    assert!(out.contains(r#""bar""#));
    assert!(out.contains("From the CLI"));
}

/// https://github.com/php/frankenphp/issues/2690
#[test]
fn execute_script_cli_argv() {
    let code = r#"printf("argv0=%s argc=%d args=%s\n", $argv[0], $argc, json_encode(array_slice($argv, 1)));"#;
    let cases: [(&[&str], &str); 2] = [
        (&["testdata/argv.php", "foo", "bar"], "argv0=testdata/argv.php argc=3 args=[\"foo\",\"bar\"]\n"),
        (&["-r", code, "a", "b"], "argv0=Standard input code argc=3 args=[\"a\",\"b\"]\n"),
    ];
    for (args, want) in cases {
        let output = run(args);
        assert!(output.status.success(), "{}", combined(&output));
        assert_eq!(combined(&output), want);
    }
}

#[test]
fn execute_cli_code() {
    let output = run(&["-r", "echo 'Hello World';"]);
    assert!(output.status.success());
    assert_eq!(combined(&output), "Hello World");
}

/// The CLI prints phpinfo() as plain text, like the CLI SAPI does.
#[test]
fn execute_cli_code_phpinfo_as_text() {
    let output = run(&["-r", "phpinfo();"]);
    assert!(output.status.success());
    let out = combined(&output);
    assert!(out.contains("PHP Version => "), "{out}");
    assert!(out.contains("FrankenPHP => "));
    assert!(out.contains("Rust => rustc"));
    assert!(!out.contains("<!DOCTYPE"));
    assert!(!out.contains("<table>"));
}

/// `-i` and other invocations without a script need the real CLI SAPI (PHP 8.6+).
#[test]
fn execute_cli_phpinfo() {
    let output = run(&["-i"]);
    let out = combined(&output);
    if frankenphp::php_version().version_id < 80600 {
        assert_eq!(output.status.code(), Some(1));
        assert!(out.contains("this functionality is not available in frankenphp php-cli"), "{out}");
    } else {
        assert!(output.status.success(), "{out}");
        assert!(out.contains(&format!("PHP Version => {}", frankenphp::php_version().version)));
    }
}

/// https://github.com/php/frankenphp/issues/1902: pcntl signal handlers fire.
#[test]
fn execute_script_cli_signals() {
    let output = run(&["testdata/command-pcntl.php"]);
    if output.status.code() == Some(2) {
        return; // pcntl/posix not available
    }
    let out = combined(&output);
    assert!(output.status.success(), "{out}");
    assert!(out.contains("ok"), "{out}");
}

#[test]
fn execute_cli_environment() {
    let cases = [
        (r#"echo json_encode([getenv($name), getenv($name, true)]);"#, r#"["inherited","inherited"]"#),
        (
            r#"
$env = getenv();
$localEnv = getenv(null, true);
echo json_encode([is_array($env), $env[$name], is_array($localEnv), $localEnv[$name]]);"#,
            r#"[true,"inherited",true,"inherited"]"#,
        ),
        (
            r#"
$results = [putenv($name . "=changed=value"), getenv($name), getenv($name, true), getenv()[$name]];
$results[] = putenv($name . "=");
$results[] = getenv($name);
$results[] = array_key_exists($name, getenv());
$results[] = putenv($name);
$results[] = getenv($name);
$results[] = getenv($name, true);
$results[] = array_key_exists($name, getenv());
echo json_encode($results);"#,
            r#"[true,"changed=value","changed=value","changed=value",true,"",true,true,false,false,false]"#,
        ),
    ];

    for (code, want) in cases {
        let output = testcli()
            .env("FRANKENPHP_CLI_ENVIRONMENT_TEST", "inherited")
            .args(["-n", "-r", &format!(r#"$name = "FRANKENPHP_CLI_ENVIRONMENT_TEST"; {code}"#)])
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", combined(&output));
        assert_eq!(combined(&output), want);
    }
}

#[test]
fn execute_cli_extension_detection() {
    let output = run(&[
        "-r",
        r#"
if (extension_loaded('frankenphp')) {
    frankenphp_handle_request(static function () {});
}
echo json_encode([
    extension_loaded('frankenphp'),
    in_array('frankenphp', get_loaded_extensions(), true),
    extension_loaded('frankenphp-cli'),
    in_array('frankenphp-cli', get_loaded_extensions(), true),
]);
"#,
    ]);
    assert!(output.status.success(), "{}", combined(&output));
    assert_eq!(combined(&output), "[false,false,true,true]");
}

#[test]
fn execute_cli_http_functions_unavailable() {
    for (name, args) in [
        ("getallheaders", ""),
        ("apache_request_headers", ""),
        ("fastcgi_finish_request", ""),
        ("frankenphp_request_headers", ""),
        ("frankenphp_response_headers", ""),
        ("apache_response_headers", ""),
        ("frankenphp_finish_request", ""),
        ("frankenphp_handle_request", "static function () {}"),
        ("headers_send", "103"),
        ("mercure_publish", "'https://example.com/topic', 'test'"),
    ] {
        let code = format!(
            "\n$function = {name:?};\nif (function_exists($function)) {{\n    $function({args});\n}}\nvar_export(function_exists($function));\n"
        );
        let output = run(&["-r", &code]);
        assert!(output.status.success(), "{name}: {}", combined(&output));
        assert_eq!(combined(&output), "false", "{name}");
    }
}

#[test]
fn execute_cli_log() {
    let output = run(&[
        "-r",
        r#"
frankenphp_log('hello', FRANKENPHP_LOG_LEVEL_WARN, ['k' => 'v']);
try {
    frankenphp_log('invalid context', FRANKENPHP_LOG_LEVEL_ERROR, ['k' => new stdClass()]);
} catch (RuntimeException $e) {
    echo 'caught';
}
"#,
    ]);
    let out = combined(&output);
    assert!(output.status.success(), "{out}");
    assert!(out.contains("WARN hello k=v"), "{out}");
    assert!(out.contains("caught"), "{out}");
}

#[test]
fn execute_cli_native_http_functions() {
    let output = run(&[
        "-r",
        r#"
if (PHP_SAPI !== 'cli') {
    throw new RuntimeException('Expected ordinary CLI');
}
foreach (['header', 'header_remove', 'headers_list', 'headers_sent',
          'http_response_code', 'flush', 'connection_status',
          'connection_aborted', 'ignore_user_abort'] as $function) {
    if (!function_exists($function)) {
        throw new RuntimeException('Missing native function: ' . $function);
    }
}
header('X-CLI-Test: test');
header_remove('X-CLI-Test');
headers_list();
headers_sent();
http_response_code(204);
flush();
connection_status();
connection_aborted();
ignore_user_abort(false);
echo 'ok';
"#,
    ]);
    assert!(output.status.success(), "{}", combined(&output));
    assert_eq!(combined(&output), "ok");
}

#[test]
fn execute_cli_opcache_reset() {
    for (enable_cli, code, want) in [
        ("0", r#"echo json_encode([ini_get('opcache.enable_cli'), opcache_reset()]);"#, r#"["0",false]"#),
        (
            "1",
            r#"
$before = opcache_get_status(false);
$reset = opcache_reset();
$after = opcache_get_status(false);
echo json_encode([ini_get('opcache.enable_cli'), $before['opcache_enabled'],
    $before['restart_pending'], $reset, $after['restart_pending']]);"#,
            r#"["1",true,false,true,true]"#,
        ),
    ] {
        let dir = std::env::temp_dir().join(format!("frankenphp-cli-ini-{}-{enable_cli}", std::process::id()));
        let scan = dir.join("scan");
        std::fs::create_dir_all(&scan).unwrap();
        let ini = dir.join("php.ini");
        std::fs::write(
            &ini,
            format!(
                "opcache.enable=1\nopcache.enable_cli={enable_cli}\nopcache.file_cache_only=0\nopcache.restrict_api=\nopcache.jit=disable\n"
            ),
        )
        .unwrap();

        let code = format!(
            "\nif (!extension_loaded('Zend OPcache')) {{\n    fwrite(STDERR, \"OPcache is not loaded\\n\");\n    exit(77);\n}}\n{code}"
        );
        let output = testcli()
            .env("PHPRC", &ini)
            .env("PHP_INI_SCAN_DIR", &scan)
            .args(["-r", &code])
            .output()
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        if output.status.code() == Some(77) {
            continue;
        }
        assert!(output.status.success(), "{}", combined(&output));
        assert_eq!(combined(&output), want);
    }
}

/// Repeated CLI executions in one process keep stdio usable (port of TestExecuteScriptCLILifecycle).
#[test]
fn execute_script_cli_lifecycle() {
    let dir = std::env::temp_dir().join(format!("frankenphp-cli-lifecycle-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();

    // Runs in this test process: the CLI does not need the runtime.
    for i in 1..=2 {
        let code = format!(
            r#"
if (fstat(STDIN) === false) {{
    exit(1);
}}
fwrite(STDOUT, "cli stdout {i}\n");
fwrite(STDERR, "cli stderr {i}\n");
file_put_contents('{}/cli-lifecycle-script-{i}', 'executed');
exit({});"#,
            dir.display(),
            20 + i
        );
        let args = ["cli-lifecycle".to_owned(), "-n".to_owned(), "-r".to_owned(), code];
        assert_eq!(frankenphp::execute_script_cli(&args[0], &args), 20 + i);
        let marker = std::fs::read_to_string(dir.join(format!("cli-lifecycle-script-{i}"))).unwrap();
        assert_eq!(marker, "executed");
    }

    let _ = std::fs::remove_dir_all(&dir);
}
