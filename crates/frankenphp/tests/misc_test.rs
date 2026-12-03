//! Port of upstream `statusline_test.go`, `nuldocumentroot_test.go`,
//! `finishrequest_realserver_test.go`, `flush_after_finish_test.go`,
//! `persistent_resources_test.go` and `maxrequests_regular_test.go`.

mod common;

use std::io::Read;
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

use common::{Handler, TestOptions, TestRequest, run_test, testdata_server, with_runtime};
use frankenphp::{Config, Server, WorkerConfig};
use http::StatusCode;

async fn eventually(what: &str, mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !check() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// A status line shorter than 9 bytes (`header("HTTP/")`) once caused an out-of-bounds read.
#[test]
fn short_status_line_does_not_overflow() {
    run_test(TestOptions::default().parallel(1), |h, _| async move {
        assert_eq!(h.get("http://example.com/short-status-line.php").await.status, StatusCode::OK);
    });
}

#[test]
fn custom_status_line_is_honored() {
    run_test(TestOptions::default().parallel(1), |h, _| async move {
        assert_eq!(h.get("http://example.com/custom-status-line.php").await.status, StatusCode::IM_A_TEAPOT);
    });
}

#[test]
fn reject_nul_byte_in_document_root() {
    let dir = std::env::temp_dir().join(format!("frankenphp-nul-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("avatar.gif"), "GIF89a<?php echo 'executed';").unwrap();

    run_test(TestOptions::default().parallel(1), {
        let dir = dir.clone();
        move |h, _| {
            let dir = dir.clone();
            async move {
                let mut req = TestRequest::get("http://example.com/index.php");
                req.options.document_root = Some(format!("{}/avatar.gif\0/public", dir.display()));
                let resp = h.send(req).await;
                assert_eq!(resp.status, StatusCode::BAD_REQUEST);
                assert!(!resp.body.contains("executed"));
            }
        }
    });

    let _ = std::fs::remove_dir_all(&dir);
}

/// A write after a normal fastcgi_finish_request() is not treated as an aborted connection.
#[test]
fn finish_request_does_not_abort_after_response() {
    run_test(TestOptions::default().parallel(1), |h, _| async move {
        let body = h.get("http://example.com/finish-request.php?i=1").await.body;
        assert_eq!(body, "This is output 1\n");
        eventually("the log line after finish_request", || common::logs().contains("reached after finish_request 1")).await;
    });
}

#[test]
fn flush_after_finished_connection() {
    for worker in [false, true] {
        let root = std::env::temp_dir().join(format!("frankenphp-flush-{}-{worker}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let resume = root.join("resume");
        let script = root.join("index.php");

        let mut body = r#"<?php
$handler = static function () {
    ignore_user_abort(false);
    echo "before finish";
    frankenphp_finish_request();
    $until = microtime(true) + 5;
    while (!file_exists(__DIR__."/resume")) {
        if (microtime(true) >= $until) {
            throw new RuntimeException("timed out waiting for the connection to close");
        }
        usleep(1000);
        clearstatcache();
    }
    flush();
    error_log("after flush: ".connection_status());
};
"#
        .to_owned();
        body.push_str(if worker {
            "while (frankenphp_handle_request($handler)) {}\n"
        } else {
            "$handler();\n"
        });
        std::fs::write(&script, body).unwrap();

        let server = Server::new(root.to_string_lossy().into_owned()).unwrap();
        let mut config = Config {
            num_threads: Some(2),
            ..Default::default()
        };
        if worker {
            config.workers.push(WorkerConfig::new(script.to_string_lossy().into_owned()).name("flush").num(1));
        }

        with_runtime(config, || async {
            let mut req = TestRequest::get("http://example.com/index.php");
            if worker {
                req.options.worker_name = Some("flush".into());
            }
            let resp = Handler::for_server(&server).send(req).await;
            assert_eq!(resp.body, "before finish");

            // The client is gone; post-response execution goes on normally.
            std::fs::write(&resume, "").unwrap();
            eventually("after flush: 0", || common::logs().contains("after flush: 0")).await;
        });

        let _ = std::fs::remove_dir_all(&root);
    }
}

/// Accepts the sockets opened by persistent-socket.php and counts how many PHP closed.
struct SocketCounter {
    port: u16,
    opened: Arc<AtomicI32>,
    closed: Arc<AtomicI32>,
}

impl SocketCounter {
    fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let opened = Arc::new(AtomicI32::new(0));
        let closed = Arc::new(AtomicI32::new(0));

        let (o, c) = (opened.clone(), closed.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                o.fetch_add(1, Ordering::SeqCst);
                let c = c.clone();
                std::thread::spawn(move || {
                    // Returns once PHP closes its end of the socket.
                    let _ = std::io::copy(&mut stream, &mut std::io::sink());
                    let mut buf = [0u8; 1];
                    let _ = stream.read(&mut buf);
                    c.fetch_add(1, Ordering::SeqCst);
                });
            }
        });

        Self { port, opened, closed }
    }

    fn url(&self) -> String {
        format!("http://example.com/persistent-socket.php?port={}", self.port)
    }

    async fn assert_counts(&self, opened: i32, closed: i32) {
        eventually(&format!("{opened} opened / {closed} closed sockets"), || {
            self.opened.load(Ordering::SeqCst) == opened && self.closed.load(Ordering::SeqCst) == closed
        })
        .await;
    }
}

/// A PHP thread destroys its persistent resources before it exits.
#[test]
fn persistent_resources_are_destroyed_on_reboot() {
    let sockets = Arc::new(SocketCounter::new());
    run_test(TestOptions::default().parallel(1).num_threads(1), move |h, _| {
        let sockets = sockets.clone();
        async move {
            assert_eq!(h.get(&sockets.url()).await.body, "ok");
            sockets.assert_counts(1, 0).await;

            assert!(tokio::task::spawn_blocking(frankenphp::restart_workers).await.unwrap());

            assert_eq!(h.get(&sockets.url()).await.body, "ok");
            sockets.assert_counts(2, 1).await;
        }
    });
}

#[test]
fn persistent_resources_are_destroyed_on_max_requests() {
    const MAX_REQUESTS: i32 = 2;
    const TOTAL_REQUESTS: i32 = 10;
    let sockets = Arc::new(SocketCounter::new());
    let opts = TestOptions::default()
        .parallel(1)
        .num_threads(1)
        .configure(|c| c.max_requests = MAX_REQUESTS as u64);

    run_test(opts, move |h, _| {
        let sockets = sockets.clone();
        async move {
            for _ in 0..TOTAL_REQUESTS {
                assert_eq!(h.get(&sockets.url()).await.body, "ok");
            }
            // Each thread reuses its socket until it restarts after max_requests.
            sockets
                .assert_counts(TOTAL_REQUESTS / MAX_REQUESTS, TOTAL_REQUESTS / MAX_REQUESTS)
                .await;
        }
    });
}

/// Regular threads restart after max_requests.
#[test]
fn module_max_requests() {
    let opts = TestOptions::default().num_threads(2).configure(|c| c.max_requests = 5);
    run_test(opts.parallel(1), |h, _| async move {
        for _ in 0..30 {
            let resp = h.get("http://example.com/index.php").await;
            assert_eq!(resp.status, StatusCode::OK);
            assert!(resp.body.contains("I am by birth a Genevese"));
        }
        let restarts = common::logs().matches("max requests reached, restarting thread").count();
        assert!(restarts >= 2, "restarts: {restarts}");
    });
}

/// max_requests in regular mode under concurrent load: every request succeeds.
#[test]
fn module_max_requests_concurrent() {
    let opts = TestOptions::default().num_threads(8).configure(|c| c.max_requests = 10);
    run_test(opts.parallel(200), |h, _| async move {
        let resp = h.get("http://example.com/index.php").await;
        assert_eq!(resp.status, StatusCode::OK);
        assert!(resp.body.contains("I am by birth a Genevese"));
    });
}

#[allow(dead_code)]
fn unused(_: Server) {
    let _ = testdata_server;
}
