//! Test harness, port of `runTest` and the request helpers of upstream
//! `frankenphp_test.go`.
//!
//! PHP is process-global, so tests that start the runtime are serialized with
//! a lock. Each test starts the runtime, runs `parallel` concurrent calls of
//! the test body and shuts the runtime down.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::future::Future;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Once};

use bytes::Bytes;
use frankenphp::{Config, ConnectionInfo, RequestOptions, ResponseBody, Server, WorkerConfig};
use http::{HeaderMap, Method, Request, Response, StatusCode};
use http_body_util::BodyExt;
use parking_lot::Mutex;
use tracing_subscriber::Layer as _;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

static RUNTIME_LOCK: Mutex<()> = Mutex::new(());
static PROCESS_SETUP: Once = Once::new();

/// Log lines of the running test, formatted like Go's slog text handler:
/// `level=WARN msg="..." key=value`.
static LOGS: Mutex<String> = Mutex::new(String::new());

/// Logs captured since the current test started.
pub fn logs() -> String {
    LOGS.lock().clone()
}

struct CaptureLayer;

struct FieldWriter {
    message: String,
    fields: String,
}

impl tracing::field::Visit for FieldWriter {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "attrs" {
            // Pre-rendered slog-style attributes of frankenphp_log().
            self.fields.push_str(&format!("{value:?}"));
        } else if field.name() == "message" {
            self.message = format!("{value:?}");
        } else {
            self.fields
                .push_str(&format!(" {}={value:?}", field.name()));
        }
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "message" {
            self.message = value.to_owned();
        } else if value.contains(' ') || value.is_empty() {
            self.fields
                .push_str(&format!(" {}={value:?}", field.name()));
        } else {
            self.fields.push_str(&format!(" {}={value}", field.name()));
        }
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for CaptureLayer {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let mut writer = FieldWriter {
            message: String::new(),
            fields: String::new(),
        };
        event.record(&mut writer);
        let level = match *event.metadata().level() {
            tracing::Level::ERROR => "ERROR",
            tracing::Level::WARN => "WARN",
            tracing::Level::INFO => "INFO",
            tracing::Level::DEBUG | tracing::Level::TRACE => "DEBUG",
        };
        let line = format!("level={level} msg={:?}{}\n", writer.message, writer.fields);
        LOGS.lock().push_str(&line);
    }
}

pub fn testdata_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../testdata")
        .canonicalize()
        .expect("testdata directory")
}

/// Path of a file in testdata, as a string.
pub fn testdata(file: &str) -> String {
    testdata_dir().join(file).to_string_lossy().into_owned()
}

fn setup_process() {
    PROCESS_SETUP.call_once(|| {
        // SAFETY: runs once, before PHP threads exist and before tests spawn threads that read the environment.
        unsafe {
            std::env::set_var("CUSTOM_OS_ENV_VARIABLE", "custom_env_variable_value");
            std::env::set_var("LITERAL_ZERO", "0");
        }

        let fmt = std::env::var("RUST_LOG").ok().map(|_| {
            tracing_subscriber::fmt::layer()
                .with_test_writer()
                .with_filter(tracing_subscriber::EnvFilter::from_default_env())
        });
        let _ = tracing_subscriber::registry()
            .with(CaptureLayer.with_filter(tracing_subscriber::filter::LevelFilter::DEBUG))
            .with(fmt)
            .try_init();
    });
}

pub struct TestOptions {
    pub parallel: usize,
    pub num_threads: Option<usize>,
    pub php_ini: BTreeMap<String, String>,
    pub request_env: Vec<(String, String)>,
    /// Worker script in testdata, registered as worker "workerName".
    pub worker_script: Option<String>,
    /// Threads of the worker; 0 means the default (twice the CPUs).
    pub nb_workers: usize,
    pub worker_env: Vec<(String, String)>,
    /// Final adjustments of the runtime configuration.
    pub configure: Option<Box<dyn Fn(&mut Config)>>,
}

impl Default for TestOptions {
    fn default() -> Self {
        Self {
            parallel: 100,
            num_threads: None,
            php_ini: BTreeMap::new(),
            request_env: Vec::new(),
            worker_script: None,
            nb_workers: 0,
            worker_env: Vec::new(),
            configure: None,
        }
    }
}

impl TestOptions {
    /// Copy of the options without the `configure` callback.
    pub fn clone_basic(&self) -> Self {
        Self {
            parallel: self.parallel,
            num_threads: self.num_threads,
            php_ini: self.php_ini.clone(),
            request_env: self.request_env.clone(),
            worker_script: self.worker_script.clone(),
            nb_workers: self.nb_workers,
            worker_env: self.worker_env.clone(),
            configure: None,
        }
    }

    pub fn worker(script: &str) -> Self {
        Self::default().worker_script(script)
    }

    pub fn worker_script(mut self, script: &str) -> Self {
        self.worker_script = Some(script.to_owned());
        self
    }

