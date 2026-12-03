//! Worker scripts: PHP scripts that boot once and serve requests in a loop
//! through `frankenphp_handle_request()`.

use std::fmt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use http::{HeaderMap, Version};
use parking_lot::Mutex;

use crate::cgi;
use crate::context::{ConnectionInfo, RequestData, RequestKind};
use crate::error::Error;
use crate::pool::Pool;
use crate::server::Server;

pub type RequestMatcher = Arc<dyn Fn(&http::request::Parts) -> bool + Send + Sync>;
pub type ThreadHook = Arc<dyn Fn(usize) + Send + Sync>;
pub type ServerHook = Arc<dyn Fn() + Send + Sync>;

/// Default number of consecutive boot failures before startup fails.
pub const DEFAULT_MAX_CONSECUTIVE_FAILURES: i32 = 6;

/// Declaration of a worker script.
#[derive(Clone)]
pub struct WorkerConfig {
    /// Unique name; defaults to the absolute path of the file.
    pub name: Option<String>,
    /// The worker script.
    pub file: String,
    /// Number of threads; 0 means twice the number of CPUs.
    pub num: usize,
    /// Maximum number of threads when autoscaling; 0 means no per-worker limit.
    pub max_threads: usize,
    /// Environment of the worker; it inherits the server environment.
    pub env: Vec<(String, String)>,
    /// File patterns that restart the workers when they change.
    pub watch: Vec<String>,
    /// Routes matching requests to this worker; requires `server`.
    pub matcher: Option<RequestMatcher>,
    /// Restricts the worker to one server.
    pub server: Option<Server>,
    /// Boot failures in a row before startup fails; -1 retries forever.
    pub max_consecutive_failures: i32,
    pub on_thread_ready: Option<ThreadHook>,
    pub on_thread_shutdown: Option<ThreadHook>,
    pub on_server_startup: Option<ServerHook>,
    pub on_server_shutdown: Option<ServerHook>,
    /// Hub receiving the `mercure_publish()` updates of this worker.
    pub mercure_hub: Option<crate::mercure::SharedMercureHub>,
    /// Set by extension workers.
    pub(crate) extension: Option<Arc<crate::extension::WorkersHandle>>,
}

impl WorkerConfig {
    pub fn new(file: impl Into<String>) -> Self {
        Self {
            name: None,
            file: file.into(),
            num: 0,
            max_threads: 0,
            env: Vec::new(),
            watch: Vec::new(),
            matcher: None,
            server: None,
            max_consecutive_failures: DEFAULT_MAX_CONSECUTIVE_FAILURES,
            on_thread_ready: None,
            on_thread_shutdown: None,
            on_server_startup: None,
            on_server_shutdown: None,
            mercure_hub: None,
            extension: None,
        }
    }

    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    pub fn num(mut self, num: usize) -> Self {
        self.num = num;
        self
    }

    pub fn max_threads(mut self, max_threads: usize) -> Self {
        self.max_threads = max_threads;
        self
    }

    pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    pub fn watch(mut self, patterns: Vec<String>) -> Self {
        self.watch = patterns;
        self
    }

    pub fn matcher(
        mut self,
        matcher: impl Fn(&http::request::Parts) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.matcher = Some(Arc::new(matcher));
        self
    }

    pub fn server(mut self, server: &Server) -> Self {
        self.server = Some(server.clone());
        self
    }

    pub fn max_consecutive_failures(mut self, max: i32) -> Self {
        self.max_consecutive_failures = max;
        self
    }

    pub fn on_thread_ready(mut self, hook: impl Fn(usize) + Send + Sync + 'static) -> Self {
        self.on_thread_ready = Some(Arc::new(hook));
        self
    }

    pub fn on_thread_shutdown(mut self, hook: impl Fn(usize) + Send + Sync + 'static) -> Self {
        self.on_thread_shutdown = Some(Arc::new(hook));
        self
    }

    pub fn on_server_startup(mut self, hook: impl Fn() + Send + Sync + 'static) -> Self {
        self.on_server_startup = Some(Arc::new(hook));
        self
    }

    pub fn on_server_shutdown(mut self, hook: impl Fn() + Send + Sync + 'static) -> Self {
        self.on_server_shutdown = Some(Arc::new(hook));
        self
    }
}

impl fmt::Debug for WorkerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkerConfig")
            .field("name", &self.name)
            .field("file", &self.file)
            .field("num", &self.num)
            .field("max_threads", &self.max_threads)
            .field("env", &self.env)
            .field("watch", &self.watch)
            .field("matcher", &self.matcher.is_some())
            .field("max_consecutive_failures", &self.max_consecutive_failures)
            .finish_non_exhaustive()
    }
}

