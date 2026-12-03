//! Request entry point: builds the CGI context of an HTTP request and runs it
//! on a PHP thread.

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use http::{HeaderValue, Request, Response, StatusCode};
use http_body::{Body, Frame, SizeHint};
use http_body_util::BodyExt;
use tokio::sync::mpsc;

use crate::cgi;
use crate::context::{
    BODY_TOO_LARGE_MARKER, ConnectionInfo, RequestContext, RequestData, RequestKind,
};
use crate::error::{Error, Rejection};
use crate::runtime::{self, Runtime};
use crate::worker::Worker;

static NEXT_SERVER_ID: AtomicU64 = AtomicU64::new(1);

struct ServerInner {
    id: u64,
    name: Option<String>,
    /// Name assigned at registration (`server_<index>`) when none was configured.
    registered_name: parking_lot::RwLock<Option<String>>,
    root: String,
    split_path: Vec<String>,
    env: Vec<(String, String)>,
}

/// A document root and its defaults. Requests are served relative to it;
/// workers can be scoped to a server.
#[derive(Clone)]
pub struct Server {
    inner: Arc<ServerInner>,
}

impl std::fmt::Debug for Server {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Server")
            .field("id", &self.inner.id)
            .field("name", &self.inner.name)
            .field("root", &self.inner.root)
            .field("split_path", &self.inner.split_path)
            .finish_non_exhaustive()
    }
}

/// Per-request overrides.
#[derive(Clone, Debug, Default)]
pub struct RequestOptions {
    /// Document root for this request instead of the server root.
    pub document_root: Option<String>,
    /// Resolve symlinks of `document_root`.
    pub resolve_root_symlink: bool,
    /// Split extensions for this request, e.g. `[".php"]`.
    pub split_path: Option<Vec<String>>,
    /// Environment variables; they take precedence over every other `$_SERVER` entry.
    pub env: Vec<(String, String)>,
    /// The URI before any rewrite, used for `REQUEST_URI`.
    pub original_uri: Option<String>,
    /// Idle timeout of each request body read.
    pub body_timeout: Option<Duration>,
    /// Maximum request body size; larger bodies are rejected with 413.
    pub max_body_size: Option<u64>,
    /// Serves the request with this worker.
    pub worker_name: Option<String>,
    /// Called on the PHP thread for informational responses (103 Early Hints).
    pub on_informational: Option<InformationalHook>,
    /// Hub receiving `mercure_publish()` updates for this request.
    pub mercure_hub: Option<MercureHubHandle>,
}

/// A [`MercureHub`](crate::MercureHub) set in [`RequestOptions`].
#[derive(Clone)]
pub struct MercureHubHandle(pub crate::mercure::SharedMercureHub);

impl std::fmt::Debug for MercureHubHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MercureHubHandle")
    }
}

/// Receives informational responses, such as 103 Early Hints, sent by PHP
/// before the final response.
#[derive(Clone)]
pub struct InformationalHook(pub InformationalFn);

/// Callback receiving an informational response status and its headers.
pub type InformationalFn = Arc<dyn Fn(StatusCode, &http::HeaderMap) + Send + Sync>;

impl InformationalHook {
    pub fn new(f: impl Fn(StatusCode, &http::HeaderMap) + Send + Sync + 'static) -> Self {
        Self(Arc::new(f))
    }
}

impl std::fmt::Debug for InformationalHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("InformationalHook")
    }
}



fn make_absolute(path: &str) -> Result<String, Error> {
    if path.starts_with('/') {
        return Ok(cgi::clean_path(path));
    }
    let cwd = std::env::current_dir().map_err(|e| Error::Config(e.to_string()))?;
    Ok(cgi::clean_path(&format!("{}/{path}", cwd.display())))
}

impl Server {
    /// Creates a server for the given document root. The root is made absolute.
    pub fn new(root: impl Into<String>) -> Result<Self, Error> {
        Ok(Self {
            inner: Arc::new(ServerInner {
                id: NEXT_SERVER_ID.fetch_add(1, Ordering::Relaxed),
                name: None,
                registered_name: parking_lot::RwLock::new(None),
                root: make_absolute(&root.into())?,
                split_path: vec![".php".to_owned()],
                env: Vec::new(),
            }),
        })
    }