    pub fn nb_workers(mut self, nb_workers: usize) -> Self {
        self.nb_workers = nb_workers;
        self
    }

    pub fn worker_env(mut self, key: &str, value: &str) -> Self {
        self.worker_env.push((key.to_owned(), value.to_owned()));
        self
    }

    pub fn num_threads(mut self, num_threads: usize) -> Self {
        self.num_threads = Some(num_threads);
        self
    }

    pub fn configure(mut self, f: impl Fn(&mut Config) + 'static) -> Self {
        self.configure = Some(Box::new(f));
        self
    }

    pub fn parallel(mut self, parallel: usize) -> Self {
        self.parallel = parallel;
        self
    }

    pub fn php_ini(mut self, key: &str, value: &str) -> Self {
        self.php_ini.insert(key.to_owned(), value.to_owned());
        self
    }

    pub fn request_env(mut self, key: &str, value: &str) -> Self {
        self.request_env.push((key.to_owned(), value.to_owned()));
        self
    }
}

/// Sends requests to the runtime under test.
#[derive(Clone)]
pub struct Handler {
    server: Arc<Server>,
    request_env: Vec<(String, String)>,
}

pub struct TestResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: String,
}

impl TestResponse {
    pub fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
    }
}

/// A request described like `httptest.NewRequest`: absolute URL, client
/// address 192.0.2.1:1234.
pub struct TestRequest {
    pub method: Method,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Bytes,
    pub connection: ConnectionInfo,
    pub options: RequestOptions,
    /// A `Host` header field sent next to the URL authority (HTTP/2 style).
    pub extra_host: Option<String>,
    /// Hides the body length (no Content-Length, unknown size).
    pub chunked: bool,
    /// Streams the body from this channel instead of `body`.
    pub body_stream: Option<tokio::sync::mpsc::Receiver<Bytes>>,
}

/// Request body of the tests: complete, chunked (length hidden) or streamed.
pub struct TestBody {
    data: Option<Bytes>,
    hide_length: bool,
    stream: Option<tokio::sync::mpsc::Receiver<Bytes>>,
}

impl http_body::Body for TestBody {
    type Data = Bytes;
    type Error = std::convert::Infallible;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<http_body::Frame<Bytes>, Self::Error>>> {
        if let Some(stream) = &mut self.stream {
            return stream.poll_recv(cx).map(|chunk| chunk.map(|data| Ok(http_body::Frame::data(data))));
        }
        std::task::Poll::Ready(self.data.take().map(|data| Ok(http_body::Frame::data(data))))
    }

    fn is_end_stream(&self) -> bool {
        self.stream.is_none() && self.data.as_ref().is_none_or(|d| d.is_empty())
    }

    fn size_hint(&self) -> http_body::SizeHint {
        match (&self.stream, &self.data, self.hide_length) {
            (None, Some(data), false) => http_body::SizeHint::with_exact(data.len() as u64),
            (None, None, _) => http_body::SizeHint::with_exact(0),
            _ => http_body::SizeHint::default(),
        }
    }
}

impl TestRequest {
    pub fn new(method: &str, url: &str) -> Self {
        Self {
            method: Method::from_bytes(method.as_bytes()).expect("method"),
            url: url.to_owned(),
            headers: Vec::new(),
            body: Bytes::new(),
            connection: ConnectionInfo {
                remote_addr: Some("192.0.2.1:1234".parse().unwrap()),
                local_addr: None,
                tls: None,
            },
            options: RequestOptions::default(),
            extra_host: None,
            chunked: false,
            body_stream: None,
        }
    }

    pub fn get(url: &str) -> Self {
        Self::new("GET", url)
    }

    pub fn post(url: &str, body: impl Into<Bytes>) -> Self {
        Self::new("POST", url).body(body)
    }

    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_owned(), value.to_owned()));
        self
    }

    pub fn body(mut self, body: impl Into<Bytes>) -> Self {
        self.body = body.into();
        self
    }

    pub fn basic_auth(self, user: &str, password: &str) -> Self {
        let credentials = base64_encode(format!("{user}:{password}").as_bytes());
        self.header("Authorization", &format!("Basic {credentials}"))
    }

    pub fn local_addr(mut self, addr: &str) -> Self {
        self.connection.local_addr = Some(addr.parse::<SocketAddr>().expect("socket address"));
        self
    }

    pub fn env(mut self, key: &str, value: &str) -> Self {
        self.options.env.push((key.to_owned(), value.to_owned()));
        self
    }
}

impl Handler {
    /// A handler sending requests to `server`.
    pub fn for_server(server: &Server) -> Self {
        Self {
            server: Arc::new(server.clone()),
            request_env: Vec::new(),
        }
    }

    pub fn server(&self) -> &Server {
        &self.server
    }

