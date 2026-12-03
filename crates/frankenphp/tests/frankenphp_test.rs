//! Port of upstream `frankenphp_test.go`.
//!
//! Tests that upstream runs in both modes are declared with `dual_mode!`,
//! which generates `<name>::module` and `<name>::worker`.

mod common;

use common::{TestOptions, TestRequest, run_test, testdata};
use http::StatusCode;

/// Declares a test run in regular mode and with `$worker` as worker script.
macro_rules! dual_mode {
    ($name:ident, $worker:expr, $body:expr) => {
        mod $name {
            #[allow(unused_imports)]
            use super::*;

            #[test]
            fn module() {
                ($body)(TestOptions::default());
            }

            #[test]
            fn worker() {
                ($body)(TestOptions::worker($worker));
            }
        }
    };
}

dual_mode!(hello_world, "index.php", |opts: TestOptions| {
    run_test(opts, |h, i| async move {
        let resp = h.get(&format!("http://example.com/index.php?i={i}")).await;
        assert_eq!(resp.body, format!("I am by birth a Genevese ({i})"));
    });
});

#[test]
fn missing_script() {
    run_test(TestOptions::default(), |h, _| async move {
        let resp = h.get("http://example.com/missing.php").await;
        assert_eq!(resp.status, StatusCode::NOT_FOUND);
        assert_eq!(resp.body, "No input file specified.\n");
    });
}

#[test]
fn env_vars_in_php_ini() {
    run_test(
        TestOptions::default().php_ini("default_socket_timeout", "${LITERAL_ZERO}"),
        |h, _| async move {
            let resp = h
                .get("http://example.com/ini.php?key=default_socket_timeout")
                .await;
            assert_eq!(resp.body, "default_socket_timeout:0");
        },
    );
}

dual_mode!(
    server_variable,
    "server-variable.php",
    |opts: TestOptions| {
        run_test(opts, |h, i| async move {
            let req = TestRequest::post(
                &format!("http://example.com/server-variable.php/baz/bat?foo=a&bar=b&i={i}"),
                "foo",
            )
            .basic_auth("kevin", "password")
            .header("Content-Type", "text/plain")
            .local_addr("192.0.2.1:80");
            let body = h.send(req).await.body;

            for expected in [
                "[REMOTE_HOST]",
                "[REMOTE_USER] => kevin",
                "[PHP_AUTH_USER] => kevin",
                "[PHP_AUTH_PW] => password",
                "[HTTP_AUTHORIZATION] => Basic a2V2aW46cGFzc3dvcmQ=",
                "[DOCUMENT_ROOT]",
                "[PHP_SELF] => /server-variable.php/baz/bat",
                "[CONTENT_TYPE] => text/plain",
                &format!("[QUERY_STRING] => foo=a&bar=b&i={i}"),
                &format!("[REQUEST_URI] => /server-variable.php/baz/bat?foo=a&bar=b&i={i}"),
                "[CONTENT_LENGTH]",
                "[REMOTE_ADDR]",
                "[REMOTE_PORT]",
                "[REQUEST_SCHEME] => http",
                "[DOCUMENT_URI]",
                "[AUTH_TYPE]",
                "[REMOTE_IDENT]",
                "[REQUEST_METHOD] => POST",
                "[SERVER_NAME] => example.com",
                "[SERVER_ADDR] => 192.0.2.1",
                "[SERVER_PROTOCOL] => HTTP/1.1",
                "[SCRIPT_FILENAME]",
                "[SERVER_SOFTWARE] => FrankenPHP",
                "[REQUEST_TIME_FLOAT]",
                "[REQUEST_TIME]",
                "[SERVER_PORT] => 80",
            ] {
                assert!(body.contains(expected), "missing {expected:?} in:\n{body}");
            }
        });
    }
);

dual_mode!(
    request_env_overrides_request_info,
    "server-variable.php",
    |opts: TestOptions| {
        let options = opts
            .request_env("CONTENT_TYPE", "env/content-type")
            .request_env("PATH_TRANSLATED", "/env/path/translated")
            .request_env("QUERY_STRING", "env=query")
            .request_env("REMOTE_USER", "env-user")
            .request_env("REQUEST_METHOD", "ENV");

        run_test(options, |h, i| async move {
            let req = TestRequest::post(
                &format!("http://example.com/server-variable.php/baz/bat?i={i}"),
                "foo",
            )
            .basic_auth("client-user", "password")
            .header("Content-Type", "text/plain");
            let body = h.send(req).await.body;

            for expected in [
                "[CONTENT_TYPE] => env/content-type",
                "[PATH_TRANSLATED] => /env/path/translated",
                "[QUERY_STRING] => env=query",
                "[REMOTE_USER] => env-user",
                "[REQUEST_METHOD] => ENV",
            ] {
                assert!(body.contains(expected), "missing {expected:?} in:\n{body}");
            }
        });
    }
);

dual_mode!(path_info, "server-variable.php", |opts: TestOptions| {
    run_test(opts, |h, i| async move {
        // The router rewrote /pathinfo/{i} to the script and passes the original URI.
        let req = TestRequest::get("http://example.com/server-variable.php/pathinfo")
            .env("REQUEST_URI", &format!("/pathinfo/{i}"));
        let body = h.send(req).await.body;

        for expected in [
            "[PATH_INFO] => /pathinfo",
            &format!("[REQUEST_URI] => /pathinfo/{i}"),
            "[PATH_TRANSLATED] =>",
            "[SCRIPT_NAME] => /server-variable.php",
        ] {
            assert!(body.contains(expected), "missing {expected:?} in:\n{body}");
        }
    });
});

