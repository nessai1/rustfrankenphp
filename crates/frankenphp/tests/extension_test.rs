//! Port of upstream `workerextension_test.go` (black-box parts).

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use common::{testdata, with_runtime};
use frankenphp::{ArrayKey, Config, PhpValue, WorkerConfig};
use http_body_util::BodyExt;

fn config(workers: Vec<WorkerConfig>) -> Config {
    Config {
        workers,
        ..Default::default()
    }
}

#[test]
fn workers_extension() {
    let ready = Arc::new(AtomicUsize::new(0));
    let thread_shutdowns = Arc::new(AtomicUsize::new(0));
    let server_starts = Arc::new(AtomicUsize::new(0));
    let server_shutdowns = Arc::new(AtomicUsize::new(0));

    let (worker, handle) = WorkerConfig::extension("extensionWorkers", testdata("worker.php"), 1);
    let worker = {
        let (r, ts, ss, sd) = (ready.clone(), thread_shutdowns.clone(), server_starts.clone(), server_shutdowns.clone());
        worker
            .on_thread_ready(move |_| {
                r.fetch_add(1, Ordering::SeqCst);
            })
            .on_thread_shutdown(move |_| {
                ts.fetch_add(1, Ordering::SeqCst);
            })
            .on_server_startup(move || {
                ss.fetch_add(1, Ordering::SeqCst);
            })
            .on_server_shutdown(move || {
                sd.fetch_add(1, Ordering::SeqCst);
            })
    };

    with_runtime(config(vec![worker]), || async {
        assert_eq!(ready.load(Ordering::SeqCst), 1, "the worker thread should have called on_thread_ready");
        assert_eq!(server_starts.load(Ordering::SeqCst), 1, "the server start hook should have been called");
        assert_eq!(handle.num_threads(), 1);

        let request = http::Request::get("https://example.com/test/?foo=bar")
            .header("X-Test-Header", "test-value")
            .body(http_body_util::Empty::<bytes::Bytes>::new())
            .unwrap();
        let response = handle.send_request(request, Default::default()).await.unwrap();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let body = String::from_utf8_lossy(&body);
        assert!(body.contains("Requests handled: 0"), "{body}");
    });

    assert_eq!(server_shutdowns.load(Ordering::SeqCst), 1, "the server shutdown hook should have been called");
    assert_eq!(thread_shutdowns.load(Ordering::SeqCst), 1, "the thread shutdown hook should have been called");
}

#[test]
fn send_message() {
    let (worker, handle) = WorkerConfig::extension("extensionWorkers", testdata("message-worker.php"), 1);
    with_runtime(config(vec![worker]), || async {
        let ret = handle.send_message("Hello Workers".into()).await.unwrap();
        assert_eq!(ret, Some(PhpValue::from("received message: Hello Workers")));

        let ret = handle.send_message(PhpValue::Null).await.unwrap();
        assert_eq!(ret, Some(PhpValue::from("received message: ")), "a null value is passed to the closure");
    });
}

/// An extension worker without a name is still the one send_request() dispatches to.
#[test]
fn send_request_without_name() {
    let (worker, handle) = WorkerConfig::extension("", testdata("worker.php"), 1);
    let mut worker = worker;
    worker.name = None;
    with_runtime(config(vec![worker]), || async {
        let request = http::Request::get("http://example.com/index.php")
            .body(http_body_util::Empty::<bytes::Bytes>::new())
            .unwrap();
        let response = handle.send_request(request, Default::default()).await.unwrap();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert!(String::from_utf8_lossy(&body).contains("Requests handled: 0"));
    });
}

/// send_message() after shutdown reports the stopped runtime instead of waiting for a thread.
#[test]
fn send_message_after_shutdown() {
    let (worker, handle) = WorkerConfig::extension("extensionWorkers", testdata("message-worker.php"), 1);
    with_runtime(config(vec![worker]), || async {});

    let result = tokio::runtime::Runtime::new().unwrap().block_on(async {
        tokio::time::timeout(std::time::Duration::from_secs(2), handle.send_message("Hello Workers".into())).await
    });
    assert!(matches!(result, Ok(Err(frankenphp::Error::NotRunning))), "{result:?}");
}

