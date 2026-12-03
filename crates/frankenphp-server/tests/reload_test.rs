//! Configuration reloads without restarting the process: `App::reload` and
//! the admin endpoint `POST /load`. Ports of upstream
//! `TestRejectedReloadKeepsThePreviousSiteServing`,
//! `TestRejectedReloadWithAModuleWorkerKeepsThePreviousSiteServing` and
//! `TestAddModuleWorkerViaAdminApi` (`caddy/admin_test.go`).

mod common;

use common::*;
use frankenphp_server::Config;

const ADMIN: &str = "\n[admin]\nlisten = \"127.0.0.1:0\"\n";

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// The configuration text as the harness would build it.
fn toml(text: &str) -> String {
    let mut text = text.replace("{testdata}", &testdata_dir().to_string_lossy());
    if !text.contains("[admin]") {
        text.push_str(ADMIN);
    }
    text
}

fn config(text: &str) -> Config {
    Config::from_toml_str(&toml(text)).unwrap()
}

/// A site on `port` running `script` for every request.
fn site(port: u16, script: &str) -> String {
    format!(
        "[[site]]\nlisten = [\"127.0.0.1:{port}\"]\nroot = \"{{testdata}}\"\ntry_files = [\"{script}\"]\n"
    )
}

fn global_worker(file: &str) -> String {
    format!("[[frankenphp.workers]]\nfile = \"{{testdata}}/{file}\"\nnum = 1\n")
}

/// Number of requests `worker-with-counter.php` has served.
async fn counted_requests(server: &TestServer, url: &str) -> u32 {
    let (status, body) = server.get(url).await;
    assert_eq!(status, 200, "{body}");
    body.strip_prefix("requests:")
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("unexpected worker response {body:?}"))
}

