//! Port of upstream `worker_test.go`.

mod common;

use std::collections::HashMap;
use std::sync::Arc;

use common::{TestOptions, TestRequest, logs, run_test, testdata, try_init};
use frankenphp::{Config, WorkerConfig};
use http::StatusCode;
use http_body_util::BodyExt;
use parking_lot::Mutex;

#[test]
fn worker() {
    run_test(
        TestOptions::worker("worker.php").nb_workers(1).parallel(1),
        |h, i| async move {
            let req = TestRequest::post("http://example.com/worker.php?foo=bar", "baz=bat")
                .header("Content-Type", "application/x-www-form-urlencoded");
            let body = h.send(req).await.body;
            assert!(
                body.contains(&format!("Requests handled: {}", i * 2)),
                "{body}"
            );

            let req = TestRequest::post("http://example.com/worker.php?foo2=bar2", "baz2=bat2")
                .header("Content-Type", "application/x-www-form-urlencoded");
            let body = h.send(req).await.body;
            assert!(
                body.contains(&format!("Requests handled: {}", i * 2 + 1)),
                "{body}"
            );
        },
    );
}

#[test]
fn worker_survives_request_parse_errors() {
    let options = TestOptions::worker("request-parse-errors.php")
        .nb_workers(1)
        .parallel(1)
        .php_ini("max_input_vars", "10")
        .php_ini("post_max_size", "1K")
        .php_ini("display_errors", "0");

    run_test(options, |h, _| async move {
        // max_input_vars exceeded while the worker script has a throwing error
        // handler installed (https://github.com/php/frankenphp/issues/2631)
        let params: Vec<String> = (0..20).map(|i| format!("p{i}={i}")).collect();
        let resp = h
            .get(&format!(
                "http://example.com/request-parse-errors.php?{}",
                params.join("&")
            ))
            .await;
        assert_eq!(resp.status, StatusCode::BAD_REQUEST);
        assert!(resp.body.contains("requests:1"), "{}", resp.body);
        assert!(resp.body.contains("Input variables exceeded"));

        // post_max_size exceeded: the same worker survived the previous parse failure.
        let req = TestRequest::post(
            "http://example.com/request-parse-errors.php",
            "a=1&".repeat(600),
        )
        .header("Content-Type", "application/x-www-form-urlencoded");
        let resp = h.send(req).await;
        assert_eq!(resp.status, StatusCode::BAD_REQUEST);
        assert!(resp.body.contains("requests:2"), "{}", resp.body);
        assert!(resp.body.contains("exceeds the limit"));

        // Clean request: the script cleared the previous error itself.
        let resp = h.get("http://example.com/request-parse-errors.php").await;
        assert_eq!(resp.status, StatusCode::OK);
        assert!(resp.body.contains("requests:3"), "{}", resp.body);
    });
}

#[test]
fn error_handler_persists_across_requests() {
    run_test(
        TestOptions::worker("error-handler.php")
            .nb_workers(1)
            .parallel(1),
        |h, _| async move {
            for i in 0..5 {
                let resp = h.get("http://example.com/error-handler.php").await;
                assert_eq!(resp.status, StatusCode::OK);
                assert!(resp.body.contains("handler is defined"), "{}", resp.body);
                assert!(resp.body.contains(&format!("requests:{}", i + 1)));
            }
        },
    );
}

#[test]
fn worker_die() {
    run_test(
        TestOptions::worker("die.php").nb_workers(1).parallel(10),
        |h, _| async move {
            h.get("http://example.com/die.php").await;
        },
    );
}

#[test]
fn non_worker_mode_always_works() {
    run_test(TestOptions::worker("phpinfo.php"), |h, _| async move {
        let resp = h.get("http://example.com/index.php").await;
        assert!(resp.body.contains("I am by birth a Genevese"));
    });
}