/// Absolute path of a file without resolving symlinks.
fn absolute(path: &str) -> Result<String, Error> {
    if path.starts_with('/') {
        return Ok(cgi::clean_path(path));
    }
    let cwd = std::env::current_dir().map_err(|e| Error::Config(e.to_string()))?;
    Ok(cgi::clean_path(&format!("{}/{path}", cwd.display())))
}

/// Resolved file names of a worker: `(resolved, declared)`.
pub(crate) fn resolve_worker_file(file: &str) -> Result<(String, String), Error> {
    let declared = absolute(file)
        .map_err(|_| Error::Config(format!("worker filename is invalid {file:?}")))?;
    let resolved = std::fs::canonicalize(file)
        .map_err(|e| Error::Config(format!("worker file not found {declared:?}: {e}")))?
        .to_string_lossy()
        .into_owned();

    Ok((resolved, declared))
}

pub(crate) struct Worker {
    pub name: String,
    pub file_name: String,
    pub declared_file_name: String,
    pub num: usize,
    pub max_threads: usize,
    pub env: Vec<(String, String)>,
    pub matcher: Option<RequestMatcher>,
    pub server: Option<Server>,
    pub max_consecutive_failures: i32,
    pub on_thread_ready: Option<ThreadHook>,
    pub on_thread_shutdown: Option<ThreadHook>,
    pub mercure_hub: Option<crate::mercure::SharedMercureHub>,
    pub pool: Arc<Pool>,
    /// Indices of the threads running this worker.
    pub threads: Mutex<Vec<usize>>,
    pub stopped: AtomicBool,
}

impl Worker {
    pub fn new(config: &WorkerConfig, num: usize) -> Result<Self, Error> {
        let (file_name, declared_file_name) = resolve_worker_file(&config.file)?;
        let name = config.name.clone().unwrap_or_else(|| file_name.clone());

        let mut env = config.env.clone();
        if let Some(server) = &config.server {
            for (k, v) in server.env() {
                if !env.iter().any(|(key, _)| key == k) {
                    env.push((k.clone(), v.clone()));
                }
            }
        }
        env.retain(|(k, _)| k != "FRANKENPHP_WORKER");
        env.push(("FRANKENPHP_WORKER".to_owned(), "1".to_owned()));

        Ok(Self {
            name,
            file_name,
            declared_file_name,
            num,
            max_threads: config.max_threads,
            env,
            matcher: config.matcher.clone(),
            server: config.server.clone(),
            max_consecutive_failures: config.max_consecutive_failures,
            on_thread_ready: config.on_thread_ready.clone(),
            on_thread_shutdown: config.on_thread_shutdown.clone(),
            mercure_hub: config.mercure_hub.clone(),
            pool: Pool::new(),
            threads: Mutex::new(Vec::new()),
            stopped: AtomicBool::new(false),
        })
    }

    pub fn attach_thread(&self, index: usize) {
        let mut threads = self.threads.lock();
        if !threads.contains(&index) {
            threads.push(index);
        }
    }

    pub fn detach_thread(&self, index: usize) {
        self.threads.lock().retain(|&i| i != index);
    }

    pub fn count_threads(&self) -> usize {
        self.threads.lock().len()
    }

    pub fn is_at_thread_limit(&self) -> bool {
        self.max_threads > 0 && self.count_threads() >= self.max_threads
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    pub fn directory(&self) -> String {
        Path::new(&self.file_name)
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| "/".to_owned())
    }

    pub fn base_name(&self) -> String {
        Path::new(&self.file_name)
            .file_name()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    /// SCRIPT_NAME of the worker relative to a document root, if it is inside it.
    pub fn script_name_in(&self, document_root: &str) -> Option<String> {
        let rest = self.file_name.strip_prefix(document_root)?;
        if rest.starts_with('/') {
            Some(rest.to_owned())
        } else {
            None
        }
    }

    /// Request data of the dummy request that boots the worker script.
    pub fn boot_request_data(&self) -> RequestData {
        let document_root = self.directory();
        let base_name = self.base_name();

        RequestData {
            kind: RequestKind::WorkerBoot,
            method: "GET".to_owned(),
            version: Version::HTTP_11,
            host: String::new(),
            raw_query: String::new(),
            headers: HeaderMap::new(),
            content_length: 0,
            connection: ConnectionInfo::default(),
            script_name: self.script_name_in(&document_root).unwrap_or_default(),
            document_root,
            doc_uri: base_name.clone(),
            path_info: String::new(),
            script_filename: self.file_name.clone(),
            request_uri: base_name,
            env: self.env.clone(),
            body_timeout: None,
            on_informational: None,
            mercure_hub: None,
        }
    }
}