    fn update(self, f: impl FnOnce(&mut ServerInner)) -> Self {
        let mut inner = ServerInner {
            id: self.inner.id,
            name: self.inner.name.clone(),
            registered_name: parking_lot::RwLock::new(self.inner.registered_name.read().clone()),
            root: self.inner.root.clone(),
            split_path: self.inner.split_path.clone(),
            env: self.inner.env.clone(),
        };
        f(&mut inner);
        Self {
            inner: Arc::new(inner),
        }
    }

    /// Sets the split extensions. They must be ASCII; they are lowercased.
    pub fn with_split_path(self, split_path: Vec<String>) -> Result<Self, Error> {
        let split_path = validate_split_path(split_path)?;
        Ok(self.update(|inner| inner.split_path = split_path))
    }

    /// Adds environment variables exposed to every request of this server.
    pub fn with_env(self, env: impl IntoIterator<Item = (String, String)>) -> Self {
        let env: Vec<_> = env.into_iter().collect();
        self.update(|inner| inner.env.extend(env))
    }

    pub fn with_name(self, name: impl Into<String>) -> Self {
        let name = name.into();
        self.update(|inner| inner.name = Some(name))
    }

    pub fn root(&self) -> &str {
        &self.inner.root
    }

    /// The configured name, or `server_<index>` once registered with
    /// [`Config::servers`](crate::Config::servers); empty otherwise.
    pub fn name(&self) -> String {
        match &self.inner.name {
            Some(name) => name.clone(),
            None => self.inner.registered_name.read().clone().unwrap_or_default(),
        }
    }

    pub(crate) fn register(&self, index: usize) {
        *self.inner.registered_name.write() = Some(format!("server_{index}"));
    }

    pub(crate) fn id(&self) -> u64 {
        self.inner.id
    }

    pub(crate) fn env(&self) -> &[(String, String)] {
        &self.inner.env
    }

    /// Runs a request through PHP.
    ///
    /// Requests refused by FrankenPHP (invalid path, unknown script, ...) are
    /// answered with an error response; `Err` is returned when the runtime
    /// is not running or the requested worker does not exist.
    pub async fn handle<B>(
        &self,
        request: Request<B>,
        options: RequestOptions,
    ) -> Result<Response<ResponseBody>, Error>
    where
        B: Body<Data = Bytes> + Send + 'static,
        B::Error: std::fmt::Display + Send,
    {
        self.handle_with_worker(request, options, None).await
    }

    /// Like [`Server::handle`], serving the request with `forced_worker` if set.
    pub(crate) async fn handle_with_worker<B>(
        &self,
        request: Request<B>,
        options: RequestOptions,
        forced_worker: Option<Arc<Worker>>,
    ) -> Result<Response<ResponseBody>, Error>
    where
        B: Body<Data = Bytes> + Send + 'static,
        B::Error: std::fmt::Display + Send,
    {
        let Some(rt) = runtime::runtime().filter(|rt| rt.is_accepting()) else {
            return Err(Error::NotRunning);
        };

        let (parts, body) = request.into_parts();

        let max_body_size = options.max_body_size;
        let (data, worker) = match self.build_request_data(&rt, &parts, &body, options, forced_worker)? {
            Ok(prepared) => prepared,
            Err(rejection) => return Ok(rejection_response(rejection)),
        };

        let (request_body, feeder_stop) = if body.is_end_stream() {
            (None, None)
        } else {
            let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
            (Some(spawn_body_feeder(body, max_body_size, stop_rx)), Some(stop_tx))
        };

        let (ctx, receivers) = RequestContext::new(data, request_body, worker);
        ctx.set_body_feeder_stop(feeder_stop);
        if let Err(rejection) = rt.dispatch(ctx).await
            && rejection != Rejection::MaxWaitTimeExceeded
        {
            return Ok(rejection_response(rejection));
        }

        let Ok(head) = receivers.head.await else {
            return Ok(Response::builder()
                .status(StatusCode::INTERNAL_SERVER_ERROR)
                .body(ResponseBody::empty())
                .expect("valid response"));
        };

        let mut response = Response::new(ResponseBody::channel(receivers.body));
        *response.status_mut() = head.status;
        *response.headers_mut() = head.headers;
        response
            .headers_mut()
            .entry(http::header::SERVER)
            .or_insert(HeaderValue::from_static("FrankenPHP"));

        Ok(response)
    }

