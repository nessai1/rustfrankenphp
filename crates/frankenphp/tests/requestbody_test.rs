//! Port of upstream `requestbodylimit_test.go` and the core part of
//! `requestbodytimeout_test.go`. Transport-level timeout tests (raw TCP,
//! h2c) belong to the HTTP server crate.

mod common;

use std::time::{Duration, Instant};

use bytes::Bytes;
use common::{Handler, TestOptions, TestRequest, run_test};
use http::StatusCode;

const LIMIT: u64 = 1024;

fn body_request(method: &str, target: &str, content_type: &str, size: usize, chunked: bool) -> TestRequest {
    let (body, content_type) = match content_type {
        "multipart/form-data" => {
            let boundary = "limitboundary";
            let body = format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"file.txt\"\r\nContent-Type: application/octet-stream\r\n\r\n{}\r\n--{boundary}--\r\n",
                "x".repeat(size)
            );
            (body, format!("multipart/form-data; boundary={boundary}"))
        }
        "application/x-www-form-urlencoded" => (format!("foo={}", "x".repeat(size - 4)), content_type.to_owned()),
        _ => ("x".repeat(size), content_type.to_owned()),
    };

    let mut req = TestRequest::new(method, target).body(body);
    if !content_type.is_empty() {
        req = req.header("Content-Type", &content_type);
    }
    req.chunked = chunked;
    req.options.max_body_size = Some(LIMIT);
    req
}

/// Returns once the only PHP thread is done with the previous script: a 413 is sent before.
async fn wait_for_thread(h: &Handler) {
    h.get("http://example.com/read-input.php").await;
}

