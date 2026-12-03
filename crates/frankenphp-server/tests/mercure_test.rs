//! The built-in Mercure hub and hot reload, ports of upstream
//! `caddy/mercure_test.go` and `caddy/hotreload_test.go`.

mod common;

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use common::*;

const PUBLISHER_KEY: &str = "publisher-secret-publisher-secret";
const SUBSCRIBER_KEY: &str = "subscriber-secret-subscriber-secret";
const TOPIC: &str = "https://example.com/books/1";

fn fixtures() -> String {
    format!("{}/tests/fixtures/mercure", env!("CARGO_MANIFEST_DIR"))
}

fn mercure_toml(extra: &str) -> String {
    format!(
        r#"
        [mercure]
        anonymous = true
        publisher_jwt = {{ key = "{PUBLISHER_KEY}" }}
        subscriber_jwt = {{ key = "{SUBSCRIBER_KEY}", alg = "HS256" }}
        heartbeat = "200ms"
        {extra}
        "#
    )
}

fn site_toml(root: &str, extra: &str) -> String {
    format!("[[site]]\nlisten = [\"127.0.0.1:0\"]\nroot = \"{root}\"\n{extra}\n")
}

fn query_escape(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// An open subscription; reads the event stream as text.
struct Subscription {
    response: reqwest::Response,
    received: String,
}

impl Subscription {
    async fn open(server: &TestServer, site: usize, topic: &str) -> Self {
        let url = server.url(
            site,
            &format!("/.well-known/mercure?match={}", query_escape(topic)),
        );
        let response = server
            .client
            .get(&url)
            .header("Accept-Encoding", "gzip, br, zstd")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "GET {url}");
        assert_eq!(response.headers()["content-type"], "text/event-stream");
        assert!(
            response.headers().get("content-encoding").is_none(),
            "hub responses must not be compressed"
        );
        Self {
            response,
            received: String::new(),
        }
    }

    /// Reads until the received text contains `needle`; false on timeout or end of stream.
    async fn wait_for(&mut self, needle: &str, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while !self.received.contains(needle) {
            let left = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(left, self.response.chunk()).await {
                Ok(Ok(Some(chunk))) => self.received.push_str(&String::from_utf8_lossy(&chunk)),
                _ => return false,
            }
        }
        true
    }

    /// Whether the server ends the stream within `timeout`.
    async fn ends_within(&mut self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(left, self.response.chunk()).await {
                Ok(Ok(Some(_))) => continue,
                Ok(Ok(None)) | Ok(Err(_)) => return true,
                Err(_) => return false,
            }
        }
    }
}