    /// Sends a request and returns the response without reading its body.
    pub async fn send_streaming(&self, request: TestRequest) -> Response<ResponseBody> {
        let mut builder = Request::builder()
            .method(request.method)
            .uri(request.url.as_str());
        let uri: http::Uri = request.url.parse().expect("valid URL");
        match (&request.extra_host, uri.authority()) {
            (Some(host), _) => builder = builder.header(http::header::HOST, host.as_str()),
            (None, Some(authority)) => {
                builder = builder.header(http::header::HOST, authority.as_str())
            }
            (None, None) => {}
        }
        for (name, value) in &request.headers {
            let value =
                http::HeaderValue::from_bytes(value.as_bytes()).expect("valid header value");
            builder = builder.header(name.as_str(), value);
        }
        if !request.body.is_empty() && !request.chunked && request.body_stream.is_none() {
            builder = builder.header(http::header::CONTENT_LENGTH, request.body.len());
        }

        let body = TestBody {
            data: Some(request.body),
            hide_length: request.chunked,
            stream: request.body_stream,
        };
        let mut http_request = builder.body(body).expect("valid request");
        http_request.extensions_mut().insert(request.connection);

        let mut options = request.options;
        options.env.splice(0..0, self.request_env.iter().cloned());

        self.server
            .handle(http_request, options)
            .await
            .expect("runtime is running")
    }

    pub async fn send(&self, request: TestRequest) -> TestResponse {
        let response = self.send_streaming(request).await;
        let (parts, body) = response.into_parts();
        let body = body.collect().await.expect("body").to_bytes();

        TestResponse {
            status: parts.status,
            headers: parts.headers,
            body: String::from_utf8_lossy(&body).into_owned(),
        }
    }

    pub async fn get(&self, url: &str) -> TestResponse {
        self.send(TestRequest::get(url)).await
    }

    pub async fn post(&self, url: &str, body: &str) -> TestResponse {
        self.send(TestRequest::post(url, body.to_owned())).await
    }
}

/// Starts the runtime, runs `test` `options.parallel` times concurrently with
/// the index of the call, then shuts the runtime down.
pub fn run_test<F, Fut>(options: TestOptions, test: F)
where
    F: Fn(Handler, usize) -> Fut,
    Fut: Future<Output = ()> + Send + 'static,
{
    let mut config = test_config(&options);
    if let Some(configure) = &options.configure {
        configure(&mut config);
    }
    run_test_with_config(config, options, test);
}

/// Runtime configuration derived from the test options.
pub fn test_config(options: &TestOptions) -> Config {
    let mut config = Config {
        num_threads: options.num_threads,
        php_ini: options.php_ini.clone(),
        ..Default::default()
    };

    if let Some(script) = &options.worker_script {
        let mut worker = WorkerConfig::new(testdata(script))
            .name("workerName")
            .num(options.nb_workers);
        worker.env = options.worker_env.clone();
        config.workers.push(worker);
    }

    config
}

/// Starts the runtime; returns the error instead of panicking.
pub fn try_init(config: Config) -> Result<(), frankenphp::Error> {
    setup_process();
    let _lock = RUNTIME_LOCK.lock();
    let result = frankenphp::init(config);
    frankenphp::shutdown();
    result
}

pub fn run_test_with_config<F, Fut>(config: Config, options: TestOptions, test: F)
where
    F: Fn(Handler, usize) -> Fut,
    Fut: Future<Output = ()> + Send + 'static,
{
    setup_process();
    let _lock = RUNTIME_LOCK.lock();
    LOGS.lock().clear();

    frankenphp::init(config).expect("runtime starts");

    struct ShutdownGuard;
    impl Drop for ShutdownGuard {
        fn drop(&mut self) {
            frankenphp::shutdown();
        }
    }
    let _guard = ShutdownGuard;

    let handler = Handler {
        server: Arc::new(
            Server::new(testdata_dir().to_string_lossy().into_owned()).expect("server"),
        ),
        request_env: options.request_env,
    };

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    rt.block_on(async {
        let tasks: Vec<_> = (0..options.parallel)
            .map(|i| tokio::spawn(test(handler.clone(), i)))
            .collect();
        for task in tasks {
            if let Err(e) = task.await {
                std::panic::resume_unwind(e.into_panic());
            }
        }
    });
}

fn base64_encode(input: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in input.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Starts the runtime with `config`, runs `test` on a tokio runtime, then shuts down.
pub fn with_runtime<F, Fut>(config: Config, test: F)
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = ()>,
{
    setup_process();
    let _lock = RUNTIME_LOCK.lock();
    LOGS.lock().clear();

    frankenphp::init(config).expect("runtime starts");

    struct ShutdownGuard;
    impl Drop for ShutdownGuard {
        fn drop(&mut self) {
            frankenphp::shutdown();
        }
    }
    let _guard = ShutdownGuard;

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime")
        .block_on(test());
}

/// Holds the runtime lock without starting the runtime.
pub fn without_runtime<R>(f: impl FnOnce() -> R) -> R {
    setup_process();
    let _lock = RUNTIME_LOCK.lock();
    f()
}

pub fn testdata_server() -> Server {
    Server::new(testdata_dir().to_string_lossy().into_owned()).expect("server")
}