/// The script must not run on a truncated body, whoever reads it.
#[test]
fn request_body_too_large() {
    run_test(TestOptions::default().parallel(1).num_threads(1), |h, _| async move {
        let dir = std::env::temp_dir().join(format!("frankenphp-body-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let cases = [
            ("POST", "application/x-www-form-urlencoded", true),
            ("POST", "multipart/form-data", true),
            ("POST", "text/csv", true),
            ("POST", "", false),
            ("PUT", "application/json", false),
            ("PUT", "application/x-www-form-urlencoded", false),
        ];

        let mut n = 0;
        for (method, content_type, read_at_startup) in cases {
            for size in [512usize, 4096] {
                for chunked in [false, true] {
                    n += 1;
                    let name = format!("{method} {content_type:?} {size} chunked={chunked}");
                    let marker = dir.join(format!("marker{n}"));
                    let marker_str = marker.to_string_lossy().into_owned();
                    let caught = format!("{marker_str}-caught");

                    let req = body_request(
                        method,
                        &format!("http://example.com/read-input-then-touch.php?marker={marker_str}"),
                        content_type,
                        size,
                        chunked,
                    );
                    let resp = h.send(req).await;

                    if size as u64 <= LIMIT {
                        assert_eq!(resp.status, StatusCode::OK, "{name}");
                        assert!(marker.exists(), "{name}");
                        continue;
                    }

                    assert_eq!(resp.status, StatusCode::PAYLOAD_TOO_LARGE, "{name}");
                    wait_for_thread(&h).await;
                    assert!(!marker.exists(), "{name}");
                    if read_at_startup {
                        assert!(!std::path::Path::new(&caught).exists(), "{name}");
                    } else {
                        assert!(std::path::Path::new(&caught).exists(), "{name}");
                    }
                }
            }
        }

        let _ = std::fs::remove_dir_all(&dir);
    });
}

#[test]
fn worker_request_body_too_large() {
    run_test(TestOptions::worker("worker-read-input.php").nb_workers(1).parallel(1), |h, _| async move {
        let cases = [
            ("POST", "", "", 512, StatusCode::OK, "count=1 finally=0 read=512"),
            // Rejected before the callback runs.
            ("POST", "", "application/x-www-form-urlencoded", 4096, StatusCode::PAYLOAD_TOO_LARGE, ""),
            // The callback throws while reading it.
            ("PUT", "", "", 4096, StatusCode::PAYLOAD_TOO_LARGE, ""),
            // Not read by the callback.
            ("PUT", "?ignore-body", "", 4096, StatusCode::OK, "count=3 finally=2 read=0"),
            // The worker was not restarted.
            ("POST", "", "", 512, StatusCode::OK, "count=4 finally=3 read=512"),
        ];

        for (method, query, content_type, size, status, expected) in cases {
            let req = body_request(
                method,
                &format!("http://example.com/worker-read-input.php{query}"),
                content_type,
                size,
                false,
            );
            let resp = h.send(req).await;
            assert_eq!(resp.status, status, "{method}{query} {size}");
            if expected.is_empty() {
                assert!(!resp.body.contains("count="), "{}", resp.body);
            } else {
                assert_eq!(resp.body, expected);
            }
        }
    });
}

/// The script starts before the end of the body, which it reads as it arrives.
#[test]
fn request_body_streamed() {
    run_test(TestOptions::default().parallel(1), |h, _| async move {
        let marker = std::env::temp_dir().join(format!("frankenphp-stream-{}", std::process::id()));
        let _ = std::fs::remove_file(&marker);

        let (tx, rx) = tokio::sync::mpsc::channel(4);
        let mut req = TestRequest::new(
            "PUT",
            &format!("http://example.com/read-input-stream.php?marker={}", marker.display()),
        )
        .header("Content-Length", "16384");
        req.body_stream = Some(rx);
        req.options.max_body_size = Some(1 << 20);

        let request = tokio::spawn({
            let h = h.clone();
            async move { h.send(req).await }
        });

        let chunk = Bytes::from("x".repeat(8192));
        tx.send(chunk.clone()).await.unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        while !marker.exists() {
            assert!(Instant::now() < deadline, "the script did not start before the end of the body");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        tx.send(chunk).await.unwrap();
        drop(tx);

        assert_eq!(request.await.unwrap().body, "read=16384");
        let _ = std::fs::remove_file(&marker);
    });
}

/// A stalled body is cut off by the body timeout and the request completes.
#[test]
fn request_body_timeout() {
    run_test(TestOptions::default().parallel(1), |h, _| async move {
        let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(1);
        let mut req = TestRequest::new("POST", "http://example.com/read-input.php")
            .header("Content-Type", "application/octet-stream")
            .header("Content-Length", "1048576");
        req.body_stream = Some(rx);
        req.options.body_timeout = Some(Duration::from_millis(300));

        let start = Instant::now();
        let resp = h.send(req).await;
        assert!(start.elapsed() < Duration::from_secs(4), "slow body must be bounded by the timeout");
        assert_eq!(resp.status, StatusCode::OK);
        assert_eq!(resp.body, "read=0");
        drop(tx);
    });
}

/// A stalled small body does not keep holding the only PHP thread.
#[test]
fn request_body_timeout_small_body() {
    run_test(TestOptions::default().parallel(1).num_threads(1), |h, _| async move {
        let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(1);
        tx.send(Bytes::from_static(b"x")).await.unwrap();
        let mut req = TestRequest::new("POST", "http://example.com/read-input-large-output.php")
            .header("Content-Type", "application/octet-stream")
            .header("Content-Length", "100");
        req.body_stream = Some(rx);
        req.options.body_timeout = Some(Duration::from_millis(300));

        let stalled = tokio::spawn({
            let h = h.clone();
            async move { h.send(req).await }
        });

        let resp = tokio::time::timeout(Duration::from_secs(3), h.get("http://example.com/hello.php"))
            .await
            .expect("the stalled body still holds the only PHP thread");
        assert_eq!(resp.status, StatusCode::OK);

        tokio::time::timeout(Duration::from_secs(5), stalled)
            .await
            .expect("the stalled request must complete")
            .unwrap();
        drop(tx);
    });
}