#[test]
fn cannot_call_handle_request_in_non_worker_mode() {
    let options = TestOptions::default()
        .php_ini("display_errors", "1")
        .php_ini("html_errors", "1");
    run_test(options, |h, _| async move {
        let resp = h.get("http://example.com/non-worker.php").await;
        assert!(
			resp.body.contains(
				"<b>Fatal error</b>:  Uncaught RuntimeException: frankenphp_handle_request() called while not in worker mode"
			),
			"{}",
			resp.body
		);
    });
}

#[test]
fn worker_env() {
    let options = TestOptions::worker("worker-env.php")
        .nb_workers(1)
        .worker_env("FOO", "bar")
        .parallel(10);
    run_test(options, |h, i| async move {
        let resp = h
            .get(&format!("http://example.com/worker-env.php?i={i}"))
            .await;
        assert_eq!(resp.body, format!("bar{i}"));
    });
}

/// A client that disconnects before its request reaches a worker thread must not crash the process.
#[test]
fn worker_canceled_request_with_uncommon_header() {
    run_test(
        TestOptions::worker("worker.php").nb_workers(1).parallel(5),
        |h, i| async move {
            let req = TestRequest::get("http://example.com/worker.php")
                .header(&format!("X-Uncached-{i}"), "1");
            // The client is gone before the request can be dispatched.
            let _ = tokio::time::timeout(std::time::Duration::ZERO, h.send(req)).await;
        },
    );
}

/// https://github.com/php/frankenphp/issues/2697
#[test]
fn worker_boot_has_request_uri() {
    run_test(
        TestOptions::worker("worker-boot-request-uri.php")
            .nb_workers(1)
            .parallel(1),
        |h, _| async move {
            let resp = h
                .get("http://example.com/worker-boot-request-uri.php")
                .await;
            assert_eq!(resp.body, "worker-boot-request-uri.php");
        },
    );
}

#[test]
fn worker_get_opt() {
    let options = TestOptions::worker("worker-getopt.php").worker_env("FOO", "bar");
    run_test(options, |h, i| async move {
        let req = TestRequest::get(&format!("http://example.com/worker-getopt.php?i={i}"))
            .header("Request", &i.to_string());
        let body = h.send(req).await.body;
        assert!(body.contains(&format!("[HTTP_REQUEST] => {i}")), "{body}");
        assert!(body.contains(&format!("[REQUEST_URI] => /worker-getopt.php?i={i}")));
    });

    let logs = logs();
    assert!(
        !logs
            .lines()
            .any(|l| l.contains("exit_status=") && !l.contains("exit_status=0")),
        "{logs}"
    );
}

/// Ending the worker loop right after a non-form POST must not free its Content-Type twice.
#[test]
fn worker_script_ends_after_non_form_post() {
    let options = TestOptions::worker("worker-restart.php")
        .nb_workers(1)
        .parallel(1)
        .worker_env("EVERY", "1");
    run_test(options, |h, i| async move {
        let req = TestRequest::post(
            &format!("http://example.com/worker-restart.php?i={i}"),
            "{}",
        )
        .header("Content-Type", "application/json");
        assert_eq!(h.send(req).await.body, format!("Counter ({i})"));
    });
}

#[test]
fn worker_crash_is_logged_above_debug_level() {
    run_test(
        TestOptions::worker("crashing-worker.php")
            .nb_workers(1)
            .parallel(4),
        |h, _| async move {
            h.get("http://example.com/crashing-worker.php").await;
        },
    );

    let logs = logs();
    assert!(
        logs.lines().any(|l| l
            .starts_with("level=WARN msg=\"unexpected termination, restarting\"")
            && l.contains("worker=")
            && l.contains("thread=")
            && l.contains("exit_status=1")),
        "{logs}"
    );
}