dual_mode!(
    script_stat_ignores_path_info,
    "script-stat.php",
    |opts: TestOptions| {
        run_test(opts, |h, _| async move {
            let resp = h.get("http://example.com/script-stat.php/echo.php").await;
            assert_eq!(resp.body, format!("script {}", testdata("echo.php")));

            let resp = h.get("http://example.com/script-stat.php").await;
            assert_eq!(resp.body, "script unset");
        });
    }
);

#[test]
fn dot_segments_resolved_before_split() {
    run_test(TestOptions::default(), |h, i| async move {
        let resp = h
            .get(&format!(
                "http://example.com/dirindex/index.php/../../hello.php?i={i}"
            ))
            .await;
        assert_eq!(resp.body, "Hello from PHP");

        // "%" path matchers clean the escaped path, where these are not dot segments.
        for path in [
            "/dirindex/index.php/..%2f..%2fhello.php",
            "/dirindex/index.php/%2e%2e/%2e%2e/hello.php",
            "/public/tool.php%2f..%2f..%2fadmin%2ftool.php",
        ] {
            let resp = h.get(&format!("http://example.com{path}?i={i}")).await;
            assert_eq!(resp.status, StatusCode::BAD_REQUEST, "{path}");
            assert!(
                resp.body.contains("invalid request path"),
                "{path}: {}",
                resp.body
            );
        }

        let resp = h
            .get(&format!("http://example.com/hello.php/a%2fb?i={i}"))
            .await;
        assert_eq!(resp.body, "Hello from PHP");
    });
}

dual_mode!(headers, "headers.php", |opts: TestOptions| {
    run_test(opts, |h, i| async move {
        let resp = h
            .get(&format!("http://example.com/headers.php?i={i}"))
            .await;

        assert_eq!(resp.body, "Hello");
        assert_eq!(resp.status.as_u16(), 201);
        assert_eq!(resp.header("Foo"), "bar");
        assert_eq!(resp.header("Foo2"), "bar2");
        assert_eq!(
            resp.header("Foo3"),
            "bar3",
            "header without whitespace after colon"
        );
        assert_eq!(resp.header("Invalid"), "");
        assert_eq!(resp.header("I"), i.to_string());
    });
});

dual_mode!(
    response_headers,
    "response-headers.php",
    |opts: TestOptions| {
        run_test(opts, |h, i| async move {
            let resp = h
                .get(&format!("http://example.com/response-headers.php?i={i}"))
                .await;

            // The fixture sets 101..=199 when i % 3 != 0. Upstream asserts that status,
            // which only httptest.ResponseRecorder reports: over HTTP an informational
            // status is followed by the final 200 response, which is what this port returns.
            assert_eq!(resp.status.as_u16(), 200);

            assert!(resp.body.contains("'X-Powered-By' => 'PH"), "{}", resp.body);
            assert!(resp.body.contains("'Foo' => 'bar',"));
            assert!(resp.body.contains("'Foo2' => 'bar2',"));
            assert!(resp.body.contains(&format!("'I' => '{i}',")));
            assert!(!resp.body.contains("Invalid"));
        });
    }
);

dual_mode!(input, "input.php", |opts: TestOptions| {
    run_test(opts, |h, i| async move {
        let resp = h
            .post("http://example.com/input.php", &format!("post data {i}"))
            .await;

        assert_eq!(resp.body, format!("post data {i}"));
        assert_eq!(resp.header("Foo"), "bar");
    });
});

dual_mode!(
    post_super_globals,
    "super-globals.php",
    |opts: TestOptions| {
        run_test(opts, |h, i| async move {
            let req = TestRequest::post(
                &format!("http://example.com/super-globals.php?foo=bar&iG={i}"),
                format!("baz=bat&i={i}"),
            )
            .header("Content-Type", "application/x-www-form-urlencoded");
            let body = h.send(req).await.body;

            assert!(body.contains("'foo' => 'bar'"), "{body}");
            assert!(body.contains(&format!("'i' => '{i}'")));
            assert!(body.contains("'baz' => 'bat'"));
            assert!(body.contains(&format!("'iG' => '{i}'")));
        });
    }
);

dual_mode!(
    request_super_global,
    "request-superglobal.php",
    |opts: TestOptions| {
        run_test(opts, |h, i| async move {
            let req = TestRequest::post(
                &format!("http://example.com/request-superglobal.php?get_key=get_value_{i}"),
                format!("post_key=post_value_{i}"),
            )
            .header("Content-Type", "application/x-www-form-urlencoded");
            let body = h.send(req).await.body;

            assert!(
                body.contains(&format!("'get_key' => 'get_value_{i}'")),
                "{body}"
            );
            assert!(body.contains(&format!("'post_key' => 'post_value_{i}'")));
        });
    }
);

dual_mode!(cookies, "cookies.php", |opts: TestOptions| {
    run_test(opts, |h, i| async move {
        let req = TestRequest::get("http://example.com/cookies.php")
            .header("Cookie", &format!("foo=bar; i={i}"));
        let body = h.send(req).await.body;

        assert!(body.contains("'foo' => 'bar'"), "{body}");
        assert!(body.contains(&format!("'i' => '{i}'")));
    });
});

