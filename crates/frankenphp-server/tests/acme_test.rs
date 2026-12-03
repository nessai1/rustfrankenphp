//! Automatic HTTPS wiring: certificates from the ACME cache directory and the
//! HTTP to HTTPS redirect listener.
//!
//! Live issuance is not exercised: it needs a reachable ACME server (such as
//! pebble) able to connect back to the listener. The certificate is placed
//! in the cache the way the certificate manager stores issued ones, with a
//! validity that doesn't trigger a renewal.

mod common;

use std::time::{Duration, Instant};

use common::*;

const DOMAIN: &str = "acme.test";
/// Never contacted: the cached certificate is valid for years.
const DIRECTORY: &str = "https://127.0.0.1:9/directory";

/// Name of the cached certificate of `domains` in rustls-acme's `DirCache`.
fn cached_cert_file_name(domains: &[&str], directory_url: &str) -> String {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    for domain in domains {
        ctx.update(domain.as_bytes());
        ctx.update(&[0]);
    }
    ctx.update(directory_url.as_bytes());
    format!("cached_cert_{}", base64_url(ctx.finish().as_ref()))
}

/// Unpadded URL-safe base64.
fn base64_url(bytes: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, b)| n | (u32::from(*b) << (16 - 8 * i)));
        for i in 0..=chunk.len() {
            out.push(ALPHABET[(n >> (18 - 6 * i)) as usize & 63] as char);
        }
    }
    out
}

/// A CA and a certificate for `DOMAIN` it signed, in the cache format:
/// private key, then the chain.
fn certificate() -> (String, String) {
    let ca_key = rcgen::KeyPair::generate().unwrap();
    let mut ca_params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    ca_params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "Test CA");
    let ca = ca_params.self_signed(&ca_key).unwrap();

    let key = rcgen::KeyPair::generate().unwrap();
    let mut params = rcgen::CertificateParams::new(vec![DOMAIN.to_owned()]).unwrap();
    params.not_before = rcgen::date_time_ymd(2020, 1, 1);
    params.not_after = rcgen::date_time_ymd(2100, 1, 1);
    let cert = params.signed_by(&key, &ca, &ca_key).unwrap();

    let cached = [key.serialize_pem(), cert.pem(), ca.pem()].join("\n");
    (cached, ca.pem())
}

#[test]
fn test_cache_file_name_encoding() {
    assert_eq!(base64_url(b"\xfb\xff"), "-_8");
    assert_eq!(base64_url(b"abc"), "YWJj");
    assert!(cached_cert_file_name(&[DOMAIN], DIRECTORY).starts_with("cached_cert_"));
}

#[tokio::test(flavor = "multi_thread")]
async fn test_acme_certificate_from_cache_and_https_redirect() {
    let cache = tempdir();
    let (cached, ca) = certificate();
    std::fs::write(
        cache.join(cached_cert_file_name(&[DOMAIN], DIRECTORY)),
        cached,
    )
    .unwrap();
    // The redirect listener needs a fixed port: pick a free one, and retry if
    // another process takes it between the probe and the server's bind.
    let mut attempt = 0;
    let (server, http_port) = loop {
        attempt += 1;
        let http_port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let toml = format!(
            r#"
        http_port = {http_port}

        [[site]]
        listen = ["127.0.0.1:0"]
        hosts = ["{DOMAIN}"]
        root = "{{testdata}}"
        tls = {{ acme = {{ email = "admin@{DOMAIN}", cache_dir = "{}", directory_url = "{DIRECTORY}" }} }}
        "#,
            cache.display()
        );
        match try_start(&toml).await {
            Ok(server) => break (server, http_port),
            Err(e) if attempt < 5 => eprintln!("retrying after start failure: {e}"),
            Err(e) => panic!("server failed to start: {e}"),
        }
    };
    let addr = server.app().site_addrs(0)[0];

    // Only the cached certificate, signed by the test CA, passes verification.
    let client = reqwest::Client::builder()
        .add_root_certificate(reqwest::Certificate::from_pem(ca.as_bytes()).unwrap())
        .resolve(DOMAIN, addr)
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let url = format!("https://{DOMAIN}:{}/hello.txt", addr.port());
    let deadline = Instant::now() + Duration::from_secs(20);
    let response = loop {
        match client.get(&url).send().await {
            Ok(response) => break response,
            // The certificate manager loads the cache in the background.
            Err(e) => assert!(Instant::now() < deadline, "GET {url}: {e:?}"),
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(response.status(), 200);
    assert_eq!(response.text().await.unwrap(), "Hello\n");

    // HTTP requests for the domain are redirected to HTTPS.
    let redirect_addr: std::net::SocketAddr = ([127, 0, 0, 1], http_port).into();
    let response = raw_request(
        redirect_addr,
        format!("GET /a/b?c=d HTTP/1.1\r\nHost: {DOMAIN}\r\nConnection: close\r\n\r\n").as_bytes(),
    )
    .await;
    assert_eq!(response.status, 308);
    assert_eq!(
        response.header("location"),
        Some(format!("https://{DOMAIN}:{}/a/b?c=d", addr.port()).as_str())
    );
    let response = raw_request(
        redirect_addr,
        b"GET / HTTP/1.1\r\nHost: other.test\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(response.status, 404);
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_acme_configuration_errors() {
    let err = |toml: &str| match frankenphp_server::Config::from_toml_str(toml) {
        Ok(_) => panic!("accepted: {toml}"),
        Err(e) => e.to_string(),
    };
    assert!(
        err("[[site]]\nlisten = [\":443\"]\ntls = { acme = {} }").contains("\"domains\""),
        "domains are required"
    );
    assert!(
        err("[[site]]\nlisten = [\":443\"]\nhosts = [\"*.example.com\"]\ntls = { acme = {} }")
            .contains("wildcard")
    );
    assert!(
        err("[[site]]\nlisten = [\":443\"]\ntls = { cert = \"a.pem\", acme = { domains = [\"a.b\"] } }")
            .contains("either")
    );
    assert!(err("http_port = 0").contains("http_port"));

    let config = frankenphp_server::Config::from_toml_str(
        "auto_https = \"disable_redirects\"\n[[site]]\nlisten = [\":443\"]\nhosts = [\"a.example\"]\ntls = { acme = { email = \"a@b.c\" } }",
    )
    .unwrap();
    assert_eq!(
        config.auto_https,
        frankenphp_server::config::AutoHttps::DisableRedirects
    );
}