/// Request bodies must be released between requests without freeing temp streams the application still holds.
#[test]
fn worker_temporary_streams() {
    run_test(
        TestOptions::worker("worker-temp-streams.php")
            .nb_workers(1)
            .parallel(1),
        |h, _| async move {
            let mut first = String::new();
            for i in 0..5 {
                let req = TestRequest::post("http://example.com/worker-temp-streams.php", "body")
                    .header("Content-Type", "text/plain");
                let body = h.send(req).await.body;
                assert!(body.starts_with("hello "), "{body}");
                if i == 0 {
                    first = body.clone();
                }
                assert_eq!(body, first, "streams leaked across requests");
            }
        },
    );
}

/// A php://input handle kept across requests must keep reading the body it was opened on.
#[test]
fn worker_kept_input_stream() {
    run_test(
        TestOptions::worker("worker-input-stream.php")
            .nb_workers(1)
            .parallel(1),
        |h, _| async move {
            for i in 0..3 {
                let req = TestRequest::post(
                    "http://example.com/worker-input-stream.php",
                    format!("body{i}"),
                )
                .header("Content-Type", "text/plain");
                assert_eq!(h.send(req).await.body, "body0");
            }
        },
    );
}

/// A request body closed by the application must not be released a second time.
#[test]
fn worker_closed_request_body() {
    run_test(
        TestOptions::worker("worker-input-stream.php")
            .nb_workers(1)
            .parallel(1),
        |h, i| async move {
            let req = TestRequest::post(
                "http://example.com/worker-input-stream.php?close=1",
                format!("body{i}"),
            )
            .header("Content-Type", "text/plain");
            assert_eq!(h.send(req).await.body, format!("body{i}"));
        },
    );
}

#[test]
fn worker_has_os_environment_variable_in_server() {
    run_test(
        TestOptions::worker("worker.php").nb_workers(1).parallel(1),
        |h, _| async move {
            let body = h.get("http://example.com/worker.php").await.body;
            assert!(body.contains("CUSTOM_OS_ENV_VARIABLE"), "{body}");
            assert!(body.contains("custom_env_variable_value"));
        },
    );
}

#[test]
fn keep_running_on_connection_abort() {
    run_test(
        TestOptions::worker("worker-with-counter.php")
            .nb_workers(1)
            .parallel(1),
        |h, _| async move {
            // The client disconnects as soon as the worker writes.
            let response = h
                .send_streaming(TestRequest::get(
                    "http://example.com/worker-with-counter.php",
                ))
                .await;
            let mut body = response.into_body();
            let first = body.frame().await.expect("a frame").expect("data");
            assert_eq!(first.into_data().unwrap(), "requests:1");
            drop(body);

            let resp = h.get("http://example.com/worker-with-counter.php").await;
            assert_eq!(
                resp.body, "requests:2",
                "should not have stopped execution after the first request was aborted"
            );
        },
    );
}

/// Per-request env must not leak into later requests on the same worker thread, even after putenv().
#[test]
fn worker_request_env_does_not_leak() {
    let options = TestOptions::worker("worker-request-env.php")
        .nb_workers(1)
        .parallel(1)
        .worker_env("FOO", "bar")
        .php_ini("variables_order", "EGPCS");

    run_test(options, |h, _| async move {
        let serve = |query: &str, env: &[(&str, &str)]| {
            let mut req = TestRequest::get(&format!(
                "http://example.com/worker-request-env.php?{query}"
            ));
            for (k, v) in env {
                req = req.env(k, v);
            }
            let h = h.clone();
            async move {
                serde_json::from_str::<serde_json::Value>(&h.send(req).await.body).expect("JSON")
            }
        };

        let json = |s: &str| serde_json::from_str::<serde_json::Value>(s).unwrap();

        assert_eq!(
            serve("", &[("SECRET", "a"), ("OTHER", "a")]).await,
            json(
                r#"{"server":"a","secret":"a","other":"a","worker":"bar","put":false,"all":true,"env":false}"#
            )
        );
        assert_eq!(
            serve("", &[("OTHER", "b")]).await,
            json(
                r#"{"server":false,"secret":false,"other":"b","worker":"bar","put":false,"all":false,"env":false}"#
            )
        );
        assert_eq!(
            serve("", &[]).await,
            json(
                r#"{"server":false,"secret":false,"other":false,"worker":"bar","put":false,"all":false,"env":false}"#
            )
        );
        assert_eq!(
            serve("put=1", &[("SECRET", "c"), ("OTHER", "c")]).await,
            json(
                r#"{"server":"c","secret":"c","other":"c","worker":"bar","put":"1","all":true,"env":false}"#
            )
        );
        assert_eq!(
            serve("", &[("OTHER", "d")]).await,
            json(
                r#"{"server":false,"secret":false,"other":"d","worker":"bar","put":"1","all":false,"env":false}"#
            )
        );
    });
}

