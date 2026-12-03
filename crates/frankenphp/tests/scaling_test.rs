//! Black-box port of upstream `scaling_test.go`: threads are added under load
//! up to max_threads and deactivated once idle for longer than max_idle_time.

mod common;

use std::time::{Duration, Instant};

use common::{Handler, testdata, testdata_server, with_runtime};
use frankenphp::{Config, MaxThreads, WorkerConfig};

fn active_threads() -> usize {
    frankenphp::debug_state()
        .thread_debug_states
        .iter()
        .filter(|t| t.state == "ready")
        .count()
}

fn inactive_threads() -> usize {
    frankenphp::debug_state()
        .thread_debug_states
        .iter()
        .filter(|t| t.state == "inactive")
        .count()
}

async fn wait_until(what: &str, timeout: Duration, check: impl Fn() -> bool) {
    let deadline = Instant::now() + timeout;
    while !check() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}: {:?}", frankenphp::debug_state());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[test]
fn scale_a_regular_thread_up_and_down() {
    let config = Config {
        num_threads: Some(1),
        max_threads: MaxThreads::Count(2),
        max_idle_time: Some(Duration::from_millis(100)),
        ..Default::default()
    };

    with_runtime(config, || async {
        assert_eq!(active_threads(), 1);
        let handler = Handler::for_server(&testdata_server());

        // Two slow concurrent requests: the second one stalls and triggers upscaling.
        let requests: Vec<_> = (0..4)
            .map(|_| {
                let handler = handler.clone();
                tokio::spawn(async move { handler.get("http://example.com/sleep.php?sleep=500").await })
            })
            .collect();

        wait_until("a second regular thread", Duration::from_secs(5), || active_threads() == 2).await;
        for request in requests {
            assert_eq!(request.await.unwrap().status, http::StatusCode::OK);
        }

        // Idle for longer than max_idle_time: the autoscaled thread is deactivated.
        wait_until("the autoscaled thread to be deactivated", Duration::from_secs(12), || {
            inactive_threads() == 1 && active_threads() == 1
        })
        .await;
    });
}

#[test]
fn scale_a_worker_thread_up_and_down() {
    let config = Config {
        num_threads: Some(1),
        max_threads: MaxThreads::Count(3),
        max_idle_time: Some(Duration::from_millis(100)),
        workers: vec![WorkerConfig::new(testdata("sleep.php")).name("worker1").num(1).max_consecutive_failures(0)],
        ..Default::default()
    };

    with_runtime(config, || async {
        let handler = Handler::for_server(&testdata_server());
        let before = active_threads();

        let requests: Vec<_> = (0..4)
            .map(|_| {
                let handler = handler.clone();
                tokio::spawn(async move { handler.get("http://example.com/sleep.php?sleep=500").await })
            })
            .collect();

        wait_until("an autoscaled worker thread", Duration::from_secs(5), || active_threads() > before).await;
        for request in requests {
            assert_eq!(request.await.unwrap().status, http::StatusCode::OK);
        }

        wait_until("the autoscaled worker thread to be deactivated", Duration::from_secs(12), || {
            inactive_threads() == 1
        })
        .await;
    });
}

#[test]
fn max_idle_time_prevents_early_deactivation() {
    let config = Config {
        num_threads: Some(1),
        max_threads: MaxThreads::Count(2),
        max_idle_time: Some(Duration::from_secs(3600)),
        ..Default::default()
    };

    with_runtime(config, || async {
        let handler = Handler::for_server(&testdata_server());
        let requests: Vec<_> = (0..4)
            .map(|_| {
                let handler = handler.clone();
                tokio::spawn(async move { handler.get("http://example.com/sleep.php?sleep=500").await })
            })
            .collect();
        wait_until("a second regular thread", Duration::from_secs(5), || active_threads() == 2).await;
        for request in requests {
            request.await.unwrap();
        }

        // One downscale check (every 5s) later, the thread is still active.
        tokio::time::sleep(Duration::from_secs(6)).await;
        assert_eq!(active_threads(), 2, "the thread should still be active with a 1h max idle time");
    });
}
