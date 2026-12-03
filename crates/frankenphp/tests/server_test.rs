//! Port of upstream `server_test.go`.

mod common;

use common::{Handler, TestRequest, testdata, testdata_dir, testdata_server, with_runtime, without_runtime};
use frankenphp::{Config, Server, WorkerConfig};
use http::StatusCode;

fn config_with(servers: &[&Server]) -> Config {
    Config {
        servers: servers.iter().map(|s| (*s).clone()).collect(),
        ..Default::default()
    }
}

async fn get(server: &Server, url: &str) -> common::TestResponse {
    Handler::for_server(server).get(url).await
}

#[test]
fn idx() {
    let server1 = testdata_server().with_env([("PHP_SERVER_IDX_1".to_owned(), "1".to_owned())]);
    let server2 = testdata_server().with_env([("PHP_SERVER_IDX_2".to_owned(), "2".to_owned())]);
    with_runtime(config_with(&[&server1, &server2]), || async {
        let body1 = get(&server1, "http://example.com/server-variable.php").await.body;
        let body2 = get(&server2, "http://example.com/server-variable.php").await.body;
        assert!(body1.contains("[PHP_SERVER_IDX_1] => 1"));
        assert!(body2.contains("[PHP_SERVER_IDX_2] => 2"));
        assert!(!body1.contains("[PHP_SERVER_IDX_2]"));
        assert!(!body2.contains("[PHP_SERVER_IDX_1]"));
    });
}

#[test]
fn name() {
    let named = testdata_server().with_name("api");
    let unnamed = testdata_server();
    with_runtime(config_with(&[&named, &unnamed]), || async {
        assert_eq!(named.name(), "api");
        // An empty name defaults to the server index at registration.
        assert_eq!(unnamed.name(), "server_1");
    });
}

#[test]
fn root() {
    let server = testdata_server();
    with_runtime(config_with(&[&server]), || async {
        let body = get(&server, "http://example.com/server-globals.php").await.body;
        assert!(body.contains(&format!("DOCUMENT_ROOT: {}\n", testdata_dir().display())), "{body}");
    });
}

#[test]
fn env() {
    let server = testdata_server().with_env([("TEST_123".to_owned(), "123".to_owned())]);
    with_runtime(config_with(&[&server]), || async {
        assert!(get(&server, "http://example.com/server-variable.php").await.body.contains("[TEST_123] => 123"));
    });
}

#[test]
fn split_path() {
    let server = testdata_server().with_split_path(vec![".custom".into()]).unwrap();
    with_runtime(config_with(&[&server]), || async {
        let body = get(&server, "http://example.com/split-path.custom/pathinfo").await.body;
        assert!(body.contains("PATH_INFO: /pathinfo\n"), "{body}");
        assert!(body.contains("SCRIPT_NAME: /split-path.custom\n"));
        assert!(body.contains("PHP_SELF: /split-path.custom/pathinfo\n"));
    });
}

#[test]
fn split_path_no_match() {
    let server = testdata_server().with_split_path(vec![".inc".into()]).unwrap();
    with_runtime(config_with(&[&server]), || async {
        let resp = get(&server, "http://example.com/hello.%C4%B0nc").await;
        assert_eq!(resp.status, StatusCode::NOT_FOUND);
        assert_eq!(resp.body, "invalid script path");

        assert_eq!(get(&server, "http://example.com/hello.txt").await.status, StatusCode::NOT_FOUND);
    });
}

#[test]
fn workers_by_path_and_request_matcher() {
    let server1 = testdata_server();
    let server2 = testdata_server();
    let config = Config {
        php_ini: [("display_errors".to_owned(), "1".to_owned())].into(),
        workers: vec![
            WorkerConfig::new(testdata("worker-with-counter.php")).name("counter").num(1).server(&server1),
            WorkerConfig::new(testdata("worker-with-counter.php"))
                .name("match")
                .num(1)
                .server(&server2)
                .matcher(|parts| parts.uri.path().starts_with("/match/")),
        ],
        ..config_with(&[&server1, &server2])
    };

    with_runtime(config, || async {
        let body1 = get(&server1, "http://example.com/worker-with-counter.php").await.body;
        let body2 = get(&server1, "http://example.com/worker-with-counter.php").await.body;
        let body3 = get(&server2, "http://example.com/match/anything").await.body;
        let body4 = get(&server2, "http://example.com/match/anything").await.body;
        let body5 = get(&server2, "http://example.com/index.php").await.body;
        let resp6 = get(&server1, "http://example.com/match/anything").await;

        assert_eq!(body1, "requests:1", "could not access the worker by path on server 1");
        assert_eq!(body2, "requests:2", "could not access the worker by path on server 1");
        assert_eq!(body3, "requests:1", "could not access the worker by matcher on server 2");
        assert_eq!(body4, "requests:2", "could not access the worker by matcher on server 2");
        assert!(body5.contains("I am by birth a Genevese (i not set)"), "{body5}");
        // The matcher worker is scoped to server 2: server 1 has no script for this path.
        assert_eq!(resp6.status, StatusCode::NOT_FOUND);
    });
}

