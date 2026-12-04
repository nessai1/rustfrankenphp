//! Native Rust routes answered before PHP routing.

mod common;

use common::*;
use frankenphp_server::NativeRoutes;
use frankenphp_server::body;
use http::{Method, Response};

fn text(s: &'static str) -> Response<body::Body> {
    Response::builder()
        .header("content-type", "text/plain; charset=utf-8")
        .body(body::full(s))
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn test_native_routes_answer_before_php() {
    let routes = NativeRoutes::new()
        .get("/helloworld", |_req| async { text("hello from rust") })
        .route(Method::POST, "/hello.php", |_req| async {
            text("posted to rust")
        })
        .any("/any", |req| async move {
            let method = req.method().to_string();
            Response::new(body::full(method))
        });
    let server = try_start_with_routes(
        "[[site]]\nlisten = [\"127.0.0.1:0\"]\nroot = \"{testdata}\"\n",
        routes,
    )
    .await
    .expect("server starts");
    let client = client();

    server
        .assert_get(&server.url(0, "/helloworld"), 200, "hello from rust")
        .await;
    // Exact path only: other paths keep the PHP routing.
    server
        .assert_get(
            &server.url(0, "/helloworld/"),
            200,
            "I am by birth a Genevese (i not set)",
        )
        .await;
    // A route for another method leaves GET to PHP.
    server
        .assert_get(&server.url(0, "/hello.php"), 200, "Hello from PHP")
        .await;
    let resp = client
        .post(server.url(0, "/hello.php"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.text().await.unwrap(), "posted to rust");

    let resp = client.put(server.url(0, "/any")).send().await.unwrap();
    assert_eq!(resp.text().await.unwrap(), "PUT");

    let resp = client
        .head(server.url(0, "/helloworld"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.text().await.unwrap(), "");

    server.stop().await;
}