fn publisher_token(audience: &str) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let claims = serde_json::json!({
        "iss": "https://localhost",
        "aud": audience,
        "sub": "test",
        "client_id": "https://localhost",
        "iat": now,
        "jti": "jti",
        "exp": now + 3600,
        "authorization_details": [{
            "type": frankenphp_mercure::AUTHORIZATION_DETAIL_TYPE,
            "actions": ["publish"],
            "topics": [{ "match": TOPIC }],
        }],
    });
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256);
    header.typ = Some("at+jwt".into());
    jsonwebtoken::encode(
        &header,
        &claims,
        &jsonwebtoken::EncodingKey::from_secret(PUBLISHER_KEY.as_bytes()),
    )
    .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn test_mercure_publish_reaches_subscribers() {
    let server = start(&format!(
        "{}{}{}",
        mercure_toml(""),
        site_toml(&fixtures(), ""),
        site_toml(&fixtures(), "mercure = false"),
    ))
    .await;

    let mut subscription = Subscription::open(&server, 0, TOPIC).await;

    // mercure_publish() from PHP uses the hub of the configuration.
    let (status, id) = server.get(&server.url(0, "/publish.php")).await;
    assert_eq!(status, 200);
    assert!(id.starts_with("urn:uuid:"), "{id}");
    assert!(
        subscription
            .wait_for("data: from php", Duration::from_secs(10))
            .await,
        "{}",
        subscription.received
    );
    assert!(subscription.received.contains(&format!("id: {id}")));

    // Publishing over HTTP: the audience is the hub URL with the plain HTTP scheme.
    let hub_url = server.url(0, "/.well-known/mercure");
    let response = server
        .client
        .post(&hub_url)
        .bearer_auth(publisher_token(&hub_url))
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(format!("topic={}&data=from+http", query_escape(TOPIC)))
        .send()
        .await
        .unwrap();
    let www = format!("{:?}", response.headers().get("www-authenticate"));
    assert_eq!(
        (response.status().as_u16(), www.as_str()),
        (200, "None"),
        "{}",
        response.text().await.unwrap_or_default()
    );
    assert!(
        subscription
            .wait_for("data: from http", Duration::from_secs(10))
            .await,
        "{}",
        subscription.received
    );

    // Without a token, publishing is refused.
    let response = server
        .client
        .post(&hub_url)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(format!("topic={}&data=x", query_escape(TOPIC)))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 401);

    // The second site doesn't mount the hub: the path reaches the file server.
    server
        .assert_get(&server.url(1, "/.well-known/mercure"), 404, "")
        .await;

    drop(subscription);
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_mercure_subscriptions_end_on_shutdown_and_hub_change() {
    let mercure = mercure_toml("");
    let site = site_toml(&fixtures(), "");
    let server = start(&format!("{mercure}{site}")).await;
    let reload_config = |mercure: &str| {
        frankenphp_server::Config::from_toml_str(&format!(
            "{mercure}{site}\n[admin]\nlisten = \"127.0.0.1:0\"\n"
        ))
        .unwrap()
    };

    // An unchanged [mercure] table keeps the hub and its subscribers.
    let mut subscription = Subscription::open(&server, 0, TOPIC).await;
    server.app().reload(reload_config(&mercure)).await.unwrap();
    let (status, _) = server
        .get(&server.url(0, "/publish.php?data=after+reload"))
        .await;
    assert_eq!(status, 200);
    assert!(
        subscription
            .wait_for("data: after reload", Duration::from_secs(10))
            .await,
        "{}",
        subscription.received
    );

    // A different hub ends the subscriptions of the previous one.
    server
        .app()
        .reload(reload_config(&mercure_toml("history_size = 10")))
        .await
        .unwrap();
    assert!(subscription.ends_within(Duration::from_secs(5)).await);

    // Shutting down ends the open subscriptions instead of waiting for the grace period.
    let mut subscription = Subscription::open(&server, 0, TOPIC).await;
    let started = Instant::now();
    let ((), ended) = tokio::join!(
        server.stop(),
        subscription.ends_within(Duration::from_secs(5))
    );
    assert!(ended);
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[tokio::test(flavor = "multi_thread")]
async fn test_hot_reload() {
    const TOPIC: &str = "https://frankenphp.dev/hot-reload/test";

    let dir = tempdir().canonicalize().unwrap();
    let index = dir.join("index.php");
    std::fs::write(&index, "<?=$_SERVER['FRANKENPHP_HOT_RELOAD'];").unwrap();
    let server = start(&format!(
        "{}{}",
        mercure_toml(""),
        site_toml(
            &dir.to_string_lossy(),
            &format!(
                "hot_reload = {{ topic = \"{TOPIC}\", watch = [\"{}/*.php\"] }}",
                dir.display()
            )
        ),
    ))
    .await;

    let mut subscription = Subscription::open(&server, 0, TOPIC).await;
    // The watcher starts asynchronously: change the file until an event arrives,
    // leaving more time between writes than the debounce interval.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        std::fs::write(&index, "<?=$_SERVER['FRANKENPHP_HOT_RELOAD'];").unwrap();
        if subscription
            .wait_for("index.php", Duration::from_millis(250))
            .await
        {
            break;
        }
        assert!(Instant::now() < deadline, "no hot reload event");
    }
    let data = subscription
        .received
        .lines()
        .find_map(|l| l.strip_prefix("data: "))
        .expect("an event");
    let paths: Vec<String> = serde_json::from_str(data).unwrap();
    assert!(paths.iter().any(|p| p.ends_with("index.php")), "{paths:?}");
    drop(subscription);

    server
        .assert_get(
            &server.url(0, "/index.php"),
            200,
            &format!("/.well-known/mercure?match={}", query_escape(TOPIC)),
        )
        .await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_hot_reload_default_topic_and_requirements() {
    let server = start(&format!(
        "{}{}",
        mercure_toml(""),
        site_toml(&fixtures(), "hot_reload = true"),
    ))
    .await;
    let (status, body) = server.get(&server.url(0, "/hot-reload-url.php")).await;
    assert_eq!(status, 200);
    let prefix = "/.well-known/mercure?match=https%3A%2F%2Ffrankenphp.dev%2Fhot-reload%2F";
    let hash = body
        .strip_prefix(prefix)
        .unwrap_or_else(|| panic!("{body}"));
    assert_eq!(hash.len(), 16, "{body}");
    assert!(hash.chars().all(|c| c.is_ascii_hexdigit()), "{body}");
    server.stop().await;

    let err = match try_start(&site_toml(&fixtures(), "hot_reload = [\"*.php\"]")).await {
        Ok(_) => panic!("hot reload without a hub must be rejected"),
        Err(e) => e.to_string(),
    };
    assert!(err.contains("no Mercure hub configured"), "{err}");

    let err = match try_start(&format!(
        "{}{}",
        mercure_toml(""),
        site_toml(&fixtures(), "mercure = false\nhot_reload = true")
    ))
    .await
    {
        Ok(_) => panic!("hot reload on a site without the hub must be rejected"),
        Err(e) => e.to_string(),
    };
    assert!(err.contains("no Mercure hub configured"), "{err}");
}