    /// Computes the CGI context. The outer error is a host error, the inner
    /// one a rejection answered to the client.
    #[allow(clippy::type_complexity)]
    fn build_request_data<B: Body>(
        &self,
        rt: &Runtime,
        parts: &http::request::Parts,
        body: &B,
        options: RequestOptions,
        forced_worker: Option<Arc<Worker>>,
    ) -> Result<Result<(RequestData, Option<Arc<Worker>>), Rejection>, Error> {
        macro_rules! reject {
            ($rejection:expr) => {
                return Ok(Err($rejection))
            };
        }

        let raw_path = parts.uri.path();
        let Ok(decoded_path) = percent_encoding::percent_decode_str(raw_path).decode_utf8() else {
            reject!(Rejection::InvalidRequestPath);
        };
        let decoded_path = decoded_path.into_owned();

        let split_path = match options.split_path {
            Some(split) => validate_split_path(split)?,
            None => self.inner.split_path.clone(),
        };

        let document_root = match options.document_root {
            Some(root) if root.contains('\0') => reject!(Rejection::InvalidRequestPath),
            Some(root) => {
                let root = make_absolute(&root)?;
                if options.resolve_root_symlink {
                    std::fs::canonicalize(&root)
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or(root)
                } else {
                    root
                }
            }
            None => self.inner.root.clone(),
        };

        let mut worker = match (forced_worker, &options.worker_name) {
            (Some(forced), _) => Some(forced),
            (None, Some(name)) => Some(
                rt.worker_by_name(name)
                    .ok_or_else(|| Error::UnknownWorker(name.clone()))?,
            ),
            (None, None) => None,
        };

        let mut doc_uri = String::new();
        let mut path_info = String::new();
        let mut script_name = String::new();
        let script_filename;

        let matched = if worker.is_none() {
            rt.worker_by_matcher(self.id(), parts)
        } else {
            None
        };

        if let Some(matched) = matched {
            // Frameworks derive their base URL from SCRIPT_NAME: keep it for a worker inside the root.
            script_name = matched.script_name_in(&document_root).unwrap_or_default();
            script_filename = matched.file_name.clone();
            worker = Some(matched);
        } else {
            let path = cgi::clean_request_path(&decoded_path);
            let pos = cgi::split_pos(&path, &split_path);
            if let Some(pos) = pos {
                doc_uri = path[..pos].to_owned();
                path_info = path[pos..].to_owned();
            }

            if let Some(assigned) = &worker {
                script_filename = assigned.file_name.clone();
                match assigned.script_name_in(&document_root) {
                    Some(name) => script_name = name,
                    None => {
                        doc_uri.clear();
                        path_info.clear();
                    }
                }
            } else {
                if pos.is_none() {
                    reject!(Rejection::InvalidScriptPath);
                }
                script_name = cgi::ensure_leading_slash(&path[..path.len() - path_info.len()]);
                script_filename = cgi::sanitized_path_join(&document_root, &script_name);
                worker = rt.worker_by_path(self.id(), &script_filename);
            }
        }

        if decoded_path.contains('\0')
            || cgi::escaped_path_selects_another_script(raw_path, &decoded_path, &split_path)
        {
            reject!(Rejection::InvalidRequestPath);
        }

        let content_length = match parts.headers.get(http::header::CONTENT_LENGTH) {
            Some(value) => match value
                .to_str()
                .ok()
                .and_then(|v| v.parse::<i64>().ok())
                .filter(|&v| v >= 0)
            {
                Some(length) => length,
                None => reject!(Rejection::InvalidContentLengthHeader),
            },
            None if body.is_end_stream() => 0,
            None => body.size_hint().exact().map_or(-1, |n| n as i64),
        };

        let host = match parts.uri.authority() {
            Some(authority) => authority.as_str().to_owned(),
            None => parts
                .headers
                .get(http::header::HOST)
                .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
                .unwrap_or_default(),
        };

        let request_uri =
            options
                .original_uri
                .unwrap_or_else(|| match parts.uri.path_and_query() {
                    Some(pq) => pq.as_str().to_owned(),
                    None => "/".to_owned(),
                });

        let mut env = self.inner.env.clone();
        env.extend(options.env);

        Ok(Ok((
            RequestData {
                kind: RequestKind::Http,
                method: parts.method.as_str().to_owned(),
                version: parts.version,
                host,
                raw_query: parts.uri.query().unwrap_or_default().to_owned(),
                headers: parts.headers.clone(),
                content_length,
                connection: parts
                    .extensions
                    .get::<ConnectionInfo>()
                    .cloned()
                    .unwrap_or_default(),
                document_root,
                doc_uri,
                path_info,
                script_name,
                script_filename,
                request_uri,
                env,
                body_timeout: options.body_timeout.filter(|d| !d.is_zero()),
                on_informational: options.on_informational.map(|hook| hook.0),
                mercure_hub: options
                    .mercure_hub
                    .map(|hub| hub.0)
                    .or_else(|| worker.as_ref().and_then(|w| w.mercure_hub.clone())),
            },
            worker,
        )))
    }
}

