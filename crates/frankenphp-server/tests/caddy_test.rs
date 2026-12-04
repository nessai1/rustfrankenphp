//! Port of upstream `caddy/caddy_test.go`.
//!
//! Caddyfile `php { root ... }` routes are expressed as `[[site]]` tables
//! (`php_server`), whose routing sends `*.php` requests to PHP the same way.
//!
//! Not ported:
//! - TestJsonEnv: Caddy JSON configuration format; TestEnv covers the behavior.
//! - TestCustomCaddyVariablesInEnv: Caddy placeholders and the `map` directive.
//! - TestPHPServerSplitsTheSamePathAsTheMatchers and
//!   TestPHPServerRejectsPathsSplitDifferentlyWhenEscaped (first assertions):
//!   they need Caddy's `respond` directive in front of `php_server`.
//! - TestWorkerMatchDirectiveDoesNotServeScriptSources (`/rewritten`): needs
//!   Caddy's `rewrite` directive in front of `php_server`.
//! - TestNamedRouteDoesNotShareWorkersOfASiteWithAnotherMercureHub: Mercure.
//! - Named routes (`&(named)`, `invoke`) do not exist; the named route tests
//!   are ported as two independent sites.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use common::*;

const SITE: &str = r#"
[[site]]
listen = ["127.0.0.1:0"]
root = "{testdata}"
"#;