async fn load(server: &TestServer, content_type: Option<&str>, body: String) -> (u16, String) {
    let mut request = server.client.post(server.admin_url("/load")).body(body);
    if let Some(content_type) = content_type {
        request = request.header("Content-Type", content_type);
    }
    let response = request.send().await.unwrap();
    (response.status().as_u16(), response.text().await.unwrap())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_rejected_reload_keeps_the_previous_site_serving() {
    let port = free_port();
    let running = format!(
        "{}{}",
        global_worker("worker-with-counter.php"),
        site(port, "worker-with-counter.php")
    );
    let server = start(&running).await;
    let url = server.url(0, "/");
    let served_before = counted_requests(&server, &url).await;

    // The worker file does not exist.
    let rejected = format!(
        "{}{}",
        global_worker("not-a-worker.php"),
        site(port, "worker-with-counter.php")
    );
    let err = server
        .app()
        .reload(config(&rejected))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("not-a-worker.php"), "{err}");

    // The runtime that served before the rejected reload still serves, and
    // it is the same one: its worker kept counting.
    assert_eq!(counted_requests(&server, &url).await, served_before + 1);

    // Same through the admin endpoint: 400 with the error.
    let (status, body) = load(&server, Some("application/toml"), toml(&rejected)).await;
    assert_eq!(status, 400, "{body}");
    let error: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert!(
        error["error"]
            .as_str()
            .unwrap()
            .contains("not-a-worker.php"),
        "{body}"
    );
    assert_eq!(counted_requests(&server, &url).await, served_before + 2);
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_rejected_reload_with_a_site_worker_keeps_the_previous_site_serving() {
    let port = free_port();
    let with_worker = |file: &str| {
        format!(
            "{}[[site.workers]]\nfile = \"{file}\"\nnum = 1\n",
            site(port, "worker-with-counter.php")
        )
    };
    let server = start(&with_worker("worker-with-counter.php")).await;
    let url = server.url(0, "/");
    let served_before = counted_requests(&server, &url).await;

    let (status, body) = load(
        &server,
        Some("application/toml"),
        toml(&with_worker("not-a-worker.php")),
    )
    .await;
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("not-a-worker.php"), "{body}");
    assert_eq!(counted_requests(&server, &url).await, served_before + 1);
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_rejected_reload_keeps_the_previous_configuration_for_every_error() {
    let port = free_port();
    let server = start(&site(port, "hello.php")).await;
    let url = server.url(0, "/");
    let (_, hello) = server.get(&url).await;

    let busy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let busy_port = busy.local_addr().unwrap().port();
    let cases = [
        ("unknown = 1".to_owned(), "unknown field"),
        (
            "[[site]]\nlisten = [\"127.0.0.1:0\"]\nroot = \"/does/not/exist\"\n".to_owned(),
            "/does/not/exist",
        ),
        (site(busy_port, "hello.php"), "cannot listen"),
        (
            format!(
                "{}tls = {{ cert = \"/missing.pem\", key = \"/missing.key\" }}\n",
                site(free_port(), "hello.php")
            ),
            "missing.pem",
        ),
        (
            format!("{}hot_reload = true\n", site(port, "hello.php")),
            "no Mercure hub configured",
        ),
    ];
    for (text, expected) in cases {
        let (status, body) = load(&server, Some("application/toml"), toml(&text)).await;
        assert_eq!(status, 400, "{text}: {body}");
        assert!(body.contains(expected), "{text}: {body}");
        server.assert_get(&url, 200, &hello).await;
    }

    let (status, body) = load(&server, Some("application/json"), toml(&site(port, "x"))).await;
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("application/toml"), "{body}");

    let response = server
        .client
        .get(server.admin_url("/load"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 405);
    drop(busy);
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_reload_through_the_admin_api() {
    let port = free_port();
    let server = start(&site(port, "hello.php")).await;
    let url = server.url(0, "/");
    let (_, hello) = server.get(&url).await;
    let admin = server.app().admin_addr();

    // A new configuration on the same address: the listener is kept and
    // serves the new routes; a module worker is added.
    let next = format!(
        "{}[[site.workers]]\nfile = \"worker-with-counter.php\"\nnum = 1\n",
        site(port, "worker-with-counter.php")
    );
    let (status, body) = load(&server, Some("application/toml"), toml(&next)).await;
    assert_eq!((status, body.as_str()), (200, ""));
    assert_eq!(server.app().admin_addr(), admin);
    assert_eq!(server.app().site_addrs(0)[0].port(), port);
    server.assert_get(&url, 200, "requests:1").await;

    let (status, threads) = server.get(&server.admin_url("/frankenphp/threads")).await;
    assert_eq!(status, 200);
    let worker = testdata("worker-with-counter.php");
    assert!(
        threads.contains(&format!("Worker PHP Thread - {worker}")),
        "{threads}"
    );

    // Back to the first configuration, without Content-Type.
    let (status, _) = load(&server, None, toml(&site(port, "hello.php"))).await;
    assert_eq!(status, 200);
    server.assert_get(&url, 200, &hello).await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_reload_moves_listeners() {
    let first = free_port();
    let server = start(&format!(
        "{}{}",
        site(first, "hello.php"),
        site(free_port(), "hello.php")
    ))
    .await;
    let (_, hello) = server.get(&server.url(0, "/")).await;

    let second = free_port();
    server
        .app()
        .reload(config(&format!(
            "metrics = true\n{}",
            site(second, "hello.txt")
        )))
        .await
        .unwrap();
    assert_eq!(server.app().site_addrs(0)[0].port(), second);
    assert!(server.app().site_addrs(1).is_empty());

    // The new listener serves the new configuration, the old one is closed.
    let response = server
        .client
        .get(format!("http://127.0.0.1:{second}/"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_ne!(response.text().await.unwrap(), hello);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::net::TcpStream::connect(("127.0.0.1", first)).is_ok() {
        assert!(
            std::time::Instant::now() < deadline,
            "the previous listener still accepts connections"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    // Settings of the new configuration apply: metrics are now collected.
    assert!(server.metrics().await.contains("frankenphp_total_threads"));
    server.stop().await;
}

/// A worker failing at boot is only detected by `init`, after the running
/// runtime stopped: the previous configuration is started again.
#[tokio::test(flavor = "multi_thread")]
async fn test_reload_failing_in_init_restores_the_previous_runtime() {
    let port = free_port();
    let running = format!(
        "{}{}",
        global_worker("worker-with-counter.php"),
        site(port, "worker-with-counter.php")
    );
    let server = start(&running).await;
    let url = server.url(0, "/");
    counted_requests(&server, &url).await;

    let failing = format!(
        "{}max_consecutive_failures = 1\n{}",
        global_worker("failing-worker.php"),
        site(port, "worker-with-counter.php")
    );
    let (status, body) = load(&server, Some("application/toml"), toml(&failing)).await;
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("too many consecutive failures"), "{body}");

    // The previous runtime was restarted: its worker counts from zero again.
    assert_eq!(counted_requests(&server, &url).await, 1);
    assert_eq!(counted_requests(&server, &url).await, 2);
    server.stop().await;
}
