//! End-to-end tests of the hub endpoints, without the PHP runtime.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use frankenphp::{MercureUpdate, SharedMercureHub};
use frankenphp_mercure::{AUTHORIZATION_DETAIL_TYPE, Config, Hub, JwtConfig, MercureBody};
use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde_json::{Value, json};

const HUB: &str = "https://example.com/.well-known/mercure";
const PUBLISHER_KEY: &str = "publisher-secret";
const SUBSCRIBER_KEY: &str = "subscriber-secret";
const RSA_PRIVATE: &str = include_str!("fixtures/rsa_private.pem");
const RSA_PUBLIC: &str = include_str!("fixtures/rsa_public.pem");

fn config() -> Config {
    Config {
        publisher_jwt: Some(JwtConfig::new(PUBLISHER_KEY, "HS256")),
        subscriber_jwt: Some(JwtConfig::new(SUBSCRIBER_KEY, "HS256")),
        resource_identifier: Some(HUB.to_owned()),
        history_size: 100,
        heartbeat: Some(Duration::from_millis(100)),
        ..Config::default()
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn claims(actions: &[&str], topics: Value) -> Value {
    json!({
        "iss": "https://localhost",
        "aud": HUB,
        "sub": "client",
        "client_id": "https://localhost",
        "iat": now(),
        "jti": "jti",
        "exp": now() + 3600,
        "authorization_details": [{
            "type": AUTHORIZATION_DETAIL_TYPE,
            "actions": actions,
            "topics": topics,
        }],
    })
}

fn token(key: &EncodingKey, alg: Algorithm, claims: &Value) -> String {
    let mut header = Header::new(alg);
    header.typ = Some("at+jwt".into());
    jsonwebtoken::encode(&header, claims, key).unwrap()
}

fn hs(secret: &str, claims: &Value) -> String {
    token(
        &EncodingKey::from_secret(secret.as_bytes()),
        Algorithm::HS256,
        claims,
    )
}

fn get(query: &str) -> http::request::Builder {
    Request::get(format!("/.well-known/mercure?{query}"))
}

fn empty(builder: http::request::Builder) -> Request<Full<Bytes>> {
    builder.body(Full::new(Bytes::new())).unwrap()
}

fn post(token: Option<&str>, body: &str) -> Request<Full<Bytes>> {
    let mut builder = Request::post("/.well-known/mercure")
        .header("content-type", "application/x-www-form-urlencoded");
    if let Some(token) = token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    builder
        .body(Full::new(Bytes::from(body.to_owned())))
        .unwrap()
}

async fn text(response: Response<MercureBody>) -> String {
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8(bytes.to_vec()).unwrap()
}

/// Reads frames until `needle` appears in the accumulated stream.
async fn read_until(body: &mut MercureBody, needle: &str) -> String {
    let mut out = String::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !out.contains(needle) {
            let frame = body.frame().await.expect("stream ended").unwrap();
            out.push_str(std::str::from_utf8(frame.data_ref().unwrap()).unwrap());
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {needle:?}, got {out:?}"));
    out
}

async fn wait_for_subscribers(hub: &Hub, count: usize) {
    for _ in 0..200 {
        if hub.subscriber_count() == count {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!(
        "expected {count} subscribers, got {}",
        hub.subscriber_count()
    );
}

#[tokio::test]
async fn subscribe_and_receive_updates_published_from_a_php_like_thread() {
    let hub = Hub::new(Config {
        anonymous: true,
        ..config()
    })
    .unwrap();

    let response = hub
        .handle(empty(get("match=https%3A%2F%2Fexample.com%2Fbooks%2F1")))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    assert_eq!(response.headers()["incremental"], "?1");
    assert!(response.headers().get("mercure-last-event-id").is_none());
    let mut body = response.into_body();

    // mercure_publish() runs on a PHP thread, outside of the tokio runtime.
    let shared: SharedMercureHub = Arc::new(hub.clone());
    std::thread::spawn(move || {
        for (i, (topic, data)) in [
            ("https://example.com/books/2", "ignored"),
            ("https://example.com/books/1", "line1\nline2"),
        ]
        .into_iter()
        .enumerate()
        {
            shared
                .publish(&MercureUpdate {
                    topics: vec![topic.into()],
                    data: data.into(),
                    private: false,
                    id: format!("event-{i}"),
                    event_type: "update".into(),
                    retry: 2000,
                })
                .unwrap();
        }
        shared
            .publish(&MercureUpdate {
                topics: vec!["https://example.com/books/1".into()],
                data: "secret".into(),
                private: true,
                id: "private-1".into(),
                event_type: String::new(),
                retry: 0,
            })
            .unwrap();
    })
    .join()
    .unwrap();

    let out = read_until(&mut body, "id: event-1\n\n").await;
    assert!(out.starts_with(":\n"), "{out:?}");
    assert!(
        out.contains("event: update\nretry: 2000\ndata: line1\ndata: line2\nid: event-1\n\n"),
        "{out:?}"
    );
    assert!(!out.contains("ignored"));
    // The private update isn't delivered to an anonymous subscriber; a heartbeat comes instead.
    let rest = read_until(&mut body, ":\n").await;
    assert!(!rest.contains("secret"), "{rest:?}");

    drop(body);
    wait_for_subscribers(&hub, 0).await;
}

#[tokio::test]
async fn private_updates_need_a_subscribe_grant() {
    let hub = Hub::new(config()).unwrap();

    // Not anonymous: a token is required.
    let response = hub.handle(empty(get("match=*"))).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(response.headers()["www-authenticate"], "Bearer");

    let jwt = hs(
        SUBSCRIBER_KEY,
        &claims(
            &["subscribe"],
            json!([{"match": "https://example.com/users/42/*", "match_type": "urlpattern"}]),
        ),
    );
    let cookie = format!("__Secure-mercure_access_token={jwt}");
    let response = hub
        .handle(empty(
            get("match_urlpattern=https://example.com/books/:id").header("cookie", cookie),
        ))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body();
    wait_for_subscribers(&hub, 1).await;

    let publisher = hs(
        PUBLISHER_KEY,
        &claims(&["publish"], json!([{"match": "*"}])),
    );
    for form in [
        "topic=https://example.com/books/1&data=not-for-you&private=on",
        "topic=https://example.com/books/1&topic=https://example.com/users/42/books/1&data=for-you&private",
        "topic=https://example.com/books/1&data=public",
    ] {
        let response = hub.handle(post(Some(&publisher), form)).await;
        assert_eq!(response.status(), StatusCode::OK);
    }

    let out = read_until(&mut body, "data: public").await;
    assert!(out.contains("data: for-you"));
    assert!(!out.contains("not-for-you"));

    // A token signed with the publisher key isn't a subscriber token.
    let response = hub
        .handle(empty(
            get("match=*").header("authorization", format!("Bearer {publisher}")),
        ))
        .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        response.headers()["www-authenticate"],
        "Bearer error=\"invalid_token\""
    );
}

#[tokio::test]
async fn http_publish_authorization() {
    let hub = Hub::new(config()).unwrap();
    let grant = |topics: Value| hs(PUBLISHER_KEY, &claims(&["publish"], topics));

    let response = hub
        .handle(post(None, "topic=https://example.com/a&data=x"))
        .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let wrong_key = hs("wrong", &claims(&["publish"], json!([{"match": "*"}])));
    let response = hub
        .handle(post(Some(&wrong_key), "topic=https://example.com/a"))
        .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        response.headers()["www-authenticate"],
        "Bearer error=\"invalid_token\""
    );

    let mut expired = claims(&["publish"], json!([{"match": "*"}]));
    expired["exp"] = json!(now() - 1);
    let response = hub
        .handle(post(
            Some(&hs(PUBLISHER_KEY, &expired)),
            "topic=https://example.com/a",
        ))
        .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let subscribe_only = hs(
        PUBLISHER_KEY,
        &claims(&["subscribe"], json!([{"match": "*"}])),
    );
    let response = hub
        .handle(post(Some(&subscribe_only), "topic=https://example.com/a"))
        .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        response.headers()["www-authenticate"],
        "Bearer error=\"insufficient_scope\""
    );

    // Every topic must be granted.
    let partial = grant(json!([{"match": "https://example.com/a"}]));
    let response = hub
        .handle(post(
            Some(&partial),
            "topic=https://example.com/a&topic=https://example.com/b",
        ))
        .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    let response = hub
        .handle(post(
            Some(&partial),
            "topic=https://example.com/a&data=x&id=my-id",
        ))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()["content-type"],
        "text/plain; charset=utf-8"
    );
    assert_eq!(text(response).await, "my-id");

    let all = grant(json!([{"match": "*"}]));
    let response = hub
        .handle(post(Some(&all), "topic=https://example.com/a&data=x"))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(text(response).await.starts_with("urn:uuid:"));

    for invalid in [
        "data=no-topic",
        "topic=*",
        "topic=/.well-known/mercure/subscriptions",
        "topic=a&id=%23frag",
        "topic=a&id=earliest",
        "topic=a&type=mercure",
        "topic=a&retry=-1",
        "topic=a&data=%FF",
    ] {
        let response = hub.handle(post(Some(&all), invalid)).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{invalid}");
    }

    let response = hub
        .handle(
            Request::post("/.well-known/mercure")
                .header("authorization", format!("Bearer {all}"))
                .header("content-type", "application/json")
                .body(Full::new(Bytes::from_static(b"{}")))
                .unwrap(),
        )
        .await;
    assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
}

#[tokio::test]
async fn rs256_publisher_tokens() {
    let hub = Hub::new(Config {
        publisher_jwt: Some(JwtConfig::new(RSA_PUBLIC, "RS256")),
        ..config()
    })
    .unwrap();
    let key = EncodingKey::from_rsa_pem(RSA_PRIVATE.as_bytes()).unwrap();
    let jwt = token(
        &key,
        Algorithm::RS256,
        &claims(&["publish"], json!([{"match": "*"}])),
    );
    let response = hub.handle(post(Some(&jwt), "topic=a&data=x")).await;
    assert_eq!(response.status(), StatusCode::OK);

    // An HMAC token signed with the public key must not pass (algorithm confusion).
    let confused = hs(RSA_PUBLIC, &claims(&["publish"], json!([{"match": "*"}])));
    let response = hub.handle(post(Some(&confused), "topic=a&data=x")).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn last_event_id_reconciliation() {
    let hub = Hub::new(Config {
        anonymous: true,
        ..config()
    })
    .unwrap();
    let publisher = hs(
        PUBLISHER_KEY,
        &claims(&["publish"], json!([{"match": "*"}])),
    );
    for i in 1..=3 {
        let response = hub
            .handle(post(
                Some(&publisher),
                &format!("topic=t&data=d{i}&id=e{i}"),
            ))
            .await;
        assert_eq!(response.status(), StatusCode::OK);
    }

    let response = hub
        .handle(empty(get("match=t").header("last-event-id", "e1")))
        .await;
    assert_eq!(response.headers()["mercure-last-event-id"], "e1");
    let out = read_until(&mut response.into_body(), "id: e3").await;
    assert!(out.contains("data: d2") && !out.contains("data: d1"));

    // The query parameter works on the first connection; the header wins.
    let response = hub
        .handle(empty(
            get("match=t&last_event_id=e1").header("last-event-id", "e2"),
        ))
        .await;
    assert_eq!(response.headers()["mercure-last-event-id"], "e2");

    let response = hub
        .handle(empty(get("match=t&last_event_id=unknown")))
        .await;
    assert_eq!(response.headers()["mercure-last-event-id"], "earliest");

    let response = hub
        .handle(empty(get("match=t&last_event_id=earliest")))
        .await;
    assert_eq!(response.headers()["mercure-last-event-id"], "earliest");
    let out = read_until(&mut response.into_body(), "id: e3").await;
    assert!(out.contains("data: d1"));
}

#[tokio::test]
async fn subscription_request_validation() {
    let hub = Hub::new(Config {
        anonymous: true,
        ..config()
    })
    .unwrap();
    for query in [
        "",
        "other=1",
        "match_regex=foo",
        "Matcher=foo",
        "match_urlpattern=https://example.com/(a%2B)%2B",
        "match=a%00b",
        "topic=legacy",
    ] {
        let response = hub.handle(empty(get(query))).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{query}");
    }
    let response = hub
        .handle(empty(get("match=a").header("accept", "application/json")))
        .await;
    assert_eq!(response.status(), StatusCode::NOT_ACCEPTABLE);

    let response = hub.handle(empty(Request::get("/other?match=a"))).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn legacy_protocol_compatibility() {
    let hub = Hub::new(Config {
        protocol_version_compatibility: Some(8),
        ..config()
    })
    .unwrap();
    let mut header = Header::new(Algorithm::HS256);
    header.typ = Some("JWT".into());
    let jwt = jsonwebtoken::encode(
        &header,
        &json!({"mercure": {"subscribe": ["https://example.com/books/{id}"]}}),
        &EncodingKey::from_secret(SUBSCRIBER_KEY.as_bytes()),
    )
    .unwrap();
    let response = hub
        .handle(empty(
            get("topic=https://example.com/books/{id}&lastEventID=earliest")
                .header("cookie", format!("mercureAuthorization={jwt}")),
        ))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["last-event-id"], "earliest");
    let mut body = response.into_body();
    wait_for_subscribers(&hub, 1).await;

    let legacy_publisher = jsonwebtoken::encode(
        &header,
        &json!({"mercure": {"publish": ["*"]}}),
        &EncodingKey::from_secret(PUBLISHER_KEY.as_bytes()),
    )
    .unwrap();
    let response = hub
        .handle(post(
            Some(&legacy_publisher),
            "topic=https://example.com/books/7&data=legacy&private=on",
        ))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    read_until(&mut body, "data: legacy").await;
}

#[tokio::test]
async fn cors_and_publish_origins() {
    let hub = Hub::new(Config {
        anonymous: true,
        cors_origins: vec!["https://app.example".into()],
        publish_origins: vec!["https://app.example".into()],
        ..config()
    })
    .unwrap();

    let response = hub
        .handle(empty(
            Request::options("/.well-known/mercure").header("origin", "https://app.example"),
        ))
        .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        response.headers()["access-control-allow-origin"],
        "https://app.example"
    );
    assert_eq!(
        response.headers()["access-control-allow-credentials"],
        "true"
    );

    let response = hub
        .handle(empty(
            get("match=a").header("origin", "https://evil.example"),
        ))
        .await;
    assert!(
        response
            .headers()
            .get("access-control-allow-origin")
            .is_none()
    );

    // Publishing with the cookie requires an allowed origin.
    let jwt = hs(
        PUBLISHER_KEY,
        &claims(&["publish"], json!([{"match": "*"}])),
    );
    let cookie_post = |origin: &str| {
        Request::post("/.well-known/mercure")
            .header("content-type", "application/x-www-form-urlencoded")
            .header("cookie", format!("__Secure-mercure_access_token={jwt}"))
            .header("origin", origin)
            .body(Full::new(Bytes::from_static(b"topic=a")))
            .unwrap()
    };
    assert_eq!(
        hub.handle(cookie_post("https://evil.example"))
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        hub.handle(cookie_post("https://app.example"))
            .await
            .status(),
        StatusCode::OK
    );
}

#[tokio::test]
async fn publishing_disabled_without_publisher_key() {
    let hub = Hub::new(Config {
        publisher_jwt: None,
        anonymous: true,
        ..config()
    })
    .unwrap();
    let response = hub.handle(post(Some("x"), "topic=a")).await;
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    // In-process publication still works.
    assert!(hub.publish_json("a", &json!({"ok": true})).is_ok());
}

#[tokio::test]
async fn slow_subscriber_is_disconnected() {
    let hub = Hub::new(Config {
        anonymous: true,
        subscriber_buffer: 4,
        heartbeat: None,
        ..config()
    })
    .unwrap();
    let response = hub.handle(empty(get("match=*"))).await;
    let mut body = response.into_body();
    for i in 0..10 {
        hub.publish_json("t", &i).unwrap();
    }
    assert_eq!(hub.subscriber_count(), 0);
    // The buffered events are delivered, then the stream ends.
    let mut frames = 0;
    while let Some(frame) = body.frame().await {
        frame.unwrap();
        frames += 1;
    }
    assert_eq!(frames, 1 + 4);
}

#[tokio::test]
async fn token_expiry_closes_the_stream() {
    let hub = Hub::new(Config {
        heartbeat: None,
        ..config()
    })
    .unwrap();
    let mut c = claims(&["subscribe"], json!([{"match": "*"}]));
    c["exp"] = json!(now() + 1);
    let jwt = hs(SUBSCRIBER_KEY, &c);
    let response = hub
        .handle(empty(
            get("match=*").header("authorization", format!("Bearer {jwt}")),
        ))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body();
    let ended = tokio::time::timeout(Duration::from_secs(5), async {
        while body.frame().await.is_some() {}
    })
    .await;
    assert!(ended.is_ok());
}
