//! Black-box ports of upstream `phpmainthread_test.go`,
//! `worker_internal_test.go`, `threadregular_test.go` and `hotreload_test.go`.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use common::{Handler, TestOptions, run_test, testdata, testdata_server, with_runtime, without_runtime};
use frankenphp::{Config, HotReload, MaxThreads, WorkerConfig};
use http::StatusCode;

/// A request queued while the runtime reloads is served by the next instance.
#[test]
fn queued_request_survives_reload() {
    let config = || Config {
        num_threads: Some(1),
        max_threads: MaxThreads::Count(1),
        max_wait_time: Some(Duration::from_secs(5)),
        ..Default::default()
    };

    without_runtime(|| {
        frankenphp::init(config()).unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let handler = Handler::for_server(&testdata_server());

        // Occupy the single PHP thread so the next request waits in the queue.
        let busy = rt.spawn({
            let handler = handler.clone();
            async move { handler.get("http://localhost/sleep.php?sleep=800").await }
        });
        std::thread::sleep(Duration::from_millis(100));
        let queued = rt.spawn({
            let handler = handler.clone();
            async move { handler.get("http://localhost/sleep.php?sleep=0").await }
        });
        std::thread::sleep(Duration::from_millis(100));

        // Reload while the request is queued.
        frankenphp::shutdown();
        frankenphp::init(config()).unwrap();

        let resp = rt
            .block_on(async { tokio::time::timeout(Duration::from_secs(15), queued).await })
            .expect("the queued request never completed after the reload")
            .unwrap();
        assert_eq!(resp.status, StatusCode::OK, "a queued request must not be rejected by a reload");
        let _ = rt.block_on(busy);
        frankenphp::shutdown();
    });
}

/// A restart requested while init or shutdown runs leaves their threads alone.
#[test]
fn restart_workers_while_starting_and_stopping() {
    without_runtime(|| {
        let done = Arc::new(AtomicBool::new(false));
        let restarter = {
            let done = done.clone();
            std::thread::spawn(move || {
                while !done.load(Ordering::SeqCst) {
                    frankenphp::restart_workers();
                }
            })
        };

        for _ in 0..5 {
            frankenphp::init(Config {
                num_threads: Some(4),
                workers: vec![WorkerConfig::new(testdata("worker-with-counter.php")).name("worker").num(2)],
                ..Default::default()
            })
            .unwrap();
            frankenphp::shutdown();
        }

        done.store(true, Ordering::SeqCst);
        restarter.join().unwrap();
    });
}

#[test]
fn restart_workers_reports_skipped_restarts() {
    let config = Config {
        num_threads: Some(2),
        workers: vec![WorkerConfig::new(testdata("worker-with-counter.php")).name("worker").num(1)],
        ..Default::default()
    };
    with_runtime(config, || async {
        assert!(tokio::task::spawn_blocking(frankenphp::restart_workers).await.unwrap());
    });
    // Not running anymore.
    assert!(!frankenphp::restart_workers());
}

/// The worker state is reset by a restart: the counter starts over.
#[test]
fn restart_workers_restarts_worker_scripts() {
    run_test(TestOptions::worker("worker-with-counter.php").nb_workers(1).parallel(1), |h, _| async move {
        assert_eq!(h.get("http://example.com/worker-with-counter.php").await.body, "requests:1");
        assert_eq!(h.get("http://example.com/worker-with-counter.php").await.body, "requests:2");
        assert!(tokio::task::spawn_blocking(frankenphp::restart_workers).await.unwrap());
        assert_eq!(h.get("http://example.com/worker-with-counter.php").await.body, "requests:1");
    });
}

