//! Test harness: starts the server in-process on ephemeral ports.
//!
//! PHP is process-global, so tests that start the runtime are serialized
//! with a lock held for the whole test.

#![allow(dead_code)]
// The runtime lock is held for the whole test on purpose, awaits included.
#![allow(clippy::await_holding_lock)]

use std::path::PathBuf;
use std::sync::Once;
use std::time::Duration;

use frankenphp_server::{App, Config};
use parking_lot::{Mutex, MutexGuard};

static RUNTIME_LOCK: Mutex<()> = Mutex::new(());
static SETUP: Once = Once::new();

pub fn testdata_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../testdata")
        .canonicalize()
        .expect("testdata directory")
}

pub fn testdata(file: &str) -> String {
    testdata_dir().join(file).to_string_lossy().into_owned()
}

fn setup() {
    SETUP.call_once(|| {
        // SAFETY: runs once, before PHP threads exist.
        unsafe {
            std::env::set_var("ENV1", "value1");
            std::env::set_var("ENV2", "value2");
        }
        if std::env::var("RUST_LOG").is_ok() {
            let _ = tracing_subscriber_init();
        }
    });
}

fn tracing_subscriber_init() -> Result<(), ()> {
    frankenphp_server::logging::init(frankenphp_server::config::LogFormat::Text, "info");
    Ok(())
}

pub struct TestServer {
    app: Option<App>,
    pub client: reqwest::Client,
    _guard: MutexGuard<'static, ()>,
}

/// Starts a server from a TOML configuration. `{testdata}` is replaced by the
/// absolute path of the fixtures. The admin endpoint listens on an ephemeral
/// port unless the configuration has an `[admin]` table.
pub async fn start(toml: &str) -> TestServer {
    try_start(toml)
        .await
        .unwrap_or_else(|e| panic!("server failed to start: {e}"))
}

pub async fn try_start(toml: &str) -> Result<TestServer, frankenphp_server::Error> {
    try_start_with_routes(toml, frankenphp_server::NativeRoutes::default()).await
}

pub async fn try_start_with_routes(
    toml: &str,
    routes: frankenphp_server::NativeRoutes,
) -> Result<TestServer, frankenphp_server::Error> {
    setup();
    let guard = RUNTIME_LOCK.lock();

    let mut toml = toml.replace("{testdata}", &testdata_dir().to_string_lossy());
    if !toml.contains("[admin]") {
        toml.push_str("\n[admin]\nlisten = \"127.0.0.1:0\"\n");
    }
    let config = Config::from_toml_str(&toml)?;
    let app = App::start_with_routes(config, None, routes).await?;

    Ok(TestServer {
        app: Some(app),
        client: client(),
        _guard: guard,
    })
}

pub fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(60))
        .no_proxy()
        .danger_accept_invalid_certs(true)
        .build()
        .expect("client")
}

impl TestServer {
    pub fn app(&self) -> &App {
        self.app.as_ref().expect("running")
    }

    /// `http://127.0.0.1:<port><path>` of the first listener of site `site`.
    pub fn url(&self, site: usize, path: &str) -> String {
        format!("http://{}{path}", self.app().site_addrs(site)[0])
    }

    pub fn admin_url(&self, path: &str) -> String {
        format!(
            "http://{}{path}",
            self.app().admin_addr().expect("admin enabled")
        )
    }

    pub async fn get(&self, url: &str) -> (u16, String) {
        let resp = self
            .client
            .get(url)
            .send()
            .await
            .unwrap_or_else(|e| panic!("GET {url}: {e}"));
        let status = resp.status().as_u16();
        (status, resp.text().await.expect("body"))
    }

    pub async fn assert_get(&self, url: &str, status: u16, body: &str) {
        let (s, b) = self.get(url).await;
        assert_eq!((s, b.as_str()), (status, body), "GET {url}");
    }

    pub async fn metrics(&self) -> String {
        self.get(&self.admin_url("/metrics")).await.1
    }

