//! Port of upstream `caddy/module_test.go`.
//!
//! Partially ported: TestRequestOptionsIsolation runs only its static
//! variant. The dynamic root and environment variants use Caddy request
//! placeholders (`{http.request.header.*}`), which this server does not have.

mod common;

use common::*;

#[tokio::test(flavor = "multi_thread")]
async fn test_root_behaves_the_same_outside_and_inside_php_server() {
    // The Caddyfile `root` directive and the `php_server { root }` option
    // both map to the `root` key of a site.
    let site = "[[site]]\nlisten = [\"127.0.0.1:0\"]\nroot = \"{testdata}\"\n";
    let server = start(&format!("{site}{site}")).await;
    let expected = std::fs::read_to_string(testdata("files/static.txt")).unwrap();

    for site in 0..2 {
        server
            .assert_get(&server.url(site, "/files/static.txt"), 200, &expected)
            .await;
        server
            .assert_get(&server.url(site, "/hello.php"), 200, "Hello from PHP")
            .await;
        server
            .assert_get(
                &server.url(site, "/some-path"),
                200,
                "I am by birth a Genevese (i not set)",
            )
            .await;
        server
            .assert_get(
                &server.url(site, "/dirindex/"),
                200,
                "Hello from directory index.php",
            )
            .await;
    }
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_canonical_path_redirect_stays_on_same_origin() {
    let server = start("[[site]]\nlisten = [\"127.0.0.1:0\"]\nroot = \"{testdata}\"\n").await;
    let addr = server.app().site_addrs(0)[0];

    for (path, location) in [
        ("/dirindex", "./dirindex/"),
        ("/dirindex?a=b", "./dirindex/?a=b"),
        ("//example.com/..%2fdirindex", "./..%2fdirindex/"),
        ("/%5cexample.com/..%2fdirindex", "./..%2fdirindex/"),
        (
            "/%09/example.com/..%2f..%2fdirindex",
            "./..%2f..%2fdirindex/",
        ),
        ("/%0a%09%0d%5cexample.com/..%2fdirindex", "./..%2fdirindex/"),
    ] {
        let resp = raw_get(addr, path).await;
        assert_eq!(resp.status, 308, "{path}");
        assert_eq!(resp.header("location"), Some(location), "{path}");
    }
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_canonical_redirect_with_shorthand_try_files() {
    // The Caddyfile expands `{path}` before `php_server` looks for the
    // directory index candidate that enables the redirect.
    let server = start(
        "[[site]]\nlisten = [\"127.0.0.1:0\"]\nroot = \"{testdata}\"\n\
         try_files = [\"{path}\", \"{path}/index.php\", \"/index.php\"]\n",
    )
    .await;
    let addr = server.app().site_addrs(0)[0];

    let resp = raw_get(addr, "/dirindex").await;
    assert_eq!(resp.status, 308);
    assert_eq!(resp.header("location"), Some("./dirindex/"));
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_request_options_isolation() {
    let root = tempdir();
    for name in ["a", "b"] {
        let dir = root.join(name);
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(
            dir.join("index.php"),
            format!(
                "<?php\necho '{name}', \"\\n\", getenv('TOKEN'), \"\\n\", $_SERVER['REQUEST_URI'], \"\\n\", $_SERVER['SCRIPT_NAME'], \"\\n\";\n"
            ),
        )
        .unwrap();
    }

    // `rewrite * /index.php` in front of `php` is a try_files entry.
    let server = start(&format!(
        r#"
        [[site]]
        listen = ["127.0.0.1:0"]
        root = "{}"
        resolve_root_symlink = false
        try_files = ["/index.php"]
        env = {{ TOKEN = "static" }}
        "#,
        root.join("a").display()
    ))
    .await;
    let addr = server.app().site_addrs(0)[0];

    let mut tasks = Vec::new();
    for i in 0..24 {
        tasks.push(tokio::spawn(async move {
            let uri = if i == 0 {
                "/before?".to_owned()
            } else {
                format!("/before%2Frewrite/{i}?value=a%20b&plus=%2B")
            };
            let resp = raw_get(addr, &uri).await;
            assert_eq!(resp.status, 200);
            assert_eq!(resp.body, format!("a\nstatic\n{uri}\n/index.php\n"));
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
    server.stop().await;
}