/// A request whose client is gone before a thread takes it leaves the queue.
#[test]
fn cancelled_request_leaves_regular_queue() {
    let config = Config {
        num_threads: Some(1),
        ..Default::default()
    };
    with_runtime(config, || async {
        let handler = Handler::for_server(&testdata_server());
        let busy = tokio::spawn({
            let handler = handler.clone();
            async move { handler.get("http://example.com/sleep.php?sleep=300").await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Queued behind the busy thread, then abandoned.
        let _ = tokio::time::timeout(Duration::from_millis(20), handler.get("http://example.com/index.php")).await;

        assert_eq!(busy.await.unwrap().status, StatusCode::OK);
        let resp = handler.get("http://example.com/index.php?i=1").await;
        assert!(resp.body.contains("I am by birth a Genevese (1)"), "{}", resp.body);
    });
}

/// Requests sent concurrently while every thread is busy are all served.
#[test]
fn queued_requests_are_handed_over() {
    let config = Config {
        num_threads: Some(1),
        ..Default::default()
    };
    with_runtime(config, || async {
        let handler = Handler::for_server(&testdata_server());
        let requests: Vec<_> = (0..5)
            .map(|i| {
                let handler = handler.clone();
                tokio::spawn(async move { handler.get(&format!("http://example.com/index.php?i={i}")).await })
            })
            .collect();
        for (i, request) in requests.into_iter().enumerate() {
            let body = tokio::time::timeout(Duration::from_secs(5), request).await.unwrap().unwrap().body;
            assert_eq!(body, format!("I am by birth a Genevese ({i})"));
        }
    });
}

/// max_wait_time rejects requests waiting too long for a thread with 503.
#[test]
fn max_wait_time_rejects_with_503() {
    let config = Config {
        num_threads: Some(1),
        max_wait_time: Some(Duration::from_millis(100)),
        ..Default::default()
    };
    with_runtime(config, || async {
        let handler = Handler::for_server(&testdata_server());
        let busy = tokio::spawn({
            let handler = handler.clone();
            async move { handler.get("http://example.com/sleep.php?sleep=1000").await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;

        let start = Instant::now();
        let resp = handler.get("http://example.com/index.php").await;
        assert_eq!(resp.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(resp.body, "maximum request handling time exceeded");
        assert!(start.elapsed() < Duration::from_millis(900));
        assert_eq!(busy.await.unwrap().status, StatusCode::OK);
    });
}

/// Hot reload forces opcache.revalidate_freq=0 unless php.ini sets it.
#[test]
fn hot_reload_opcache_revalidate_freq() {
    let hot_reload = || HotReload {
        patterns: Vec::new(),
        on_change: Arc::new(|_| {}),
    };

    let config = Config {
        hot_reload: vec![hot_reload()],
        ..Default::default()
    };
    with_runtime(config, || async {
        let body = Handler::for_server(&testdata_server())
            .get("http://example.com/ini.php?key=opcache.revalidate_freq")
            .await
            .body;
        assert_eq!(body, "opcache.revalidate_freq:0");
    });

    let config = Config {
        hot_reload: vec![hot_reload()],
        php_ini: [("opcache.revalidate_freq".to_owned(), "5".to_owned())].into(),
        ..Default::default()
    };
    with_runtime(config, || async {
        let body = Handler::for_server(&testdata_server())
            .get("http://example.com/ini.php?key=opcache.revalidate_freq")
            .await
            .body;
        assert_eq!(body, "opcache.revalidate_freq:5");
    });
}

/// A worker stuck in a blocking call does not block a restart (force-kill).
/// macOS has no realtime signals to interrupt sleep(), like upstream skips.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
#[test]
fn restart_workers_force_kills_stuck_thread() {
    let marker = std::env::temp_dir().join(format!("frankenphp-sleep-{}", std::process::id()));
    let _ = std::fs::remove_file(&marker);

    let config = Config {
        num_threads: Some(2),
        workers: vec![WorkerConfig::new(testdata("worker-sleep.php")).name("sleep-worker").num(1)],
        ..Default::default()
    };
    with_runtime(config, || async {
        let handler = Handler::for_server(&testdata_server());
        let served = tokio::spawn({
            let marker = marker.clone();
            async move {
                handler
                    .send(
                        common::TestRequest::get("http://example.com/worker-sleep.php")
                            .header("Sleep-Marker", &marker.to_string_lossy()),
                    )
                    .await
            }
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        while !marker.exists() {
            assert!(Instant::now() < deadline, "worker never entered sleep()");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let start = Instant::now();
        tokio::task::spawn_blocking(frankenphp::restart_workers).await.unwrap();
        // Grace period (6s) plus slack.
        assert!(start.elapsed() < Duration::from_secs(10), "restart must force-kill the stuck thread");

        let resp = tokio::time::timeout(Duration::from_secs(2), served).await.unwrap().unwrap();
        assert!(!resp.body.contains("should not reach"));
    });
    let _ = std::fs::remove_file(&marker);
}

/// max_execution_time stops a runaway script and the thread serves the next
/// request. Timeouts need ZEND_MAX_EXECUTION_TIMERS (Linux, FreeBSD).
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
#[test]
fn max_execution_time_stops_runaway_script() {
    let opts = TestOptions::default().parallel(1).num_threads(1).php_ini("display_errors", "1");
    run_test(opts, |h, _| async move {
        let start = Instant::now();
        let body = h.get("http://example.com/timeout.php?i=1").await.body;
        assert!(start.elapsed() < Duration::from_secs(5), "the time limit must stop the script");
        assert!(body.contains("request: 1"), "{body}");
        assert!(body.contains("Maximum execution time of 1 second exceeded"), "{body}");

        let body = h.get("http://example.com/index.php?i=2").await.body;
        assert_eq!(body, "I am by birth a Genevese (2)");
    });
}
