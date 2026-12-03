//! Tests of the HTTP layer that have no upstream counterpart in
//! `caddy_test.go` (Caddy's own features): TLS, HTTP/2, compression, the
//! static file server, request body limits and virtual hosts.

mod common;

use common::*;

const SERVER_INFO: &str = r#"<?php
echo $_SERVER['HTTPS'] ?? '', '|', $_SERVER['SSL_PROTOCOL'] ?? '', '|', $_SERVER['SSL_CIPHER'] ?? '', '|',
    $_SERVER['SERVER_PROTOCOL'], '|', $_SERVER['REQUEST_SCHEME'], '|', $_SERVER['REMOTE_ADDR'];
"#;

fn write_tls_fixture(dir: &std::path::Path) -> (String, String) {
    let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let cert = dir.join("cert.pem");
    let key = dir.join("key.pem");
    std::fs::write(&cert, certified.cert.pem()).unwrap();
    std::fs::write(&key, certified.key_pair.serialize_pem()).unwrap();
    (cert.display().to_string(), key.display().to_string())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tls_http2_and_http1() {
    let root = tempdir();
    std::fs::write(root.join("info.php"), SERVER_INFO).unwrap();
    let (cert, key) = write_tls_fixture(&root);
    let server = start(&format!(
        r#"
        [[site]]
        listen = ["127.0.0.1:0"]
        root = "{}"
        tls = {{ cert = "{cert}", key = "{key}" }}
        "#,
        root.display()
    ))
    .await;
    let url = format!("https://{}/info.php", server.app().site_addrs(0)[0]);

    let resp = server.client.get(&url).send().await.unwrap();
    assert_eq!(resp.version(), reqwest::Version::HTTP_2);
    let body = resp.text().await.unwrap();
    let fields: Vec<&str> = body.split('|').collect();
    assert_eq!(fields[0], "on", "{body}");
    assert_eq!(fields[1], "TLSv1.3", "{body}");
    assert!(fields[2].starts_with("TLS_"), "{body}");
    assert_eq!(fields[3], "HTTP/2.0", "{body}");
    assert_eq!(fields[4], "https", "{body}");
    assert_eq!(fields[5], "127.0.0.1", "{body}");

    let http1 = reqwest::Client::builder()
        .danger_accept_invalid_certs(true)
        .http1_only()
        .no_proxy()
        .build()
        .unwrap();
    let resp = http1.get(&url).send().await.unwrap();
    assert_eq!(resp.version(), reqwest::Version::HTTP_11);
    let body = resp.text().await.unwrap();
    assert!(body.starts_with("on|TLSv1.3|TLS_"), "{body}");
    assert!(body.contains("|HTTP/1.1|https|"), "{body}");

    // Plain HTTP on a TLS listener fails.
    assert!(
        server
            .client
            .get(url.replace("https", "http"))
            .send()
            .await
            .is_err()
    );
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_h2c_is_opt_in() {
    let root = tempdir();
    std::fs::write(root.join("info.php"), SERVER_INFO).unwrap();
    let server = start(&format!(
        r#"
        [[site]]
        listen = ["127.0.0.1:0"]
        root = "{root}"
        protocols = ["h1", "h2", "h2c"]

        [[site]]
        listen = ["127.0.0.1:0"]
        root = "{root}"
        "#,
        root = root.display()
    ))
    .await;
    let h2c = reqwest::Client::builder()
        .http2_prior_knowledge()
        .no_proxy()
        .build()
        .unwrap();

    let resp = h2c.get(server.url(0, "/info.php")).send().await.unwrap();
    assert_eq!(resp.version(), reqwest::Version::HTTP_2);
    let body = resp.text().await.unwrap();
    assert!(body.starts_with("||"), "{body}");
    assert!(body.contains("|HTTP/2.0|http|"), "{body}");

    assert!(h2c.get(server.url(1, "/info.php")).send().await.is_err());
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_compression() {
    let root = tempdir();
    std::fs::write(root.join("big.txt"), "a".repeat(4096)).unwrap();
    std::fs::write(root.join("small.txt"), "small").unwrap();
    std::fs::write(root.join("big.php"), "<?php echo str_repeat('x', 4096);").unwrap();
    let site = format!(
        "[[site]]\nlisten = [\"127.0.0.1:0\"]\nroot = \"{}\"\n",
        root.display()
    );
    let server = start(&format!("{site}{site}compression = false\n")).await;

    for path in ["/big.txt", "/big.php"] {
        for encoding in ["zstd", "br", "gzip"] {
            let resp = server
                .client
                .get(server.url(0, path))
                .header("Accept-Encoding", encoding)
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 200);
            assert_eq!(resp.headers()["content-encoding"], encoding, "{path}");
            assert_eq!(resp.headers()["vary"], "accept-encoding", "{path}");
            assert!(resp.bytes().await.unwrap().len() < 4096);
        }

        let resp = server
            .client
            .get(server.url(1, path))
            .header("Accept-Encoding", "gzip")
            .send()
            .await
            .unwrap();
        assert!(resp.headers().get("content-encoding").is_none(), "{path}");
        assert_eq!(resp.bytes().await.unwrap().len(), 4096);
    }

    let resp = server
        .client
        .get(server.url(0, "/small.txt"))
        .header("Accept-Encoding", "gzip")
        .send()
        .await
        .unwrap();
    assert!(resp.headers().get("content-encoding").is_none());
    assert_eq!(resp.text().await.unwrap(), "small");
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_static_file_validators_and_ranges() {
    let server = start("[[site]]\nlisten = [\"127.0.0.1:0\"]\nroot = \"{testdata}\"\n").await;
    let url = server.url(0, "/hello.txt");

    let resp = server.client.get(&url).send().await.unwrap();
    assert_eq!(resp.status(), 200);
    let headers = resp.headers().clone();
    assert_eq!(headers["content-type"], "text/plain; charset=utf-8");
    assert_eq!(headers["accept-ranges"], "bytes");
    let etag = headers["etag"].to_str().unwrap().to_owned();
    assert!(etag.starts_with('"') && etag.ends_with('"'), "{etag}");
    let last_modified = headers["last-modified"].to_str().unwrap().to_owned();
    assert_eq!(resp.text().await.unwrap(), "Hello\n");

    let resp = server
        .client
        .get(&url)
        .header("If-None-Match", &etag)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 304);
    assert!(resp.headers().get("content-type").is_none());

    let resp = server
        .client
        .get(&url)
        .header("If-Modified-Since", &last_modified)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 304);

    let resp = server
        .client
        .get(&url)
        .header("If-Match", "\"other\"")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 412);

    let resp = server
        .client
        .get(&url)
        .header("Range", "bytes=0-2")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 206);
    assert_eq!(resp.headers()["content-range"], "bytes 0-2/6");
    assert_eq!(resp.text().await.unwrap(), "Hel");

    let resp = server
        .client
        .get(&url)
        .header("Range", "bytes=1-")
        .header("If-Range", "\"stale\"")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    let resp = server
        .client
        .get(&url)
        .header("Range", "bytes=10-")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 416);
    assert_eq!(resp.headers()["content-range"], "bytes */6");

    let resp = server.client.head(&url).send().await.unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.headers()["content-length"], "6");

    let resp = server.client.post(&url).send().await.unwrap();
    assert_eq!(resp.status(), 405);
    assert_eq!(resp.headers()["allow"], "GET, HEAD");
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_file_server_index_and_canonical_redirects() {
    let root = tempdir();
    std::fs::create_dir(root.join("sub")).unwrap();
    std::fs::write(root.join("sub/index.html"), "<p>index</p>").unwrap();
    std::fs::write(root.join("file.txt"), "file").unwrap();
    let server = start(&format!(
        "[[site]]\nlisten = [\"127.0.0.1:0\"]\nroot = \"{}\"\nindex = \"off\"\n",
        root.display()
    ))
    .await;

    let resp = server
        .client
        .get(server.url(0, "/sub?x=1"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 308);
    assert_eq!(resp.headers()["location"], "/sub/?x=1");

    let resp = server
        .client
        .get(server.url(0, "/sub/"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.headers()["content-type"], "text/html; charset=utf-8");
    assert_eq!(resp.text().await.unwrap(), "<p>index</p>");

    let resp = server
        .client
        .get(server.url(0, "/file.txt/"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 308);
    assert_eq!(resp.headers()["location"], "/file.txt");

    server.assert_get(&server.url(0, "/missing"), 404, "").await;
    // PHP sources are never served as static files: like Caddy's
    // case-insensitive `*.php` matcher, `/source.PHP` goes to PHP. Whether
    // PHP then finds the script depends on the filesystem's case sensitivity;
    // otherwise frankenphp.c answers "No input file specified." with a 404.
    std::fs::write(root.join("source.php"), "<?php echo 'x';").unwrap();
    let (status, body) = if root.join("source.PHP").exists() {
        (200, "x")
    } else {
        (404, "No input file specified.\n")
    };
    server
        .assert_get(&server.url(0, "/source.PHP"), status, body)
        .await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_max_body_size() {
    let server =
        start("[[site]]\nlisten = [\"127.0.0.1:0\"]\nroot = \"{testdata}\"\nmax_body_size = 10\n")
            .await;
    let resp = server
        .client
        .post(server.url(0, "/large-request.php"))
        .body("f".repeat(100))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 413);

    let resp = server
        .client
        .post(server.url(0, "/large-request.php"))
        .body("f".repeat(10))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.text().await.unwrap(),
        "Request body size: 10 (unknown)"
    );
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_request_body_timeout_cuts_stalled_clients() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let server = start(
        // The stalled connection stays open until the grace period ends.
        "grace_period = \"1s\"\n[[site]]\nlisten = [\"127.0.0.1:0\"]\nroot = \"{testdata}\"\nrequest_body_timeout = \"300ms\"\n",
    )
    .await;
    let addr = server.app().site_addrs(0)[0];
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    stream
        .write_all(
            b"POST /large-request.php HTTP/1.1\r\nHost: localhost\r\nContent-Length: 100\r\n\r\n0123456789",
        )
        .await
        .unwrap();

    // The server must answer without waiting for the rest of the body.
    let mut buf = Vec::new();
    let read = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let mut chunk = [0u8; 4096];
        loop {
            let n = stream.read(&mut chunk).await.unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
    })
    .await;
    assert!(read.is_ok(), "the stalled request was not cut off");
    assert!(
        buf.starts_with(b"HTTP/1.1 200"),
        "{}",
        String::from_utf8_lossy(&buf)
    );
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_virtual_hosts_on_a_shared_listener() {
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let server = start(&format!(
        r#"
        [[site]]
        listen = ["127.0.0.1:{port}"]
        hosts = ["example.com"]
        root = "{{testdata}}"
        env = {{ FOO = "example" }}

        [[site]]
        listen = ["127.0.0.1:{port}"]
        root = "{{testdata}}"
        env = {{ FOO = "default" }}
        "#
    ))
    .await;
    let addr = server.app().site_addrs(0)[0];
    assert_eq!(server.app().site_addrs(1), &[addr]);

    let request = |host: &str| {
        format!("GET /worker-env.php HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n")
    };
    let resp = raw_request(addr, request("example.com").as_bytes()).await;
    assert_eq!(resp.body, "exampleexample");
    let resp = raw_request(addr, request("localhost").as_bytes()).await;
    assert_eq!(resp.body, "defaultdefault");
    server.stop().await;
}

/// hyper 1.x cannot send informational responses from a server: the 103
/// Early Hints sent by PHP are dropped and only the final response is sent.
#[tokio::test(flavor = "multi_thread")]
async fn test_early_hints_are_dropped() {
    let server = start("[[site]]\nlisten = [\"127.0.0.1:0\"]\nroot = \"{testdata}\"\n").await;
    let addr = server.app().site_addrs(0)[0];
    let resp = raw_get(addr, "/early-hints.php?i=1").await;
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body, "Hello");
    assert_eq!(resp.header("request"), Some("1"));
    server.stop().await;
}

#[test]
fn test_invalid_tls_files_are_reported() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let err = runtime.block_on(async {
        match try_start(
            r#"
            [[site]]
            listen = ["127.0.0.1:0"]
            root = "{testdata}"
            tls = { cert = "/nonexistent/cert.pem", key = "/nonexistent/key.pem" }
            "#,
        )
        .await
        {
            Ok(server) => {
                server.stop().await;
                String::new()
            }
            Err(e) => e.to_string(),
        }
    });
    assert!(err.contains("cannot read certificate"), "{err}");
}