fn count_instances(bodies: &[String]) -> HashMap<String, usize> {
    let mut instances = HashMap::new();
    for body in bodies {
        let parts: Vec<_> = body.split(',').collect();
        if parts.len() == 2 {
            *instances
                .entry(parts[0].trim_start_matches("instance:").to_owned())
                .or_insert(0) += 1;
        }
    }
    instances
}

/// A worker restarts after reaching max_requests.
#[test]
fn worker_max_requests() {
    const MAX_REQUESTS: usize = 5;
    const TOTAL_REQUESTS: usize = 20;

    let options = TestOptions::worker("worker-counter-persistent.php")
        .nb_workers(1)
        .parallel(1)
        .num_threads(2)
        .configure(|c| c.max_requests = MAX_REQUESTS as u64);

    run_test(options, |h, _| async move {
        let mut bodies = Vec::new();
        for _ in 0..TOTAL_REQUESTS {
            let resp = h
                .get("http://example.com/worker-counter-persistent.php")
                .await;
            assert_eq!(resp.status, StatusCode::OK);
            bodies.push(resp.body);
        }

        let instances = count_instances(&bodies);
        assert!(
            instances.len() >= TOTAL_REQUESTS / MAX_REQUESTS,
            "{instances:?}"
        );
        for (id, count) in &instances {
            assert!(
                *count <= MAX_REQUESTS,
                "instance {id} handled {count} requests"
            );
        }
    });

    let restarts = logs().matches("max requests reached, restarting").count();
    assert!(restarts >= 2, "restarts: {restarts}");
}

/// max_requests works under concurrent load.
#[test]
fn worker_max_requests_high_concurrency() {
    const MAX_REQUESTS: usize = 10;
    const TOTAL_REQUESTS: usize = 200;

    let options = TestOptions::worker("worker-counter-persistent.php")
        .nb_workers(4)
        .parallel(1)
        .num_threads(5)
        .configure(|c| c.max_requests = MAX_REQUESTS as u64);

    run_test(options, |h, _| async move {
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let tasks: Vec<_> = (0..TOTAL_REQUESTS)
            .map(|_| {
                let h = h.clone();
                let bodies = bodies.clone();
                tokio::spawn(async move {
                    let resp = h
                        .get("http://example.com/worker-counter-persistent.php")
                        .await;
                    assert_eq!(resp.status, StatusCode::OK);
                    bodies.lock().push(resp.body);
                })
            })
            .collect();
        for task in tasks {
            task.await.unwrap();
        }

        let instances = count_instances(&bodies.lock());
        assert!(
            instances.len() > 4,
            "workers should have restarted multiple times: {instances:?}"
        );
        for (id, count) in &instances {
            assert!(
                *count <= MAX_REQUESTS,
                "instance {id} handled {count} requests"
            );
        }
    });
}

/// Port of TestFailingWorker: a worker failing at boot makes init fail.
#[test]
fn failing_worker() {
    let config = Config {
        workers: vec![
            WorkerConfig::new(testdata("failing-worker.php"))
                .num(1)
                .max_consecutive_failures(1),
        ],
        ..Default::default()
    };

    let err = try_init(config).expect_err("init must fail").to_string();
    assert!(err.contains("too many consecutive failures"), "{err}");
}
