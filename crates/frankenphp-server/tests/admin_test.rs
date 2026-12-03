//! Port of upstream `caddy/admin_test.go`.
//!
//! TestAddModuleWorkerViaAdminApi,
//! TestRejectedReloadKeepsThePreviousSiteServing and
//! TestRejectedReloadWithAModuleWorkerKeepsThePreviousSiteServing load new
//! configurations through `/load`: they are ported in `reload_test.rs`.
//! Not ported: TestRegisteredModuleWorkerPoolsMustBeCorrect (several `php`
//! handlers in one route, which the TOML configuration cannot express).

mod common;

use common::*;

/// `rewrite <script>` in front of `php`: every request runs the script.
fn site_running(script: &str) -> String {
    format!(
        "[[site]]\nlisten = [\"127.0.0.1:0\"]\nroot = \"{{testdata}}\"\ntry_files = [\"{script}\"]\n"
    )
}

async fn admin(server: &TestServer, method: reqwest::Method, path: &str) -> (u16, String) {
    let resp = server
        .client
        .request(method, server.admin_url(path))
        .send()
        .await
        .unwrap();
    (resp.status().as_u16(), resp.text().await.unwrap())
}

async fn debug_state(server: &TestServer) -> serde_json::Value {
    let (status, body) = admin(server, reqwest::Method::GET, "/frankenphp/threads").await;
    assert_eq!(status, 200);
    serde_json::from_str(&body).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn test_restart_worker_via_admin_api() {
    let server = start(&format!(
        "[[frankenphp.workers]]\nfile = \"{{testdata}}/worker-with-counter.php\"\nnum = 1\n{}",
        site_running("worker-with-counter.php")
    ))
    .await;
    let restart = |s| admin(s, reqwest::Method::POST, "/frankenphp/workers/restart");

    assert_eq!(
        restart(&server).await,
        (200, "workers restarted successfully\n".to_owned())
    );
    server
        .assert_get(&server.url(0, "/"), 200, "requests:1")
        .await;
    server
        .assert_get(&server.url(0, "/"), 200, "requests:2")
        .await;
    assert_eq!(
        restart(&server).await,
        (200, "workers restarted successfully\n".to_owned())
    );
    server
        .assert_get(&server.url(0, "/"), 200, "requests:1")
        .await;

    let (status, _) = admin(&server, reqwest::Method::GET, "/frankenphp/workers/restart").await;
    assert_eq!(status, 405);
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_restart_worker_via_admin_api_reports_skipped_restart() {
    let server = start(&format!(
        "[[frankenphp.workers]]\nfile = \"{{testdata}}/worker-with-counter.php\"\nnum = 1\n{}",
        site_running("worker-with-counter.php")
    ))
    .await;
    // Stands in for a stopping server.
    tokio::task::spawn_blocking(frankenphp::shutdown)
        .await
        .unwrap();
    let (status, _) = admin(
        &server,
        reqwest::Method::POST,
        "/frankenphp/workers/restart",
    )
    .await;
    assert_eq!(status, 503);
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_show_the_correct_thread_debug_status() {
    let server = start(&format!(
        r#"
        [frankenphp]
        num_threads = 1
        max_threads = 6
        [[frankenphp.workers]]
        file = "{{testdata}}/worker-with-counter.php"
        num = 1
        [[frankenphp.workers]]
        file = "{{testdata}}/index.php"
        num = 1
        {}"#,
        site_running("worker-with-counter.php")
    ))
    .await;

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let state = loop {
        let state = debug_state(&server).await;
        let threads = state["ThreadDebugStates"].as_array().unwrap();
        if threads.len() == 3 && threads[0]["State"] == "ready" {
            break state;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "regular PHP thread did not become ready: {state}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    };

    let threads = state["ThreadDebugStates"].as_array().unwrap();
    assert_eq!(threads[0]["State"], "ready");
    assert!(
        threads[1]["Name"]
            .as_str()
            .unwrap()
            .contains("worker-with-counter.php")
    );
    assert!(threads[2]["Name"].as_str().unwrap().contains("index.php"));
    assert_eq!(state["ReservedThreadCount"], 3);
    assert_eq!(threads.len(), 3);
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_thread_debug_state_metrics_after_requests() {
    let server = start(&format!(
        "[frankenphp]\nnum_threads = 2\n[[frankenphp.workers]]\nfile = \"{{testdata}}/worker-with-counter.php\"\nnum = 1\n{}",
        site_running("worker-with-counter.php")
    ))
    .await;
    for i in 1..=3 {
        server
            .assert_get(&server.url(0, "/"), 200, &format!("requests:{i}"))
            .await;
    }

    let state = debug_state(&server).await;
    let mut has_request_count = false;
    for thread in state["ThreadDebugStates"].as_array().unwrap() {
        if thread["RequestCount"].as_i64().unwrap() > 0 {
            has_request_count = true;
            assert!(thread["MemoryUsage"].as_i64().unwrap() > 0, "{thread}");
        }
    }
    assert!(has_request_count, "{state}");
    server.stop().await;
}

async fn spam(
    server: &TestServer,
    path: &str,
    max_tries: usize,
    done: impl Fn(usize) -> bool,
) -> usize {
    let mut threads = num_threads(server).await;
    for _ in 0..max_tries {
        let mut tasks = Vec::new();
        for _ in 0..200 {
            let client = server.client.clone();
            let url = server.url(0, path);
            tasks.push(tokio::spawn(async move {
                let body = client.get(&url).send().await.unwrap().text().await.unwrap();
                assert_eq!(body, "slept for 2 ms and worked for 1000 iterations");
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }
        threads = num_threads(server).await;
        if done(threads) {
            break;
        }
    }
    threads
}

#[tokio::test(flavor = "multi_thread")]
async fn test_auto_scale_worker_threads() {
    let server = start(&format!(
        r#"
        [frankenphp]
        max_threads = 10
        num_threads = 1
        [[frankenphp.workers]]
        file = "{{testdata}}/sleep.php"
        num = 1
        max_threads = 3
        {}"#,
        site_running("sleep.php")
    ))
    .await;
    let threads = spam(&server, "/?sleep=2&work=1000", 10, |n| n > 2).await;
    assert_ne!(
        threads, 2,
        "at least one thread should have been auto-scaled"
    );
    assert!(
        threads <= 4,
        "at most 3 max_threads + 1 regular thread should be present, got {threads}"
    );
    server.stop().await;
}

/// Needs at least 2x40MB of available memory.
#[tokio::test(flavor = "multi_thread")]
async fn test_auto_scale_regular_threads_on_automatic_thread_limit() {
    let server = start(
        r#"
        [frankenphp]
        max_threads = "auto"
        num_threads = 1
        php_ini = { memory_limit = "40M" }
        [[site]]
        listen = ["127.0.0.1:0"]
        root = "{testdata}"
        "#,
    )
    .await;
    let threads = spam(&server, "/sleep.php?sleep=2&work=1000", 10, |n| n > 1).await;
    assert_ne!(threads, 1);
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_admin_unknown_path_and_disabled_admin() {
    let server = start("[[site]]\nlisten = [\"127.0.0.1:0\"]\nroot = \"{testdata}\"\n").await;
    let (status, body) = admin(&server, reqwest::Method::GET, "/nope").await;
    assert_eq!(status, 404, "{body}");
    server.stop().await;

    let server = start(
        "[admin]\ndisabled = true\n[[site]]\nlisten = [\"127.0.0.1:0\"]\nroot = \"{testdata}\"\n",
    )
    .await;
    assert!(server.app().admin_addr().is_none());
    server.stop().await;
}
