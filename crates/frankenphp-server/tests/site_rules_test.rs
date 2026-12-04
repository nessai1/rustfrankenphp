//! `deny` and `no_php` site options.

mod common;

use common::*;

#[tokio::test(flavor = "multi_thread")]
async fn test_deny_and_no_php() {
    let server = start(
        "[[site]]\nlisten = [\"127.0.0.1:0\"]\nroot = \"{testdata}\"\n\
         deny = [\"/files/*\"]\nno_php = [\"/dirindex/*\"]\n",
    )
    .await;
    let client = client();

    let status = |path: &'static str| {
        let client = client.clone();
        let url = server.url(0, path);
        async move { client.get(url).send().await.unwrap().status().as_u16() }
    };

    // Denied paths, matched case-insensitively and after decoding.
    assert_eq!(status("/files/static.txt").await, 403);
    assert_eq!(status("/FILES/static.txt").await, 403);
    assert_eq!(status("/%66iles/static.txt").await, 403);
    assert_eq!(status("//files//static.txt").await, 403);

    // Scripts under a no_php path are not executed, whatever the route to them.
    assert_eq!(status("/dirindex/index.php").await, 403);
    assert_eq!(status("/DirIndex/Index.php").await, 403);
    assert_eq!(status("/dirindex/index.php/extra").await, 403);
    assert_eq!(status("/dirindex/").await, 403);

    // Other paths keep the PHP routing.
    server
        .assert_get(&server.url(0, "/hello.php"), 200, "Hello from PHP")
        .await;
}