#[tokio::test(flavor = "multi_thread")]
async fn test_php() {
    let server = start(SITE).await;
    let mut tasks = Vec::new();
    for i in 0..100 {
        let url = server.url(0, &format!("/index.php?i={i}"));
        let client = server.client.clone();
        tasks.push(tokio::spawn(async move {
            let resp = client.get(&url).send().await.unwrap();
            assert_eq!(resp.status(), 200);
            assert_eq!(
                resp.text().await.unwrap(),
                format!("I am by birth a Genevese ({i})")
            );
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_large_request() {
    let server = start(SITE).await;
    let resp = server
        .client
        .post(server.url(0, "/large-request.php"))
        .body("f".repeat(1_048_576))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.text().await.unwrap(),
        "Request body size: 1048576 (unknown)"
    );
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_worker() {
    let server = start(&format!(
        r#"
        [[frankenphp.workers]]
        file = "{{testdata}}/index.php"
        num = 2
        {SITE}"#
    ))
    .await;
    let mut tasks = Vec::new();
    for i in 0..100 {
        let url = server.url(0, &format!("/index.php?i={i}"));
        let client = server.client.clone();
        tasks.push(tokio::spawn(async move {
            let body = client.get(&url).send().await.unwrap().text().await.unwrap();
            assert_eq!(body, format!("I am by birth a Genevese ({i})"));
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_global_and_module_worker() {
    let server = start(
        r#"
        [[frankenphp.workers]]
        file = "{testdata}/worker-with-env.php"
        num = 1
        env = { APP_ENV = "global" }

        [[site]]
        listen = ["127.0.0.1:0"]
        root = "{testdata}"
        [[site.workers]]
        file = "worker-with-env.php"
        num = 2
        env = { APP_ENV = "module" }

        [[site]]
        listen = ["127.0.0.1:0"]
        root = "{testdata}"
        "#,
    )
    .await;
    for _ in 0..10 {
        server
            .assert_get(
                &server.url(0, "/worker-with-env.php"),
                200,
                "Worker has APP_ENV=module",
            )
            .await;
        server
            .assert_get(
                &server.url(1, "/worker-with-env.php"),
                200,
                "Worker has APP_ENV=global",
            )
            .await;
    }
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_module_worker_inherits_env() {
    let server = start(
        r#"
        [[site]]
        listen = ["127.0.0.1:0"]
        root = "{testdata}"
        env = { APP_ENV = "inherit_this" }
        [[site.workers]]
        file = "worker-with-env.php"
        "#,
    )
    .await;
    server
        .assert_get(
            &server.url(0, "/worker-with-env.php"),
            200,
            "Worker has APP_ENV=inherit_this",
        )
        .await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_worker_retries_boot_failure_by_default() {
    let dir = tempdir();
    let marker = dir.join("booted");
    let server = start(&format!(
        r#"
        [[frankenphp.workers]]
        file = "{{testdata}}/worker-fail-first-boot.php"
        num = 1
        env = {{ BOOT_MARKER = "{}" }}
        {SITE}"#,
        marker.display()
    ))
    .await;
    server
        .assert_get(
            &server.url(0, "/worker-fail-first-boot.php"),
            200,
            "booted after a failure",
        )
        .await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_named_module_workers() {
    let server = start(
        r#"
        [[site]]
        listen = ["127.0.0.1:0"]
        root = "{testdata}"
        [[site.workers]]
        file = "worker-with-env.php"
        num = 2
        env = { APP_ENV = "one" }
        name = "module1"

        [[site]]
        listen = ["127.0.0.1:0"]
        root = "{testdata}"
        [[site.workers]]
        file = "worker-with-env.php"
        num = 1
        env = { APP_ENV = "two" }
        name = "module2"
        "#,
    )
    .await;
    for _ in 0..10 {
        server
            .assert_get(
                &server.url(0, "/worker-with-env.php"),
                200,
                "Worker has APP_ENV=one",
            )
            .await;
        server
            .assert_get(
                &server.url(1, "/worker-with-env.php"),
                200,
                "Worker has APP_ENV=two",
            )
            .await;
    }
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_env() {
    let server = start(
        r#"
        [[frankenphp.workers]]
        file = "{testdata}/worker-env.php"
        num = 1
        env = { FOO = "bar" }

        [[site]]
        listen = ["127.0.0.1:0"]
        root = "{testdata}"
        env = { FOO = "baz" }
        "#,
    )
    .await;
    server
        .assert_get(&server.url(0, "/worker-env.php"), 200, "bazbar")
        .await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_php_server_directive() {
    let server = start(SITE).await;
    server
        .assert_get(
            &server.url(0, "/"),
            200,
            "I am by birth a Genevese (i not set)",
        )
        .await;
    server
        .assert_get(&server.url(0, "/hello.txt"), 200, "Hello\n")
        .await;
    server
        .assert_get(
            &server.url(0, "/not-found.txt"),
            200,
            "I am by birth a Genevese (i not set)",
        )
        .await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_php_server_splits_the_same_path_as_the_matchers() {
    let server = start(&format!("{SITE}\nindex = \"off\"")).await;
    let addr = server.app().site_addrs(0)[0];
    let resp = raw_get(addr, "/dirindex/index.php/../../hello.php").await;
    assert_eq!((resp.status, resp.body.as_str()), (200, "Hello from PHP"));
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_php_server_rejects_paths_split_differently_when_escaped() {
    let server = start(&format!("{SITE}\nindex = \"off\"")).await;
    let addr = server.app().site_addrs(0)[0];
    let resp = raw_get(addr, "/dirindex/index.php%2f..%2f..%2fhello.php").await;
    assert_eq!(
        (resp.status, resp.body.as_str()),
        (400, "invalid request path")
    );
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_php_server_directive_disable_file_server() {
    let server = start(&format!("{SITE}\nfile_server = false")).await;
    server
        .assert_get(
            &server.url(0, "/"),
            200,
            "I am by birth a Genevese (i not set)",
        )
        .await;
    server
        .assert_get(
            &server.url(0, "/not-found.txt"),
            200,
            "I am by birth a Genevese (i not set)",
        )
        .await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_php_server_directive_hides_config_files() {
    let root = tempdir();
    std::fs::write(root.join("static.txt"), "static").unwrap();
    let config_path = root.join("frankenphp.toml");
    let config = format!(
        r#"
        [admin]
        disabled = true

        [[site]]
        listen = ["127.0.0.1:0"]
        root = "{root}"

        [[site]]
        listen = ["127.0.0.1:0"]
        root = "{root}"
        [[site.workers]]
        file = "{worker}"
        match = ["/matched-path*"]
        num = 1
        "#,
        root = root.display(),
        worker = testdata("worker-with-counter.php"),
    );
    std::fs::write(&config_path, &config).unwrap();

    let server = start_with_config_file(&config_path).await;
    for site in 0..2 {
        server
            .assert_get(&server.url(site, "/static.txt"), 200, "static")
            .await;
        server
            .assert_get(&server.url(site, "/frankenphp.toml"), 404, "")
            .await;
    }
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_php_server_directive_file_server_options() {
    let root = tempdir();
    std::fs::write(root.join("app.css"), "body{}").unwrap();
    std::fs::write(root.join("app.css.zst"), "zstd").unwrap();
    std::fs::write(root.join("secret.txt"), "secret").unwrap();
    std::fs::write(root.join("index.php"), "<?php echo 'php';").unwrap();

    let server = start(&format!(
        r#"
        [[site]]
        listen = ["127.0.0.1:0"]
        root = "{}"
        file_server = {{ precompressed = ["zstd"], hide = ["secret.txt"] }}
        "#,
        root.display()
    ))
    .await;

    let resp = server
        .client
        .get(server.url(0, "/app.css"))
        .header("Accept-Encoding", "zstd")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.headers()["content-encoding"], "zstd");
    assert_eq!(resp.text().await.unwrap(), "zstd");

    server
        .assert_get(&server.url(0, "/app.css"), 200, "body{}")
        .await;
    server
        .assert_get(&server.url(0, "/secret.txt"), 404, "")
        .await;
    server.assert_get(&server.url(0, "/"), 200, "php").await;
    server.stop().await;
}

#[test]
fn test_php_server_directive_file_server_rejects_root() {
    let err = frankenphp_server::Config::from_toml_str(
        r#"
        [[site]]
        listen = ["127.0.0.1:0"]
        file_server = { root = "/srv" }
        "#,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("root"), "{err}");
}

fn globals(
    script_name: &str,
    filename: &str,
    php_self: &str,
    path_info: &str,
    root: &str,
    doc_uri: &str,
    request_uri: &str,
) -> String {
    let line = |k: &str, v: &str| {
        if v.is_empty() {
            format!("{k}:\n")
        } else {
            format!("{k}: {v}\n")
        }
    };
    [
        line("SCRIPT_NAME", script_name),
        line("SCRIPT_FILENAME", filename),
        line("PHP_SELF", php_self),
        line("PATH_INFO", path_info),
        line("DOCUMENT_ROOT", root),
        line("DOCUMENT_URI", doc_uri),
        line("REQUEST_URI", request_uri),
    ]
    .concat()
}

#[tokio::test(flavor = "multi_thread")]
async fn test_php_server_globals() {
    let root = testdata_dir().to_string_lossy().into_owned();
    let script = testdata("server-globals.php");
    let server = start(&format!("{SITE}\nindex = \"server-globals.php\"")).await;

    server
        .assert_get(
            &server.url(0, "/en"),
            200,
            &globals(
                "/server-globals.php",
                &script,
                "/server-globals.php",
                "",
                &root,
                "/server-globals.php",
                "/en",
            ),
        )
        .await;
    server
        .assert_get(
            &server.url(0, "/server-globals.php/en"),
            200,
            &globals(
                "/server-globals.php",
                &script,
                "/server-globals.php/en",
                "/en",
                &root,
                "/server-globals.php",
                "/server-globals.php/en",
            ),
        )
        .await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_worker_php_server_globals() {
    let root = testdata_dir().to_string_lossy().into_owned();
    let root2 = std::env::current_dir()
        .unwrap()
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let script = testdata("server-globals.php");
    let server = start(
        r#"
        [[frankenphp.workers]]
        file = "{testdata}/server-globals.php"
        num = 1

        [[site]]
        listen = ["127.0.0.1:0"]
        root = "{testdata}"
        index = "server-globals.php"

        [[site]]
        listen = ["127.0.0.1:0"]
        root = "{testdata}"
        index = "server-globals.php"
        [[site.workers]]
        file = "server-globals.php"
        num = 1

        [[site]]
        listen = ["127.0.0.1:0"]
        root = "./"
        index = "server-globals.php"
        [[site.workers]]
        file = "{testdata}/server-globals.php"
        num = 1
        match = ["*"]
        "#,
    )
    .await;

    for site in 0..2 {
        server
            .assert_get(
                &server.url(site, "/en"),
                200,
                &globals(
                    "/server-globals.php",
                    &script,
                    "/server-globals.php",
                    "",
                    &root,
                    "/server-globals.php",
                    "/en",
                ),
            )
            .await;
        server
            .assert_get(
                &server.url(site, "/server-globals.php/en"),
                200,
                &globals(
                    "/server-globals.php",
                    &script,
                    "/server-globals.php/en",
                    "/en",
                    &root,
                    "/server-globals.php",
                    "/server-globals.php/en",
                ),
            )
            .await;
    }

    server
        .assert_get(
            &server.url(2, "/en"),
            200,
            &globals("", &script, "", "", &root2, "", "/en"),
        )
        .await;
    server
        .assert_get(
            &server.url(2, "/server-globals.php/en"),
            200,
            &globals("", &script, "", "", &root2, "", "/server-globals.php/en"),
        )
        .await;
    server.stop().await;
}

async fn ten_index_requests(server: &TestServer) {
    for i in 0..10 {
        server
            .assert_get(
                &server.url(0, &format!("/index.php?i={i}")),
                200,
                &format!("I am by birth a Genevese ({i})"),
            )
            .await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_metrics() {
    let server = start(&format!("metrics = true\n{SITE}")).await;
    ten_index_requests(&server).await;

    let threads = num_threads(&server).await as f64;
    let metrics = server.metrics().await;
    assert_eq!(
        metric_value(&metrics, "frankenphp_total_threads"),
        Some(threads),
        "{metrics}"
    );
    assert_eq!(
        metric_value(&metrics, "frankenphp_busy_threads"),
        Some(0.0),
        "{metrics}"
    );
    assert!(metrics.contains("# HELP frankenphp_total_threads Total number of PHP threads"));
    assert!(metrics.contains("# HELP frankenphp_busy_threads Number of busy PHP threads"));
    server.stop().await;
}

fn label(worker: &str) -> String {
    worker.replace('\\', "\\\\")
}

async fn check_worker_metrics(server: &TestServer, worker: &str, workers: f64) {
    let threads = num_threads(server).await as f64;
    let metrics = server.metrics().await;
    let w = label(worker);
    assert_eq!(
        metric_value(&metrics, "frankenphp_total_threads"),
        Some(threads),
        "{metrics}"
    );
    assert_eq!(
        metric_value(&metrics, "frankenphp_busy_threads"),
        Some(workers),
        "{metrics}"
    );
    assert_eq!(
        metric_value(
            &metrics,
            &format!("frankenphp_busy_workers{{worker=\"{w}\"}}")
        ),
        Some(0.0),
        "{metrics}"
    );
    assert_eq!(
        metric_value(
            &metrics,
            &format!("frankenphp_total_workers{{worker=\"{w}\"}}")
        ),
        Some(workers),
        "{metrics}"
    );
    assert_eq!(
        metric_value(
            &metrics,
            &format!("frankenphp_worker_request_count{{worker=\"{w}\"}}")
        ),
        Some(10.0),
        "{metrics}"
    );
    assert_eq!(
        metric_value(
            &metrics,
            &format!("frankenphp_ready_workers{{worker=\"{w}\"}}")
        ),
        Some(workers),
        "{metrics}"
    );
    assert!(metrics.contains(
        "# HELP frankenphp_ready_workers Running workers that have successfully called frankenphp_handle_request at least once"
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn test_worker_metrics() {
    let server = start(&format!(
        r#"metrics = true
        [[frankenphp.workers]]
        file = "{{testdata}}/index.php"
        num = 2
        {SITE}"#
    ))
    .await;
    ten_index_requests(&server).await;
    check_worker_metrics(&server, &testdata("index.php"), 2.0).await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_named_worker_metrics() {
    let server = start(&format!(
        r#"metrics = true
        [[frankenphp.workers]]
        name = "my_app"
        file = "{{testdata}}/index.php"
        num = 2
        {SITE}"#
    ))
    .await;
    ten_index_requests(&server).await;
    check_worker_metrics(&server, "my_app", 2.0).await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_auto_worker_config() {
    let server = start(&format!(
        r#"metrics = true
        [[frankenphp.workers]]
        file = "{{testdata}}/index.php"
        {SITE}"#
    ))
    .await;
    ten_index_requests(&server).await;
    let workers = (num_threads(&server).await - 1) as f64;
    check_worker_metrics(&server, &testdata("index.php"), workers).await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_php_server_worker_match_pool_count() {
    let server = start(
        r#"
        metrics = true
        [[site]]
        listen = ["127.0.0.1:0"]
        root = "{testdata}"
        [[site.workers]]
        file = "{testdata}/dedup-match-worker.php"
        num = 1
        match = ["/match/*"]
        [[site.workers]]
        file = "{testdata}/dedup-plain-worker.php"
        num = 1
        "#,
    )
    .await;
    server
        .assert_get(&server.url(0, "/match/anything"), 200, "dedup-match-worker")
        .await;

    let metrics = server.metrics().await;
    let pools: Vec<String> = metric_lines(&metrics, "frankenphp_total_workers")
        .into_iter()
        .filter(|l| l.contains("dedup-match-worker.php") || l.contains("dedup-plain-worker.php"))
        .collect();
    assert_eq!(pools.len(), 2, "{pools:?}");
    let joined = pools.join("\n");
    let matched = label(&testdata("dedup-match-worker.php"));
    let plain = label(&testdata("dedup-plain-worker.php"));
    assert!(!joined.contains(&format!("{matched}_0")), "{joined}");
    assert!(!joined.contains(&format!("{plain}_0")), "{joined}");
    assert!(joined.contains(&matched), "{joined}");
    assert!(joined.contains(&plain), "{joined}");
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_all_defined_server_vars() {
    let root = testdata_dir().to_string_lossy().into_owned();
    let server = start(&format!(
        "{SITE}\ntry_files = [\"/server-all-vars-ordered.php/path\"]"
    ))
    .await;
    let addr = server.app().site_addrs(0)[0];
    let expected = std::fs::read_to_string(testdata("server-all-vars-ordered.txt"))
        .unwrap()
        .replace("{documentRoot}", &root)
        .replace("\r\n", "\n")
        .replace("{testPort}", &addr.port().to_string())
        .replace("%00</>", "%00%3C/%3E");

    // The `http` crate rejects "<" and ">" in request targets: they are sent
    // percent-encoded, and the expectation is adapted accordingly.
    // As Go's client: Content-Length is the real body size, the userinfo
    // becomes Basic credentials, and the Host header comes from the URL.
    let body = "foo=bar";
    let request = format!(
        "POST /original-path?specialChars=%3E\\x00%00%3C/%3E HTTP/1.1\r\n\
         Host: localhost:{port}\r\n\
         Authorization: Basic dXNlcjo=\r\n\
         Content-Type: application/x-www-form-urlencoded\r\n\
         Content-Length: {len}\r\n\
         Special-Chars: <%00>\r\n\
         X-Empty-Header: \r\n\
         Connection: close\r\n\r\n{body}",
        port = addr.port(),
        len = body.len(),
    );
    let resp = raw_request(addr, request.as_bytes()).await;
    assert_eq!(resp.status, 200, "{}", resp.body);
    assert_eq!(resp.body, expected);
    server.stop().await;
}

async fn check_ini(server: &TestServer, key: &str, value: &str) {
    for _ in 0..2 {
        server
            .assert_get(
                &server.url(0, &format!("/ini.php?key={key}")),
                200,
                &format!("{key}:{value}"),
            )
            .await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_php_ini_configuration() {
    let server = start(&format!(
        r#"
        [frankenphp]
        num_threads = 2
        php_ini = {{ upload_max_filesize = "100M", memory_limit = 10000000 }}
        [[frankenphp.workers]]
        file = "{{testdata}}/ini.php"
        num = 1
        {SITE}"#
    ))
    .await;
    check_ini(&server, "upload_max_filesize", "100M").await;
    check_ini(&server, "memory_limit", "10000000").await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_php_ini_block_configuration() {
    let server = start(&format!(
        r#"
        [frankenphp]
        num_threads = 1
        [frankenphp.php_ini]
        upload_max_filesize = "100M"
        memory_limit = "20000000"
        {SITE}"#
    ))
    .await;
    check_ini(&server, "upload_max_filesize", "100M").await;
    check_ini(&server, "memory_limit", "20000000").await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_os_env() {
    let server = start(&format!(
        r#"
        [frankenphp]
        num_threads = 2
        php_ini = {{ variables_order = "EGPCS" }}
        [[frankenphp.workers]]
        file = "{{testdata}}/env/env.php"
        num = 1
        {SITE}"#
    ))
    .await;
    server
        .assert_get(
            &server.url(0, "/env/env.php?keys[]=ENV1&keys[]=ENV2"),
            200,
            "ENV1=value1,ENV2=value2",
        )
        .await;
    server.stop().await;
}

async fn some_request_gets_503(server: &TestServer, path: &str) {
    let got_503 = Arc::new(AtomicBool::new(false));
    let mut tasks = Vec::new();
    for _ in 0..10 {
        let url = server.url(0, path);
        let client = server.client.clone();
        let got_503 = got_503.clone();
        tasks.push(tokio::spawn(async move {
            let resp = client.get(&url).send().await.unwrap();
            if resp.status() == 503 {
                got_503.store(true, Ordering::Relaxed);
            }
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
    assert!(
        got_503.load(Ordering::Relaxed),
        "at least one request should have failed with a 503 Service Unavailable status"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_max_wait_time() {
    let server = start(&format!(
        "[frankenphp]\nnum_threads = 1\nmax_wait_time = \"1ns\"\n{SITE}"
    ))
    .await;
    some_request_gets_503(&server, "/sleep.php?sleep=10").await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_max_wait_time_worker() {
    let server = start(&format!(
        r#"
        metrics = true
        [frankenphp]
        num_threads = 2
        max_wait_time = "1ns"
        [[frankenphp.workers]]
        num = 1
        name = "service"
        file = "{{testdata}}/sleep.php"
        {SITE}"#
    ))
    .await;
    some_request_gets_503(&server, "/sleep.php?sleep=10&iteration=1").await;
    let metrics = server.metrics().await;
    assert_eq!(
        metric_value(
            &metrics,
            "frankenphp_worker_queue_depth{worker=\"service\"}"
        ),
        Some(0.0),
        "{metrics}"
    );
    server.stop().await;
}

const TWO_WORKERS: &str = r#"
[[frankenphp.workers]]
name = "service1"
file = "{testdata}/index.php"
num = 2
[[frankenphp.workers]]
name = "service2"
file = "{testdata}/ini.php"
num = 3
"#;

#[tokio::test(flavor = "multi_thread")]
async fn test_multi_workers_metrics() {
    let server = start(&format!("metrics = true\n{TWO_WORKERS}{SITE}")).await;
    ten_index_requests(&server).await;

    let threads = num_threads(&server).await as f64;
    let metrics = server.metrics().await;
    let expected = [
        ("frankenphp_total_threads", threads),
        ("frankenphp_busy_threads", 5.0),
        ("frankenphp_busy_workers{worker=\"service1\"}", 0.0),
        ("frankenphp_total_workers{worker=\"service1\"}", 2.0),
        ("frankenphp_total_workers{worker=\"service2\"}", 3.0),
        ("frankenphp_worker_request_count{worker=\"service1\"}", 10.0),
        ("frankenphp_ready_workers{worker=\"service1\"}", 2.0),
        ("frankenphp_ready_workers{worker=\"service2\"}", 3.0),
    ];
    for (sample, value) in expected {
        assert_eq!(
            metric_value(&metrics, sample),
            Some(value),
            "{sample}\n{metrics}"
        );
    }
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_disabled_metrics() {
    let server = start(&format!("{TWO_WORKERS}{SITE}")).await;
    ten_index_requests(&server).await;
    let metrics = server.metrics().await;
    for name in [
        "frankenphp_busy_threads",
        "frankenphp_busy_workers",
        "frankenphp_queue_depth",
        "frankenphp_ready_workers",
        "frankenphp_total_threads",
        "frankenphp_total_workers",
        "frankenphp_worker_request_count",
        "frankenphp_worker_request_time",
    ] {
        assert!(
            metric_lines(&metrics, name).is_empty(),
            "{name} should be missing"
        );
    }
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_worker_restart() {
    let server = start(&format!(
        r#"
        metrics = true
        [[frankenphp.workers]]
        name = "service"
        file = "{{testdata}}/worker-restart.php"
        num = 1
        env = {{ EVERY = "3" }}
        {SITE}"#
    ))
    .await;

    let metrics = server.metrics().await;
    assert!(
        metric_lines(&metrics, "frankenphp_worker_restarts").is_empty(),
        "{metrics}"
    );
    assert_eq!(
        metric_value(&metrics, "frankenphp_ready_workers{worker=\"service\"}"),
        Some(1.0)
    );
    assert_eq!(
        metric_value(&metrics, "frankenphp_total_workers{worker=\"service\"}"),
        Some(1.0)
    );

    for i in 0..10 {
        server
            .assert_get(
                &server.url(0, &format!("/worker-restart.php?i={i}")),
                200,
                &format!("Counter ({i})"),
            )
            .await;
    }

    let metrics = server.metrics().await;
    assert_eq!(
        metric_value(&metrics, "frankenphp_ready_workers{worker=\"service\"}"),
        Some(1.0),
        "{metrics}"
    );
    assert_eq!(
        metric_value(&metrics, "frankenphp_total_workers{worker=\"service\"}"),
        Some(1.0),
        "{metrics}"
    );
    assert_eq!(
        metric_value(&metrics, "frankenphp_worker_restarts{worker=\"service\"}"),
        Some(3.0),
        "{metrics}"
    );
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_sites_do_not_share_their_server() {
    let server = start(
        r#"
        [[site]]
        listen = ["127.0.0.1:0"]
        root = "{testdata}"
        env = { FOO = "named" }

        [[site]]
        listen = ["127.0.0.1:0"]
        root = "{testdata}"
        env = { FOO = "site" }
        "#,
    )
    .await;
    server
        .assert_get(&server.url(1, "/worker-env.php"), 200, "sitesite")
        .await;
    server
        .assert_get(&server.url(0, "/worker-env.php"), 200, "namednamed")
        .await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_sites_do_not_share_workers_with_the_same_config() {
    let site = r#"
        [[site]]
        listen = ["127.0.0.1:0"]
        root = "{testdata}"
        [[site.workers]]
        file = "worker-with-counter.php"
        num = 1
        "#;
    let server = start(&format!("{site}{site}")).await;
    server
        .assert_get(
            &server.url(0, "/worker-with-counter.php"),
            200,
            "requests:1",
        )
        .await;
    server
        .assert_get(
            &server.url(1, "/worker-with-counter.php"),
            200,
            "requests:1",
        )
        .await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_worker_match_directive() {
    let server = start(
        r#"
        [[site]]
        listen = ["127.0.0.1:0"]
        root = "{testdata}/files"
        [[site.workers]]
        file = "../worker-with-counter.php"
        match = ["/matched-path*"]
        num = 1
        "#,
    )
    .await;
    server
        .assert_get(&server.url(0, "/matched-path"), 200, "requests:1")
        .await;
    server
        .assert_get(&server.url(0, "/matched-path/anywhere"), 200, "requests:2")
        .await;
    server
        .assert_get(&server.url(0, "/elsewhere"), 404, "")
        .await;
    let expected = std::fs::read_to_string(testdata("files/static.txt")).unwrap();
    server
        .assert_get(&server.url(0, "/static.txt"), 200, &expected)
        .await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_worker_match_directive_with_multiple_workers() {
    let server = start(
        r#"
        [[site]]
        listen = ["127.0.0.1:0"]
        root = "{testdata}"
        [[site.workers]]
        file = "worker-with-counter.php"
        match = ["/counter/*"]
        num = 1
        [[site.workers]]
        file = "index.php"
        match = ["/index/*"]
        num = 1
        "#,
    )
    .await;
    server
        .assert_get(&server.url(0, "/counter/sub-path"), 200, "requests:1")
        .await;
    server
        .assert_get(
            &server.url(0, "/index/sub-path"),
            200,
            "I am by birth a Genevese (i not set)",
        )
        .await;
    let expected = std::fs::read_to_string(testdata("files/static.txt")).unwrap();
    server
        .assert_get(&server.url(0, "/files/static.txt"), 200, &expected)
        .await;
    server
        .assert_get(&server.url(0, "/hello.php"), 200, "Hello from PHP")
        .await;
    server
        .assert_get(
            &server.url(0, "/index.php"),
            200,
            "I am by birth a Genevese (i not set)",
        )
        .await;
    server
        .assert_get(
            &server.url(0, "/not-matched"),
            200,
            "I am by birth a Genevese (i not set)",
        )
        .await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_worker_match_directive_does_not_serve_script_sources() {
    let server = start(
        r#"
        [[site]]
        listen = ["127.0.0.1:0"]
        root = "{testdata}"
        split = [".php", ".custom"]
        [[site.workers]]
        file = "worker-with-counter.php"
        match = ["/counter/*"]
        num = 1
        "#,
    )
    .await;
    server
        .assert_get(
            &server.url(0, "/split-path.custom"),
            200,
            "SCRIPT_NAME: /split-path.custom\nPHP_SELF: /split-path.custom\nPATH_INFO:\n",
        )
        .await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_worker_match_directive_does_not_serve_php_sources_without_php_split() {
    let server = start(
        r#"
        [[site]]
        listen = ["127.0.0.1:0"]
        root = "{testdata}"
        split = [".phtml"]
        [[site.workers]]
        file = "worker-with-counter.php"
        match = ["/api/*"]
        num = 1
        "#,
    )
    .await;
    server
        .assert_get(
            &server.url(0, "/api/worker-with-counter.php"),
            200,
            "requests:1",
        )
        .await;
    server
        .assert_get(&server.url(0, "/hello.php"), 404, "")
        .await;
    server
        .assert_get(&server.url(0, "/hello.php/"), 404, "")
        .await;
    server
        .assert_get(&server.url(0, "/hello.txt"), 200, "Hello\n")
        .await;
    server.stop().await;
}

/// Upstream falls through to a `respond "Request falls through" 404`
/// directive; this server answers requests no route handles with an empty 404.
#[tokio::test(flavor = "multi_thread")]
async fn test_worker_match_directive_without_file_server() {
    let server = start(
        r#"
        [[site]]
        listen = ["127.0.0.1:0"]
        root = "{testdata}/files"
        index = "off"
        file_server = false
        [[site.workers]]
        file = "../worker-with-counter.php"
        match = ["/some-path"]
        "#,
    )
    .await;
    server
        .assert_get(&server.url(0, "/some-path"), 200, "requests:1")
        .await;
    server
        .assert_get(&server.url(0, "/static.txt"), 404, "")
        .await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_dd() {
    let server = start(
        r#"
        [[site]]
        listen = ["127.0.0.1:0"]
        root = "{testdata}"
        [[site.workers]]
        file = "{testdata}/dd.php"
        num = 1
        match = ["*"]
        "#,
    )
    .await;
    server
        .assert_get(&server.url(0, "/some-path?output=dump123"), 500, "dump123")
        .await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_opcache_reset() {
    let server = start(
        r#"
        metrics = true
        [frankenphp]
        num_threads = 20
        [frankenphp.php_ini]
        "opcache.enable" = "1"
        "opcache.log_verbosity_level" = "4"
        max_execution_time = "30s"

        [[site]]
        listen = ["127.0.0.1:0"]
        root = "{testdata}"
        [[site.workers]]
        file = "sleep.php"
        match = ["/sleep*"]
        num = 20
        "#,
    )
    .await;

    let (_, body) = server
        .get(&server.url(0, "/ini.php?key=opcache.enable"))
        .await;
    if body == "opcache.enable:" {
        eprintln!("OPcache is not loaded, skipping");
        server.stop().await;
        return;
    }

    let mut tasks = Vec::new();
    for i in 0..500 {
        if i % 10 == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let client = server.client.clone();
        let base = server.url(0, "");
        tasks.push(tokio::spawn(async move {
            if i % 10 > 7 {
                let body = client
                    .get(format!("{base}/opcache_reset.php"))
                    .send()
                    .await
                    .unwrap()
                    .text()
                    .await
                    .unwrap();
                assert_eq!(body, "opcache reset done");
                return;
            }
            let n = i % 100;
            let body = client
                .get(format!("{base}/sleep.php?sleep={n}&work={n}"))
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap();
            assert_eq!(
                body,
                format!("slept for {n} ms and worked for {n} iterations")
            );
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
    server.stop().await;
}

/// opcache_reset() reboots PHP while the autoscaler adds threads: a thread
/// booted during the reboot must not start before the main thread is back.
#[tokio::test(flavor = "multi_thread")]
async fn test_opcache_reset_while_autoscaling() {
    let server = start(
        r#"
        [frankenphp]
        num_threads = 1
        max_threads = 12
        [frankenphp.php_ini]
        "opcache.enable" = "1"
        max_execution_time = "30s"

        [[site]]
        listen = ["127.0.0.1:0"]
        root = "{testdata}"
        "#,
    )
    .await;

    let (_, body) = server
        .get(&server.url(0, "/ini.php?key=opcache.enable"))
        .await;
    if body == "opcache.enable:" {
        eprintln!("OPcache is not loaded, skipping");
        server.stop().await;
        return;
    }

    let mut tasks = Vec::new();
    for i in 0..300 {
        if i % 20 == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let client = server.client.clone();
        let base = server.url(0, "");
        tasks.push(tokio::spawn(async move {
            let (path, expected) = if i % 15 == 0 {
                ("/opcache_reset.php".to_owned(), "opcache reset done".to_owned())
            } else {
                (
                    "/sleep.php?sleep=20&work=1000".to_owned(),
                    "slept for 20 ms and worked for 1000 iterations".to_owned(),
                )
            };
            let body = client
                .get(format!("{base}{path}"))
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap();
            assert_eq!(body, expected);
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_log() {
    let server = start(
        r#"
        [[site]]
        listen = ["127.0.0.1:0"]
        root = "{testdata}"
        access_log = true
        [[site.workers]]
        file = "{testdata}/log-frankenphp_log.php"
        "#,
    )
    .await;
    server
        .assert_get(&server.url(0, "/log-frankenphp_log.php?i=0"), 200, "")
        .await;
    server.stop().await;
}

fn public_dir() -> String {
    testdata_dir()
        .join("symlinks/public")
        .to_string_lossy()
        .into_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn test_symlink_worker_paths() {
    let public = public_dir();
    let cases = [
        (
            format!("[[frankenphp.workers]]\nfile = \"{public}/index.php\"\nnum = 1"),
            "/index.php",
            "Request: 0\n",
        ),
        (
            format!("[[frankenphp.workers]]\nfile = \"{public}/nested/index.php\"\nnum = 1"),
            "/nested/index.php",
            "Nested request: 0\n",
        ),
        (
            format!(
                "[[frankenphp.workers]]\nname = \"outside_worker\"\nfile = \"{public}/index.php\"\nnum = 1"
            ),
            "/index.php",
            "Request: 0\n",
        ),
    ];
    for (workers, path, expected) in cases {
        let server = start(&format!(
            "{workers}\n[[site]]\nlisten = [\"127.0.0.1:0\"]\nroot = \"{public}\"\nresolve_root_symlink = true\n"
        ))
        .await;
        server.assert_get(&server.url(0, path), 200, expected).await;
        server.stop().await;
    }

    // Upstream expects "Request: 1": its readiness probe hits index.php first.
    let server = start(&format!(
        r#"
        [[site]]
        listen = ["127.0.0.1:0"]
        root = "{public}"
        resolve_root_symlink = false
        [[site.workers]]
        file = "{public}/index.php"
        num = 1
        "#
    ))
    .await;
    server
        .assert_get(&server.url(0, "/index.php"), 200, "Request: 0\n")
        .await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_symlink_resolve_root() {
    let public = public_dir();
    let test_dir = testdata_dir()
        .join("symlinks/test")
        .to_string_lossy()
        .into_owned();

    let server = start(&format!(
        r#"
        [[frankenphp.workers]]
        file = "{public}/document-root.php"
        num = 1
        [[site]]
        listen = ["127.0.0.1:0"]
        root = "{public}"
        resolve_root_symlink = true
        "#
    ))
    .await;
    server
        .assert_get(
            &server.url(0, "/document-root.php"),
            200,
            &format!("DOCUMENT_ROOT={test_dir}\n"),
        )
        .await;
    server.stop().await;

    let server = start(&format!(
        "[[site]]\nlisten = [\"127.0.0.1:0\"]\nroot = \"{public}\"\nresolve_root_symlink = false\n"
    ))
    .await;
    server
        .assert_get(
            &server.url(0, "/document-root.php"),
            200,
            &format!("DOCUMENT_ROOT={public}\n"),
        )
        .await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_symlink_worker_behavior() {
    let public = public_dir();

    let server = start(&format!(
        "[[site]]\nlisten = [\"127.0.0.1:0\"]\nroot = \"{public}\"\n"
    ))
    .await;
    server
        .assert_get(
            &server.url(0, "/index.php"),
            200,
            "Error: This script must be run in worker mode (FRANKENPHP_WORKER not set to '1')\n",
        )
        .await;
    server.stop().await;

    let server = start(&format!(
        r#"
        [[site]]
        listen = ["127.0.0.1:0"]
        root = "{public}"
        resolve_root_symlink = true
        [[site.workers]]
        file = "index.php"
        num = 1
        "#
    ))
    .await;
    for i in 0..5 {
        server
            .assert_get(
                &server.url(0, "/index.php"),
                200,
                &format!("Request: {i}\n"),
            )
            .await;
    }
    server.stop().await;
}

/// Relies on `set_time_limit()`, which needs ZEND_MAX_EXECUTION_TIMERS (Linux only).
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn test_session_lock_release_on_abort_in_user_save_handler() {
    let server = start(&format!(
        "[frankenphp]\nnum_threads = 2\nmax_threads = 2\n{SITE}"
    ))
    .await;
    let url = server.url(0, "/session_deadlock.php");
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .no_proxy()
        .build()
        .unwrap();

    let get = |client: reqwest::Client, url: String| async move {
        let resp = client.get(&url).send().await?;
        resp.bytes().await.map(|_| ())
    };
    let r1 = tokio::spawn(get(client.clone(), url.clone()));
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let r2 = tokio::spawn(get(client.clone(), url.clone()));
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    get(client.clone(), url.clone())
        .await
        .expect("third request hung -- session lock leaked (issue #2368)");
    let _ = r1.await;
    let _ = r2.await;
    server.stop().await;
}