#[test]
fn request_matcher_clears_script_vars() {
    let root = std::fs::canonicalize(testdata_dir()).unwrap().to_string_lossy().into_owned();
    let server = Server::new(root.clone()).unwrap();
    let config = Config {
        workers: vec![
            WorkerConfig::new(format!("{root}/server-globals.php"))
                .name("match")
                .num(1)
                .server(&server)
                .matcher(|parts| parts.uri.path().starts_with("/match/")),
        ],
        ..config_with(&[&server])
    };

    with_runtime(config, || async {
        // Without the matcher, the path is split into SCRIPT_NAME and PATH_INFO.
        let unmatched = get(&server, "http://example.com/server-globals.php/extra").await.body;
        assert!(unmatched.contains("SCRIPT_NAME: /server-globals.php\n"), "{unmatched}");
        assert!(unmatched.contains("PATH_INFO: /extra\n"));

        // The matched worker bypasses path splitting.
        let matched = get(&server, "http://example.com/match/server-globals.php/extra").await.body;
        assert!(matched.contains("SCRIPT_NAME: /server-globals.php\n"), "{matched}");
        assert!(matched.contains("PHP_SELF: /server-globals.php\n"));
        assert!(matched.contains("PATH_INFO:\n"));
        assert!(matched.contains("DOCUMENT_URI:\n"));
        assert!(matched.contains(&format!("SCRIPT_FILENAME: {root}/server-globals.php\n")));
        assert!(matched.contains("REQUEST_URI: /match/server-globals.php/extra\n"));
    });
}

#[test]
fn worker_env_inheritance() {
    let server = testdata_server().with_env([
        ("FROM_SERVER_ENV".to_owned(), "original".to_owned()),
        ("FROM_WORKER_ENV".to_owned(), "overridden".to_owned()),
    ]);
    let config = Config {
        php_ini: [("variables_order".to_owned(), "EGPCS".to_owned())].into(),
        workers: vec![
            WorkerConfig::new(testdata("env/env.php"))
                .name("env")
                .num(1)
                .server(&server)
                .env("FROM_WORKER_ENV", "original"),
        ],
        ..config_with(&[&server])
    };

    with_runtime(config, || async {
        let body = get(&server, "http://example.com/env/env.php?keys[]=FROM_SERVER_ENV&keys[]=FROM_WORKER_ENV").await.body;
        assert_eq!(
            body, "FROM_SERVER_ENV=original,FROM_WORKER_ENV=original",
            "should contain the server env and not override the worker env"
        );
    });
}

#[test]
fn error_on_duplicate_worker_filenames() {
    let server = testdata_server();
    let config = Config {
        workers: vec![
            WorkerConfig::new(testdata("worker-with-counter.php")).name("worker1").num(1).server(&server),
            WorkerConfig::new(testdata("worker-with-counter.php")).name("worker2").num(1).server(&server),
        ],
        ..config_with(&[&server])
    };
    let err = common::try_init(config).unwrap_err().to_string();
    assert!(err.contains("two workers in a server cannot have the same filename"), "{err}");
}

#[test]
fn error_on_request_matcher_without_server_scope() {
    let config = Config {
        workers: vec![WorkerConfig::new(testdata("worker-with-counter.php")).name("global").num(1).matcher(|_| true)],
        ..Default::default()
    };
    let err = common::try_init(config).unwrap_err().to_string();
    assert!(err.contains("no server scope"), "{err}");
}

/// Re-registering a server must not trip the duplicate filename check on its own workers.
#[test]
fn reregistration_after_shutdown() {
    let server = testdata_server();
    let config = || Config {
        workers: vec![WorkerConfig::new(testdata("worker-with-counter.php")).name("counter").num(1).server(&server)],
        ..config_with(&[&server])
    };

    for _ in 0..2 {
        with_runtime(config(), || async {
            assert_eq!(get(&server, "http://example.com/worker-with-counter.php").await.body, "requests:1");
            assert_eq!(server.name(), "server_0");
        });
    }
}

#[test]
fn error_on_missing_registration() {
    without_runtime(|| {
        let server = testdata_server();
        let result = tokio::runtime::Runtime::new().unwrap().block_on(async {
            let request = http::Request::get("/index.php").body(http_body_util::Empty::<bytes::Bytes>::new()).unwrap();
            server.handle(request, Default::default()).await
        });
        assert!(matches!(result, Err(frankenphp::Error::NotRunning)));
    });
}

#[test]
fn server_logger() {
    let server = testdata_server();
    with_runtime(config_with(&[&server]), || async {
        let handler = Handler::for_server(&server);
        handler.send(TestRequest::get("http://example.com/log-frankenphp_log.php")).await;
        handler.send(TestRequest::get("http://example.com/log-frankenphp_log.php")).await;
        assert!(common::logs().contains("some error message"));
    });
}