#[test]
fn send_message_converts_arrays() {
    let (worker, handle) = WorkerConfig::extension("extensionWorkers", testdata("message-export-worker.php"), 1);
    let config = Config {
        num_threads: Some(1),
        max_threads: frankenphp::MaxThreads::Count(3),
        ..config(vec![worker])
    };
    with_runtime(config, || async {
        let message = PhpValue::Array(vec![
            (
                ArrayKey::from("list"),
                PhpValue::list([PhpValue::from("a"), PhpValue::Int(1), PhpValue::Null]),
            ),
            (ArrayKey::from("float"), PhpValue::Float(1.5)),
            (ArrayKey::from("bool"), PhpValue::Bool(true)),
        ]);
        let ret = handle.send_message(message).await.unwrap();
        assert_eq!(
            ret,
            Some(PhpValue::from(
                "array (\n  'list' => \n  array (\n    0 => 'a',\n    1 => 1,\n    2 => NULL,\n  ),\n  'float' => 1.5,\n  'bool' => true,\n)"
            ))
        );
    });
}

#[test]
fn error_if_two_workers_have_same_name() {
    let (w1, _) = WorkerConfig::extension("duplicateWorker", testdata("worker.php"), 1);
    let (w2, _) = WorkerConfig::extension("duplicateWorker", testdata("index.php"), 1);
    assert!(common::try_init(config(vec![w1, w2])).is_err());
}

#[test]
fn send_message_on_server_shutdown() {
    let result = Arc::new(parking_lot::Mutex::new(None));
    let handle_slot: Arc<parking_lot::Mutex<Option<Arc<frankenphp::WorkersHandle>>>> = Arc::default();

    let (worker, handle) = WorkerConfig::extension("extensionWorkers", testdata("message-worker.php"), 1);
    *handle_slot.lock() = Some(handle);
    let worker = {
        let result = result.clone();
        let handle_slot = handle_slot.clone();
        worker.on_server_shutdown(move || {
            let handle = handle_slot.lock().clone().unwrap();
            let ret = std::thread::spawn(move || {
                tokio::runtime::Runtime::new()
                    .unwrap()
                    .block_on(handle.send_message("Bye Workers".into()))
            })
            .join()
            .unwrap();
            *result.lock() = Some(ret);
        })
    };

    with_runtime(config(vec![worker]), || async {});

    let ret = result.lock().take().expect("the hook ran");
    assert_eq!(ret.unwrap(), Some(PhpValue::from("received message: Bye Workers")));
}

#[test]
fn extension_not_started() {
    let (_worker, handle) = WorkerConfig::extension("extensionWorkers", testdata("message-worker.php"), 1);
    with_runtime(Config::default(), || async {
        let request = http::Request::get("https://example.com/testdata/hello.php")
            .body(http_body_util::Empty::<bytes::Bytes>::new())
            .unwrap();
        assert!(matches!(
            handle.send_request(request, Default::default()).await,
            Err(frankenphp::Error::NotRunning)
        ));
        assert!(matches!(
            handle.send_message("Hello Workers".into()).await,
            Err(frankenphp::Error::NotRunning)
        ));
    });
}

/// A reload that does not start the worker again.
#[test]
fn extension_not_started_after_reload() {
    let (worker, handle) = WorkerConfig::extension("extensionWorkers", testdata("message-worker.php"), 1);
    with_runtime(config(vec![worker]), || async {});
    with_runtime(Config::default(), || async {
        assert!(matches!(
            handle.send_message("Hello Workers".into()).await,
            Err(frankenphp::Error::NotRunning)
        ));
    });
}

#[test]
fn send_message_during_reload() {
    let (worker, handle) = WorkerConfig::extension("extensionWorkers", testdata("message-worker.php"), 1);
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));

    let sender = {
        let handle = handle.clone();
        let stop = stop.clone();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Runtime::new().unwrap();
            while !stop.load(Ordering::SeqCst) {
                let _ = rt.block_on(async {
                    tokio::time::timeout(std::time::Duration::from_millis(10), handle.send_message("Hello Workers".into()))
                        .await
                });
            }
        })
    };

    for _ in 0..10 {
        with_runtime(config(vec![worker.clone()]), || async {});
    }

    stop.store(true, Ordering::SeqCst);
    sender.join().unwrap();
}