pub(crate) fn validate_split_path(split_path: Vec<String>) -> Result<Vec<String>, Error> {
    split_path
        .into_iter()
        .map(|s| {
            if s.is_ascii() {
                Ok(s.to_ascii_lowercase())
            } else {
                Err(Error::InvalidSplitPath)
            }
        })
        .collect()
}

pub(crate) fn rejection_response(rejection: Rejection) -> Response<ResponseBody> {
    Response::builder()
        .status(rejection.status())
        .header(http::header::SERVER, "FrankenPHP")
        .header(http::header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(ResponseBody::full(Bytes::from_static(
            rejection.message().as_bytes(),
        )))
        .expect("valid response")
}

/// Number of request body chunks buffered ahead of PHP.
const REQUEST_BODY_CHANNEL_CAPACITY: usize = 4;

/// Forwards the request body to the PHP thread. Stops when `stop` resolves:
/// the request completed, so a stalled client must not keep the task alive.
fn spawn_body_feeder<B>(body: B, max_size: Option<u64>, stop: tokio::sync::oneshot::Receiver<()>) -> flume::Receiver<Bytes>
where
    B: Body<Data = Bytes> + Send + 'static,
    B::Error: std::fmt::Display + Send,
{
    let (tx, rx) = flume::bounded(REQUEST_BODY_CHANNEL_CAPACITY);

    tokio::spawn(async move {
        let mut body = std::pin::pin!(body);
        let mut stop = stop;
        let mut total: u64 = 0;
        loop {
            let frame = tokio::select! {
                frame = body.frame() => frame,
                _ = &mut stop => return,
            };
            let Some(frame) = frame else {
                return;
            };
            match frame {
                Ok(frame) => {
                    let Ok(data) = frame.into_data() else {
                        continue;
                    };
                    if data.is_empty() {
                        continue;
                    }
                    total += data.len() as u64;
                    if max_size.is_some_and(|max| total > max) {
                        let _ = tx
                            .send_async(Bytes::from_static(BODY_TOO_LARGE_MARKER))
                            .await;
                        return;
                    }
                    if tx.send_async(data).await.is_err() {
                        // PHP is done with the body.
                        return;
                    }
                }
                Err(e) => {
                    tracing::debug!(error = %e, "request body read error");
                    return;
                }
            }
        }
    });

    rx
}

/// Response body streamed from the PHP thread.
pub struct ResponseBody {
    inner: ResponseBodyInner,
}

enum ResponseBodyInner {
    Channel(mpsc::Receiver<Bytes>),
    Full(Option<Bytes>),
}

impl ResponseBody {
    pub(crate) fn channel(rx: mpsc::Receiver<Bytes>) -> Self {
        Self {
            inner: ResponseBodyInner::Channel(rx),
        }
    }

    pub fn full(data: Bytes) -> Self {
        Self {
            inner: ResponseBodyInner::Full(Some(data)),
        }
    }

    pub fn empty() -> Self {
        Self {
            inner: ResponseBodyInner::Full(None),
        }
    }
}

impl Body for ResponseBody {
    type Data = Bytes;
    type Error = std::convert::Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        match &mut self.inner {
            ResponseBodyInner::Channel(rx) => rx
                .poll_recv(cx)
                .map(|chunk| chunk.map(|data| Ok(Frame::data(data)))),
            ResponseBodyInner::Full(data) => {
                Poll::Ready(data.take().map(|data| Ok(Frame::data(data))))
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        matches!(&self.inner, ResponseBodyInner::Full(None))
    }

    fn size_hint(&self) -> SizeHint {
        match &self.inner {
            ResponseBodyInner::Full(Some(data)) => SizeHint::with_exact(data.len() as u64),
            ResponseBodyInner::Full(None) => SizeHint::with_exact(0),
            ResponseBodyInner::Channel(_) => SizeHint::default(),
        }
    }
}