    pub async fn stop(mut self) {
        if let Some(app) = self.app.take() {
            app.shutdown().await;
        }
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        // A failed assertion skipped stop(): free the runtime for the next test.
        if self.app.take().is_some() {
            frankenphp::shutdown();
        }
    }
}

/// Extracts the samples of a metric from the Prometheus text output.
pub fn metric_lines(metrics: &str, name: &str) -> Vec<String> {
    metrics
        .lines()
        .filter(|l| {
            l.strip_prefix(name)
                .is_some_and(|rest| rest.starts_with(' ') || rest.starts_with('{'))
        })
        .map(str::to_owned)
        .collect()
}

/// Value of a metric sample, e.g. `metric_value(m, "frankenphp_busy_threads")`.
pub fn metric_value(metrics: &str, sample: &str) -> Option<f64> {
    metrics.lines().find_map(|l| {
        let (name, value) = l.rsplit_once(' ')?;
        (name == sample).then(|| value.parse().ok())?
    })
}

pub fn num_cpus() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get())
}

pub struct RawResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl RawResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Sends a request target verbatim (no URL normalization) over HTTP/1.1.
pub async fn raw_get(addr: std::net::SocketAddr, target: &str) -> RawResponse {
    raw_request(
        addr,
        format!(
            "GET {target} HTTP/1.1\r\nHost: localhost:{}\r\nConnection: close\r\n\r\n",
            addr.port()
        )
        .as_bytes(),
    )
    .await
}

pub async fn raw_request(addr: std::net::SocketAddr, request: &[u8]) -> RawResponse {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
    stream.write_all(request).await.expect("write");
    let mut buf = Vec::new();
    tokio::time::timeout(Duration::from_secs(30), stream.read_to_end(&mut buf))
        .await
        .expect("response timeout")
        .expect("read");

    let split = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("end of headers");
    let head = String::from_utf8_lossy(&buf[..split]).into_owned();
    let mut body = buf[split + 4..].to_vec();
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|l| l.split(' ').nth(1))
        .and_then(|s| s.parse().ok())
        .expect("status line");
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()))
        .collect();

    let chunked = headers
        .iter()
        .any(|(k, v)| k.eq_ignore_ascii_case("transfer-encoding") && v.contains("chunked"));
    if chunked {
        let mut decoded = Vec::new();
        let mut rest = &body[..];
        while let Some(end) = rest.windows(2).position(|w| w == b"\r\n") {
            let size = usize::from_str_radix(
                String::from_utf8_lossy(&rest[..end])
                    .split(';')
                    .next()
                    .unwrap()
                    .trim(),
                16,
            )
            .expect("chunk size");
            rest = &rest[end + 2..];
            if size == 0 {
                break;
            }
            decoded.extend_from_slice(&rest[..size]);
            rest = &rest[size + 2..];
        }
        body = decoded;
    }

    RawResponse {
        status,
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    }
}

/// Number of PHP threads reported by the admin endpoint.
pub async fn num_threads(server: &TestServer) -> usize {
    let (status, body) = server.get(&server.admin_url("/frankenphp/threads")).await;
    assert_eq!(status, 200, "{body}");
    let state: serde_json::Value = serde_json::from_str(&body).expect("JSON");
    state["ThreadDebugStates"].as_array().expect("array").len()
}

/// A new empty directory under the system temporary directory.
pub fn tempdir() -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "rustfrankenphp-test-{}-{nanos}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

/// Starts a server from a configuration file, which the file servers hide.
pub async fn start_with_config_file(path: &std::path::Path) -> TestServer {
    setup();
    let guard = RUNTIME_LOCK.lock();
    let config = Config::from_file(path).expect("valid config");
    let app = App::start(config, Some(path)).await.expect("server starts");
    TestServer {
        app: Some(app),
        client: client(),
        _guard: guard,
    }
}