#[test]
fn malformed_cookie() {
    run_test(TestOptions::default().parallel(1), |h, _| async move {
        // A NUL byte is not a valid header value for the http crate, unlike
        // Go's httptest; the removal of NUL bytes is covered by a unit test.
        let req = TestRequest::get("http://example.com/cookies.php")
            .header("Cookie", "foo =bar; ===;;==;  .dot.=val  ; PHPSESSID=1234")
            // Multiple Cookie headers are joined: https://www.rfc-editor.org/rfc/rfc7540#section-8.1.2.5
            .header("Cookie", "secondCookie=test; secondCookie=overwritten");
        let body = h.send(req).await.body;

        assert!(body.contains("'foo_' => 'bar'"), "{body}");
        assert!(body.contains("'_dot_' => 'val  '"));
        assert!(body.contains("'PHPSESSID' => '1234'"));
        // The cookie in the second header is present and not overwritten.
        assert!(body.contains("'secondCookie' => 'test'"));
    });
}

// ---------------------------------------------------------------------------
// phpinfo(), fork

dual_mode!(php_info, "phpinfo.php", |opts: TestOptions| {
    let late_key = format!(
        "late-entry/{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    frankenphp::add_phpinfo_entry("test/component<&>", "example.com/fork<&> v2.0.0");
    let registered = std::sync::Arc::new(std::sync::Once::new());
    run_test(opts, move |h, i| {
        let late_key = late_key.clone();
        let registered = registered.clone();
        async move {
            if !registered.is_completed() {
                let body = h.get("http://example.com/phpinfo.php").await.body;
                registered.call_once(|| {
                    assert!(!body.contains(&late_key));
                    frankenphp::add_phpinfo_entry(late_key.clone(), "registered after phpinfo");
                });
            }
            let body = h
                .get(&format!("http://example.com/phpinfo.php?i={i}"))
                .await
                .body;
            assert!(
                body.contains(r#"<tr><td class="e">rustfrankenphp </td><td class="v">"#),
                "{body}"
            );
            assert!(body.contains(&format!("i={i}")));
            assert!(body.contains(&format!(
                r#"<tr><td class="e">{late_key} </td><td class="v">registered after phpinfo </td></tr>"#
            )));
            assert!(body.contains(
                r#"<tr><td class="e">test/component&lt;&amp;&gt; </td><td class="v">example.com/fork&lt;&amp;&gt; v2.0.0 </td></tr>"#
            ));
        }
    });
});

dual_mode!(
    php_info_fork_child,
    "phpinfo-fork.php",
    |opts: TestOptions| {
        run_test(opts.parallel(1), |h, _| async move {
            let body = h.get("http://example.com/phpinfo-fork.php").await.body;
            assert_eq!(body, "child-safe");
        });
    }
);

dual_mode!(
    double_fork_grandchild,
    "double-fork.php",
    |opts: TestOptions| {
        run_test(opts.parallel(1), |h, _| async move {
            let body = h.get("http://example.com/double-fork.php").await.body;
            assert_eq!(body, "grandchild-alive");
        });
    }
);

// ---------------------------------------------------------------------------
// Sessions, objects, autoloader

dual_mode!(session, "session.php", |opts: TestOptions| {
    run_test(opts, |h, _| async move {
        // Cookie jar of the upstream test, done by hand.
        let resp = h.get("http://example.com/session.php").await;
        assert_eq!(resp.body, "Count: 0\n");
        let cookie = resp
            .header("Set-Cookie")
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        assert!(cookie.starts_with("PHPSESSID="), "{cookie}");

        let resp = h
            .send(TestRequest::get("http://example.com/session.php").header("Cookie", &cookie))
            .await;
        assert_eq!(resp.body, "Count: 1\n");
    });
});

dual_mode!(
    persistent_object,
    "persistent-object.php",
    |opts: TestOptions| {
        run_test(opts, |h, i| async move {
            let body = h
                .get(&format!("http://example.com/persistent-object.php?i={i}"))
                .await
                .body;
            assert_eq!(
                body,
                format!("request: {i}\nclass exists: 1\nid: obj1\nobject id: 1")
            );
        });
    }
);

dual_mode!(autoloader, "autoloader.php", |opts: TestOptions| {
    run_test(opts, |h, i| async move {
        let body = h
            .get(&format!("http://example.com/autoloader.php?i={i}"))
            .await
            .body;
        assert_eq!(body, format!("request {i}\nmy_autoloader"));
    });
});

// ---------------------------------------------------------------------------
// Logs

dual_mode!(log_error_log, "log-error_log.php", |opts: TestOptions| {
    run_test(opts, |h, i| async move {
        h.get(&format!("http://example.com/log-error_log.php?i={i}"))
            .await;
        assert!(common::logs().contains(&format!("request {i}")));
    });
});

dual_mode!(log_php_error, "log-php_error.php", |opts: TestOptions| {
    let opts = opts
        .php_ini("log_errors", "1")
        .php_ini("display_errors", "0");
    run_test(opts, |h, i| async move {
        h.get(&format!("http://example.com/log-php_error.php?i={i}"))
            .await;
        let logs = common::logs();
        assert!(
            logs.contains(&format!(r#"level=WARN msg="PHP Warning:  request {i} in "#)),
            "{logs}"
        );
    });
});

dual_mode!(
    log_frankenphp_log,
    "log-frankenphp_log.php",
    |opts: TestOptions| {
        run_test(opts, |h, i| async move {
            h.get(&format!("http://example.com/log-frankenphp_log.php?i={i}"))
                .await;
            let logs = common::logs();
            assert!(!logs.contains("some cyclic message"));
            for message in [
                r#"level=INFO msg="default level message""#.to_owned(),
                format!(r#"level=DEBUG msg="some debug message {i}" "key int"=1"#),
                format!(r#"level=INFO msg="some info message {i}" "key string"=string"#),
                format!(r#"level=WARN msg="some warn message {i}""#),
                format!(r#"level=ERROR msg="some error message {i}" err="[a v]""#),
                format!(r#"level=INFO msg="some null message {i}" 8=<nil>"#),
                format!(
                    r#"level=INFO msg="cyclic rejected {i}" err="Failed to log message: converting attrs: cannot convert a recursive array""#
                ),
                format!(r#"level=INFO msg="some shared message {i}""#),
            ] {
                assert!(logs.contains(&message), "missing {message}\n{logs}");
            }
        });
    }
);

// ---------------------------------------------------------------------------
// Errors and exit

dual_mode!(exception, "exception.php", |opts: TestOptions| {
    run_test(opts.php_ini("display_errors", "1"), |h, i| async move {
        let body = h
            .get(&format!("http://example.com/exception.php?i={i}"))
            .await
            .body;
        assert!(body.contains("hello"), "{body}");
        assert!(body.contains(&format!("Uncaught Exception: request {i}")));
    });
});

dual_mode!(negative_exit_status, "exit.php", |opts: TestOptions| {
    run_test(opts, |h, _| async move {
        assert_eq!(
            h.get("http://example.com/exit.php?status=-1").await.body,
            "exiting"
        );
    });
});

// ---------------------------------------------------------------------------
// Response streaming

dual_mode!(early_hints, "early-hints.php", |opts: TestOptions| {
    run_test(opts, |h, i| async move {
        let hints = std::sync::Arc::new(parking_lot::Mutex::new(Vec::new()));
        let mut req = TestRequest::get(&format!("http://example.com/early-hints.php?i={i}"));
        let collected = hints.clone();
        req.options.on_informational = Some(frankenphp::InformationalHook::new(
            move |status, headers| {
                collected.lock().push((status, headers.clone()));
            },
        ));
        let resp = h.send(req).await;

        let hints = hints.lock();
        assert_eq!(hints.len(), 1);
        assert_eq!(hints[0].0, StatusCode::EARLY_HINTS);
        assert_eq!(
            hints[0].1.get("Link").unwrap(),
            "</style.css>; rel=preload; as=style"
        );
        assert_eq!(hints[0].1.get("Request").unwrap(), i.to_string().as_str());

        assert_eq!(resp.header("Request"), i.to_string());
        assert_eq!(resp.header("Link"), "");
    });
});

dual_mode!(flush, "flush.php", |opts: TestOptions| {
    use http_body_util::BodyExt;
    run_test(opts, |h, i| async move {
        let response = h
            .send_streaming(TestRequest::get(&format!(
                "http://example.com/flush.php?i={i}"
            )))
            .await;
        let mut body = response.into_body();
        let mut chunks = Vec::new();
        while let Some(frame) = body.frame().await {
            if let Ok(data) = frame.unwrap().into_data() {
                chunks.push(String::from_utf8_lossy(&data).into_owned());
            }
        }
        assert_eq!(chunks, vec!["He".to_owned(), format!("llo {i}")]);
    });
});

dual_mode!(large_request, "large-request.php", |opts: TestOptions| {
    run_test(opts, |h, i| async move {
        let resp = h
            .send(TestRequest::post(
                &format!("http://example.com/large-request.php?i={i}"),
                "f".repeat(6_048_576),
            ))
            .await;
        assert!(
            resp.body
                .contains(&format!("Request body size: 6048576 ({i})")),
            "{}",
            resp.body
        );
    });
});

dual_mode!(
    flush_empty_response,
    "only-headers.php",
    |opts: TestOptions| {
        run_test(opts, |h, _| async move {
            assert_eq!(
                h.get("http://example.com/only-headers.php")
                    .await
                    .status
                    .as_u16(),
                204
            );
        });
    }
);

dual_mode!(
    reject_invalid_headers,
    "headers.php",
    |opts: TestOptions| {
        run_test(opts, |h, _| async move {
            for value in ["-1", "something"] {
                let resp = h
                    .send(
                        TestRequest::get("http://example.com/headers.php")
                            .header("Content-Length", value),
                    )
                    .await;
                assert_eq!(resp.status, StatusCode::BAD_REQUEST);
                assert!(resp.body.contains("invalid"), "{}", resp.body);
            }
        });
    }
);

#[test]
fn version() {
    let v = frankenphp::php_version();
    assert!(v.major >= 8);
    assert!(v.version_id >= 80200);
    assert!(!v.version.is_empty());
}

// ---------------------------------------------------------------------------
// Fibers and request headers

dual_mode!(fiber_no_cgo, "fiber-no-cgo.php", |opts: TestOptions| {
    run_test(opts, |h, i| async move {
        assert_eq!(
            h.get(&format!("http://example.com/fiber-no-cgo.php?i={i}"))
                .await
                .body,
            format!("Fiber {i}")
        );
    });
});

dual_mode!(fiber_basic, "fiber-basic.php", |opts: TestOptions| {
    run_test(opts, |h, i| async move {
        assert_eq!(
            h.get(&format!("http://example.com/fiber-basic.php?i={i}"))
                .await
                .body,
            format!("Fiber {i}")
        );
    });
});

dual_mode!(
    request_headers,
    "request-headers.php",
    |opts: TestOptions| {
        run_test(opts, |h, i| async move {
            let req = TestRequest::get(&format!("http://example.com/request-headers.php?i={i}"))
                .header("Content-Type", "text/plain")
                .header("Frankenphp-I", &i.to_string());
            let body = h.send(req).await.body;
            assert!(body.contains("[Content-Type] => text/plain"), "{body}");
            assert!(body.contains(&format!("[Frankenphp-I] => {i}")));
            assert!(body.contains("[Host] => example.com"));
        });
    }
);

dual_mode!(
    host_header_field,
    "host-header-field.php",
    |opts: TestOptions| {
        run_test(opts, |h, i| async move {
            // An HTTP/2 request may carry a "host" field next to :authority.
            let mut req =
                TestRequest::get(&format!("http://example.com/host-header-field.php?i={i}"));
            req.extra_host = Some("admin.example.com".to_owned());
            let body = h.send(req).await.body;
            assert_eq!(
                body,
                "HTTP_HOST: example.com, SERVER_NAME: example.com, Host: example.com"
            );
        });
    }
);

// ---------------------------------------------------------------------------
// Environment

fn test_env_output(i: usize) -> String {
    let _ = i;
    "Set MY_VAR successfully.\nMY_VAR = HelloWorld\nMY_VAR not found in $_ENV.\nMY_VAR not found in $_SERVER.\nUnset MY_VAR successfully.\nMY_VAR is unset.\nMY_VAR set to empty successfully.\nMY_VAR = \nUnset NON_EXISTING_VAR successfully.\nInvalid value was not inserted.\n".to_owned()
}

dual_mode!(env, "env/test-env.php", |opts: TestOptions| {
    run_test(
        opts.parallel(1).php_ini("variables_order", "EGPCS"),
        |h, i| async move {
            let body = h
                .get(&format!("http://example.com/env/test-env.php?var={i}"))
                .await
                .body;
            assert_eq!(body, test_env_output(i));
        },
    );
});

#[test]
fn env_is_reset_in_non_worker_mode() {
    run_test(TestOptions::default(), |h, i| async move {
        let put = h
            .get(&format!(
                "http://example.com/env/putenv.php?key=test&put={i}"
            ))
            .await
            .body;
        assert_eq!(put, format!("test={i}"), "putenv and then echo getenv");

        let get = h
            .get("http://example.com/env/putenv.php?key=test")
            .await
            .body;
        assert_eq!(get, "test=", "putenv should be reset across requests");
    });
}

#[test]
fn getenv_with_jit() {
    let opts = TestOptions::default()
        .php_ini("opcache.enable", "1")
        .php_ini("opcache.jit", "function")
        .php_ini("opcache.jit_buffer_size", "16M");
    run_test(opts, |h, _| async move {
        if h.get("http://example.com/ini.php?key=opcache.jit")
            .await
            .body
            == "opcache.jit:"
        {
            return; // OPcache is not loaded
        }
        assert_eq!(
            h.get("http://example.com/env/getenv-jit.php").await.body,
            "secret"
        );
    });
}

/// putenv() stays in the thread-local sandbox and never reaches the process environment.
#[test]
fn putenv_does_not_leak_to_os_environment() {
    const KEY: &str = "FRANKENPHP_PUTENV_LEAK";
    const SECRET: &str = "server-side-secret";
    run_test(TestOptions::default().parallel(1), |h, _| async move {
        let put = h
            .get(&format!(
                "http://example.com/env/putenv.php?key={KEY}&put={SECRET}"
            ))
            .await
            .body;
        assert_eq!(
            put,
            format!("{KEY}={SECRET}"),
            "putenv is visible to getenv within the sandbox"
        );

        assert!(
            std::env::var(KEY).unwrap_or_default().is_empty(),
            "putenv must not leak into the OS environment"
        );

        let child = std::process::Command::new("printenv")
            .arg(KEY)
            .output()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&child.stdout).trim().is_empty(),
            "child process must not inherit the putenv value"
        );
    });
}

/// putenv() in a shutdown function must not leave the next script a freed sandbox.
#[test]
fn putenv_in_shutdown_function() {
    run_test(
        TestOptions::default().parallel(1).num_threads(1),
        |h, _| async move {
            for _ in 0..3 {
                assert_eq!(
                    h.get("http://example.com/env/putenv-in-shutdown.php?put=1")
                        .await
                        .body,
                    "false"
                );
            }
        },
    );
}

#[test]
fn env_is_not_reset_in_worker_mode() {
    run_test(
        TestOptions::worker("env/remember-env.php"),
        |h, i| async move {
            let put = h
                .get(&format!(
                    "http://example.com/env/remember-env.php?index={i}"
                ))
                .await
                .body;
            assert_eq!(put, "success", "putenv and then echo getenv");

            let get = h.get("http://example.com/env/remember-env.php").await.body;
            assert_eq!(
                get, "success",
                "putenv should not be reset across worker requests"
            );
        },
    );
}

/// https://github.com/php/frankenphp/issues/1674
dual_mode!(
    prepared_env_is_visible_to_getenv,
    "env/prepared-env-getenv.php",
    |opts: TestOptions| {
        let expected_env = if opts.worker_script.is_some() {
            "NULL"
        } else {
            "'hello'"
        };
        let opts = opts
            .parallel(1)
            .php_ini("variables_order", "EGPCS")
            .request_env("FRANKENPHP_TEST_PHP_SERVER_ENV_IN_GETENV", "hello");
        run_test(opts, move |h, _| async move {
            let body = h
                .get("http://example.com/env/prepared-env-getenv.php")
                .await
                .body;
            assert_eq!(
                body,
                format!("getenv='hello'\nserver='hello'\nenv={expected_env}\n")
            );
        });
    }
);

/// $_ENV mustn't be filled with the prepared env without E in variables_order.
#[test]
fn prepared_env_is_not_in_env_without_variables_order_e() {
    let opts = TestOptions::default()
        .parallel(1)
        .php_ini("variables_order", "GPCS")
        .request_env("FRANKENPHP_TEST_PHP_SERVER_ENV_IN_GETENV", "hello");
    run_test(opts, |h, _| async move {
        let body = h
            .get("http://example.com/env/prepared-env-getenv.php")
            .await
            .body;
        assert_eq!(body, "getenv='hello'\nserver='hello'\nenv=NULL\n");
    });
}

dual_mode!(
    prepared_env_survives_putenv,
    "env/prepared-env-survives-putenv.php",
    |opts: TestOptions| {
        let opts = opts
            .parallel(1)
            .request_env("FRANKENPHP_PREPARED", "prepared_value");
        run_test(opts, |h, _| async move {
            let body = h
                .get("http://example.com/env/prepared-env-survives-putenv.php")
                .await
                .body;
            assert_eq!(
                body,
                "before='prepared_value'\nprepared='prepared_value'\nput='put_value'\n"
            );
        });
    }
);

/// https://github.com/php/frankenphp/issues/1061
#[test]
fn modifications_to_env_persist_across_requests() {
    let opts = TestOptions::worker("env/overwrite-env.php").php_ini("variables_order", "EGPCS");
    run_test(opts, |h, _| async move {
        for _ in 0..3 {
            assert_eq!(
                h.get("http://example.com/env/overwrite-env.php").await.body,
                "custom_value",
                "a var directly added to $_ENV should persist"
            );
        }
    });
}

// ---------------------------------------------------------------------------
// Uploads and streams

dual_mode!(file_upload, "file-upload.php", |opts: TestOptions| {
    run_test(opts, |h, _| async move {
        let boundary = "frankenphpboundary";
        let body = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"foo.txt\"\r\nContent-Type: application/octet-stream\r\n\r\nbar\r\n--{boundary}--\r\n"
        );
        let req = TestRequest::post("http://example.com/file-upload.php", body).header(
            "Content-Type",
            &format!("multipart/form-data; boundary={boundary}"),
        );
        let resp = h.send(req).await;
        assert!(resp.body.contains("Upload OK"), "{}", resp.body);
    });
});

/// Referenced streams survive the cleanup between worker requests.
#[test]
fn file_stream_in_worker_mode() {
    run_test(
        TestOptions::worker("file-stream.php")
            .parallel(1)
            .nb_workers(1),
        |h, _| async move {
            for word in ["word1", "word2", "word3"] {
                assert_eq!(h.get("http://example.com/file-stream.php").await.body, word);
            }
        },
    );
}

#[test]
fn url_rewriter_restarts_between_requests_worker() {
    run_test(
        TestOptions::worker("worker-url-rewriter.php")
            .parallel(1)
            .nb_workers(1),
        |h, i| async move {
            h.get(&format!(
                "http://example.com/worker-url-rewriter.php?leak={i}"
            ))
            .await;
            let body = h
                .get("http://example.com/worker-url-rewriter.php")
                .await
                .body;
            assert_eq!(
                body, "true",
                "the URL rewriter must restart in each request"
            );
        },
    );
}

// ---------------------------------------------------------------------------
// fastcgi_finish_request(), connection abort

dual_mode!(finish_request, "finish-request.php", |opts: TestOptions| {
    run_test(opts, |h, i| async move {
        let body = h.get(&format!("http://example.com/finish-request.php?i={i}")).await.body;
        assert_eq!(body, format!("This is output {i}\n"));

        // The write after frankenphp_finish_request() is discarded, not treated
        // as an aborted connection: the log line after it is still reached.
        let expected = format!("reached after finish_request {i}");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !common::logs().contains(&expected) {
            assert!(std::time::Instant::now() < deadline, "missing {expected}");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    });
});

/// Port of TestConnectionAbort. Upstream cancels the request context before
/// dispatch and relies on the request still being run by an idle thread; here
/// a request whose client is gone before a thread takes it is skipped, so the
/// client disconnects once the script started writing instead
/// (`connection_status_slow.php` waits for the disconnect to be visible).
dual_mode!(connection_abort, "connection_status_slow.php", |opts: TestOptions| {
    for finish in ["0", "1"] {
        let opts = TestOptions {
            parallel: 1,
            ..opts.clone_basic()
        };
        run_test(opts, move |h, i| async move {
            use http_body_util::BodyExt;
            let response = h
                .send_streaming(TestRequest::get(&format!(
                    "http://example.com/connection_status_slow.php?i={i}&finish={finish}"
                )))
                .await;
            drop(response.into_body().frame().await);

            let expected_status = if finish == "1" { "0" } else { "1" };
            let expected = format!("request {i}: {expected_status}");
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !common::logs().contains(&expected) {
                assert!(std::time::Instant::now() < deadline, "missing {expected}\n{}", common::logs());
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        });
    }
});

// ---------------------------------------------------------------------------
// Worker isolation

#[test]
fn session_handler_reset_worker() {
    run_test(TestOptions::worker("session-handler.php").nb_workers(1).parallel(1), |h, _| async move {
        let body = h.get("http://example.com/session-handler.php?action=set_handler_and_start&value=test1").await.body;
        assert!(body.contains("HANDLER_SET_AND_STARTED"), "{body}");
        assert!(body.contains("session.save_handler=user"));

        // The user handler of the previous request is kept: session_start() works.
        let body = h.get("http://example.com/session-handler.php?action=start_without_handler").await.body;
        assert!(body.contains("SESSION_START_RESULT=true"), "{body}");
        assert!(!body.contains("ERROR:"), "{body}");
        assert!(!body.contains("EXCEPTION:"), "{body}");
    });
}

#[test]
fn session_handler_pre_loop_preserved_worker() {
    run_test(TestOptions::worker("worker-with-session-handler.php").nb_workers(1).parallel(1), |h, _| async move {
        let body = h.get("http://example.com/worker-with-session-handler.php?action=check").await.body;
        assert!(body.contains("HANDLER_PRESERVED"), "{body}");
        assert!(body.contains("save_handler=user"));

        let body = h.get("http://example.com/worker-with-session-handler.php?action=use_session").await.body;
        assert!(body.contains("SESSION_OK"), "{body}");
        assert!(!body.contains("ERROR:") && !body.contains("EXCEPTION:"), "{body}");

        let body = h.get("http://example.com/worker-with-session-handler.php?action=check").await.body;
        assert!(body.contains("HANDLER_PRESERVED"), "{body}");
    });
}

#[test]
fn session_no_leak_between_requests_worker() {
    run_test(TestOptions::worker("session-leak.php").nb_workers(1).parallel(1), |h, _| async move {
        let body = h.get("http://example.com/session-leak.php?action=set&value=secret_A&client_id=clientA").await.body;
        assert!(body.contains("SESSION_SET") && body.contains("secret=secret_A"), "{body}");

        let body = h.get("http://example.com/session-leak.php?action=check_empty").await.body;
        assert!(body.contains("SESSION_CHECK") && body.contains("SESSION_EMPTY=true"), "{body}");
        assert!(!body.contains("secret_A"), "{body}");

        let body = h.get("http://example.com/session-leak.php?action=get").await.body;
        assert!(body.contains("SESSION_READ"), "{body}");
        assert!(body.contains("secret=NOT_FOUND") && body.contains("client_id=NOT_FOUND"), "{body}");
    });
}

#[test]
fn session_no_leak_after_exit_worker() {
    run_test(TestOptions::worker("session-leak.php").nb_workers(1).parallel(1), |h, _| async move {
        let body = h
            .get("http://example.com/session-leak.php?action=set_and_exit&value=exit_secret&client_id=exitClient")
            .await
            .body;
        assert!(body.contains("BEFORE_EXIT"), "{body}");

        // The worker restarts after exit(1).
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let body = loop {
            let body = h.get("http://example.com/session-leak.php?action=check_empty").await.body;
            if body.contains("SESSION_CHECK") {
                break body;
            }
            assert!(std::time::Instant::now() < deadline, "worker did not restart in time");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        };
        assert!(body.contains("SESSION_EMPTY=true"), "{body}");
        assert!(!body.contains("exit_secret"), "{body}");

        let body = h.get("http://example.com/session-leak.php?action=get").await.body;
        assert!(body.contains("SESSION_READ") && body.contains("secret=NOT_FOUND"), "{body}");
    });
}

#[test]
fn previous_request_code_does_not_write_to_next_client_worker() {
    for variables_order in ["GPCS", "EGPCS"] {
        let opts = TestOptions::worker("worker-cross-request-output.php")
            .nb_workers(1)
            .parallel(1)
            .php_ini("variables_order", variables_order);
        run_test(opts, |h, _| async move {
            let get = |q: &'static str| {
                let h = h.clone();
                async move { h.get(&format!("http://example.com/worker-cross-request-output.php{q}")).await.body }
            };

            assert_eq!(get("?session=alice").await, "done\n");
            assert_eq!(get("").await, "done\n");
            assert_eq!(get("?tenant=erin").await, "done\nwrite tenant: erin\n");
            // Objects stored in superglobals are destroyed before the next request starts.
            assert_eq!(get("?superglobals").await, "done\n");
            assert_eq!(
                get("?destroyed").await,
                "destroyed: cookie,files,get,post,request,server\nsession: unset\nenv: env\ndone\ndestroyed env\n"
            );
            // $_SESSION set between two requests is released before the next one.
            assert_eq!(get("?between=dave").await, "done\n");
            assert_eq!(get("?destroyed").await, "destroyed: dave\nsession: unset\nenv: none\ndone\n");
            // An exception thrown while releasing superglobals never reaches the next client.
            assert_eq!(get("?throw=frank").await, "done\n");
            assert_eq!(get("").await, "done\n");
            // A destructor can put data back into superglobals that were already released.
            assert_eq!(get("?move=gina").await, "done\n");
            assert_eq!(get("?destroyed").await, "destroyed: moved gina\nsession: unset\nenv: none\ndone\n");
        });
    }
}

// ---------------------------------------------------------------------------
// OPcache preload, validation, memory limits

dual_mode!(opcache_preload, "preload-check.php", |opts: TestOptions| {
    let user = std::env::var("USER").unwrap_or_else(|_| "root".into());
    let opts = opts
        .worker_env("TEST", "123")
        .php_ini("opcache.enable", "1")
        .php_ini("opcache.preload", &testdata("preload.php"))
        .php_ini("opcache.preload_user", &user);
    run_test(opts, |h, _| async move {
        if h.get("http://example.com/ini.php?key=opcache.enable").await.body == "opcache.enable:" {
            return; // OPcache is not loaded
        }
        assert_eq!(h.get("http://example.com/preload-check.php").await.body, "I am preloaded");
    });
});

/// validate() reports what init() would refuse, without starting anything.
#[test]
fn validate_reports_declaration_errors() {
    use frankenphp::{Config, MaxThreads, Server, WorkerConfig, validate};

    let workers = |list: Vec<WorkerConfig>| Config {
        workers: list,
        ..Default::default()
    };

    assert!(validate(&Config {
        num_threads: Some(2),
        workers: vec![WorkerConfig::new(testdata("worker.php")).name("worker").num(1)],
        ..Default::default()
    })
    .is_ok());

    let err = validate(&workers(vec![WorkerConfig::new(testdata("not-a-worker.php")).name("worker").num(1)]))
        .unwrap_err()
        .to_string();
    assert!(err.contains("not found") || err.contains("invalid"), "{err}");

    let err = validate(&workers(vec![
        WorkerConfig::new(testdata("worker.php")).name("same").num(1),
        WorkerConfig::new(testdata("index.php")).name("same").num(1),
    ]))
    .unwrap_err()
    .to_string();
    assert!(err.contains("two workers cannot have the same name"), "{err}");

    let err = validate(&workers(vec![
        WorkerConfig::new(testdata("worker.php")).name("one").num(1),
        WorkerConfig::new(testdata("worker.php")).name("two").num(1),
    ]))
    .unwrap_err()
    .to_string();
    assert!(err.contains("two global workers cannot have the same filename"), "{err}");

    let server = Server::new(common::testdata_dir().to_string_lossy().into_owned()).unwrap();
    let err = validate(&workers(vec![
        WorkerConfig::new(testdata("worker.php")).name("one").num(1).server(&server),
        WorkerConfig::new(testdata("worker.php")).name("two").num(1).server(&server),
    ]))
    .unwrap_err()
    .to_string();
    assert!(err.contains("two workers in a server cannot have the same filename"), "{err}");

    assert!(validate(&workers(vec![
        WorkerConfig::new(testdata("worker.php")).name("one").num(1).server(&server),
        WorkerConfig::new(testdata("worker.php")).name("two").num(1).server(&server).matcher(|_| true),
    ]))
    .is_ok());

    let err = validate(&Config {
        num_threads: Some(2),
        max_threads: MaxThreads::Count(1),
        ..Default::default()
    })
    .unwrap_err()
    .to_string();
    assert!(err.contains("max_threads"), "{err}");
}

dual_mode!(out_of_memory, "out-of-memory.php", |opts: TestOptions| {
    let opts = opts.nb_workers(1).parallel(1).num_threads(2).php_ini("memory_limit", "8M");
    run_test(opts, |h, _| async move {
        let hard_limit = h.get("http://example.com/out-of-memory.php?hard_limit").await.body == "true";

        let body = h.get("http://example.com/out-of-memory.php?exhaust").await.body;
        assert!(body.contains("Allowed memory size of 8388608 bytes exhausted"), "{body}");
        assert_eq!(h.get("http://example.com/out-of-memory.php").await.body, "ok");

        // Upstream also sends a 3 MiB query string to make the $_GET copies
        // cross memory_limit; the http crate limits URIs to 64 KiB, so that
        // step is not reproducible here.
        let _ = hard_limit;
        assert!(!common::logs().contains("Restarting unhealthy thread"));
    });
});

#[test]
fn out_of_memory_during_request_startup() {
    let opts = TestOptions::default()
        .parallel(1)
        .num_threads(1)
        .request_env("FOO", "bar")
        .php_ini("memory_limit", "8M")
        .php_ini("post_max_size", "16M")
        .php_ini("display_errors", "0");
    run_test(opts, |h, _| async move {
        for _ in 0..5 {
            let req = TestRequest::post("http://example.com/out-of-memory.php", format!("a={}", "a".repeat(5 << 20)))
                .header("Content-Type", "application/x-www-form-urlencoded");
            assert_eq!(h.send(req).await.status, StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(h.get("http://example.com/out-of-memory.php").await.body, "ok");
        }
    });
    assert!(!common::logs().contains("Restarting unhealthy thread"));
}

/// Port of FuzzRequest with its seed corpus.
#[test]
fn request_fuzz_seeds() {
    run_test(TestOptions::worker("request-headers.php").parallel(1), |h, _| async move {
        for fuzzed in ["hello world", "😀😅🙃🤩🥲🤪😘😇😉🐘🧟"] {
            let encoded: String =
                percent_encoding::utf8_percent_encode(fuzzed, percent_encoding::NON_ALPHANUMERIC).to_string();
            let req = TestRequest::get(&format!("http://example.com/server-variable.php/{encoded}?test={encoded}"))
                .header("Fuzzed", fuzzed)
                .header("Content-Type", fuzzed);
            let body = h.send(req).await.body;
            assert!(body.contains(&format!("[PATH_INFO] => /{fuzzed}")), "{body}");
            assert!(body.contains(&format!("[PATH_TRANSLATED] => {}", testdata(fuzzed))));
            assert!(body.contains(&format!("[CONTENT_TYPE] => {fuzzed}")));
            assert!(body.contains(&format!("[HTTP_FUZZED] => {fuzzed}")));
        }

        // Paths containing NUL bytes are refused.
        let resp = h.get("http://example.com/server-variable.php/%00?test=a").await;
        assert_eq!(resp.status, StatusCode::BAD_REQUEST);
        assert!(resp.body.contains("invalid request path"));
    });
}
