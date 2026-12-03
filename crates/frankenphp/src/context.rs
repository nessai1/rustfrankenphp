//! Per-request state shared between the async HTTP side and the PHP thread.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::{HeaderMap, HeaderName, HeaderValue, StatusCode, Version};
use parking_lot::Mutex;
use tokio::sync::{mpsc, oneshot};

use crate::error::Rejection;
use crate::value::PhpValue;
use crate::worker::Worker;

/// Connection metadata the HTTP server attaches to the request as an extension.
#[derive(Clone, Debug, Default)]
pub struct ConnectionInfo {
    /// Address of the client, as `REMOTE_ADDR`/`REMOTE_PORT`.
    pub remote_addr: Option<SocketAddr>,
    /// Address of the interface that accepted the connection, as `SERVER_ADDR`.
    pub local_addr: Option<SocketAddr>,
    /// TLS details; `None` for plain HTTP.
    pub tls: Option<TlsInfo>,
}

#[derive(Clone, Debug)]
pub struct TlsInfo {
    /// Protocol in Apache mod_ssl format: `TLSv1.2`, `TLSv1.3`, ...
    pub protocol: String,
    /// Cipher suite name, possibly empty.
    pub cipher: String,
}

/// Status and headers of the final response.
pub(crate) struct ResponseHead {
    pub status: StatusCode,
    pub headers: HeaderMap,
}

/// What a context represents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RequestKind {
    /// An HTTP request with a client waiting for the response.
    Http,
    /// The request that boots a worker script, before `frankenphp_handle_request()`.
    WorkerBoot,
    /// A message sent to an extension worker; there is no HTTP request.
    Message,
}

/// Immutable request data, computed before dispatch.
pub(crate) struct RequestData {
    pub kind: RequestKind,
    pub method: String,
    pub version: Version,
    pub host: String,
    pub raw_query: String,
    pub headers: HeaderMap,
    pub content_length: i64,
    pub connection: ConnectionInfo,

    pub document_root: String,
    pub doc_uri: String,
    pub path_info: String,
    pub script_name: String,
    pub script_filename: String,
    pub request_uri: String,

    /// Server and request environment, in registration order: later values win.
    pub env: Vec<(String, String)>,

    /// Idle timeout per request body read.
    pub body_timeout: Option<Duration>,

    /// Receives informational responses (103 Early Hints).
    pub on_informational: Option<crate::server::InformationalFn>,

    /// Hub receiving `mercure_publish()` updates; falls back to the worker's
    /// then the runtime's hub.
    pub mercure_hub: Option<crate::mercure::SharedMercureHub>,
}

impl RequestData {
    pub fn protocol(&self) -> &'static str {
        match self.version {
            Version::HTTP_09 => "HTTP/0.9",
            Version::HTTP_10 => "HTTP/1.0",
            Version::HTTP_11 => "HTTP/1.1",
            Version::HTTP_2 => "HTTP/2.0",
            Version::HTTP_3 => "HTTP/3.0",
            _ => "HTTP/1.1",
        }
    }

    pub fn proto_num(&self) -> i32 {
        match self.version {
            Version::HTTP_09 => 900,
            Version::HTTP_10 => 1000,
            Version::HTTP_11 => 1001,
            Version::HTTP_2 => 2000,
            Version::HTTP_3 => 3000,
            _ => 1001,
        }
    }

    /// Values of a header joined like Go's `strings.Join(values, separator)`.
    pub fn header_joined(&self, name: &HeaderName, separator: &str) -> String {
        let mut out = String::new();
        for (i, value) in self.headers.get_all(name).iter().enumerate() {
            if i > 0 {
                out.push_str(separator);
            }
            out.push_str(&String::from_utf8_lossy(value.as_bytes()));
        }
        out
    }
}

/// Mutable state, touched by the PHP thread and by the dispatcher.
pub(crate) struct ResponseState {
    head_tx: Option<oneshot::Sender<ResponseHead>>,
    body_tx: Option<mpsc::Sender<Bytes>>,
    done_tx: Option<oneshot::Sender<()>>,
    request_body: Option<flume::Receiver<Bytes>>,
    request_body_pending: Bytes,
    pending_headers: HeaderMap,
    pub headers_written: bool,
    pub is_done: bool,
    pub client_had_closed: bool,
    /// The request body exceeded the size limit.
    pub body_too_large: bool,
    /// Dropped when the request completes, to stop the body feeder task.
    body_feeder_stop: Option<oneshot::Sender<()>>,
}

pub(crate) struct RequestContext {
    pub data: RequestData,
    pub state: Mutex<ResponseState>,
    /// Worker serving the request, if any.
    pub worker: Option<Arc<Worker>>,
    /// Message passed to an extension worker handler.
    pub message: Mutex<Option<PhpValue>>,
    /// Value returned by a worker handler.
    pub handler_return: Mutex<Option<PhpValue>>,
    pub started_at: Instant,
}

/// Async side of a request: what the HTTP handler awaits.
pub(crate) struct ResponseReceivers {
    pub head: oneshot::Receiver<ResponseHead>,
    pub body: mpsc::Receiver<Bytes>,
}

/// Number of response chunks buffered before the PHP thread blocks on a slow client.
const RESPONSE_CHANNEL_CAPACITY: usize = 16;

/// Request body chunks are delivered with this marker when the body exceeds its limit.
pub(crate) const BODY_TOO_LARGE_MARKER: &[u8] = b"\0frankenphp:body-too-large\0";

impl RequestContext {
    /// Creates the context of an HTTP request, with channels for the response.
    pub fn new(
        data: RequestData,
        request_body: Option<flume::Receiver<Bytes>>,
        worker: Option<Arc<Worker>>,
    ) -> (Arc<Self>, ResponseReceivers) {
        let (head_tx, head_rx) = oneshot::channel();
        let (body_tx, body_rx) = mpsc::channel(RESPONSE_CHANNEL_CAPACITY);
        let ctx = Arc::new(Self {
            data,
            state: Mutex::new(ResponseState {
                head_tx: Some(head_tx),
                body_tx: Some(body_tx),
                done_tx: None,
                request_body,
                request_body_pending: Bytes::new(),
                pending_headers: HeaderMap::new(),
                headers_written: false,
                is_done: false,
                client_had_closed: false,
                body_too_large: false,
                body_feeder_stop: None,
            }),
            worker,
            message: Mutex::new(None),
            handler_return: Mutex::new(None),
            started_at: Instant::now(),
        });

        (
            ctx,
            ResponseReceivers {
                head: head_rx,
                body: body_rx,
            },
        )
    }

    /// Creates a context without a client: worker boot or extension worker
    /// message. Output is logged. Returns the completion receiver.
    pub fn headless(
        data: RequestData,
        worker: Option<Arc<Worker>>,
    ) -> (Arc<Self>, oneshot::Receiver<()>) {
        let (done_tx, done_rx) = oneshot::channel();

        let ctx = Arc::new(Self {
            data,
            state: Mutex::new(ResponseState {
                head_tx: None,
                body_tx: None,
                done_tx: Some(done_tx),
                request_body: None,
                request_body_pending: Bytes::new(),
                pending_headers: HeaderMap::new(),
                headers_written: false,
                is_done: false,
                client_had_closed: false,
                body_too_large: false,
                body_feeder_stop: None,
            }),
            worker,
            message: Mutex::new(None),
            handler_return: Mutex::new(None),
            started_at: Instant::now(),
        });

        (ctx, done_rx)
    }

    pub fn set_body_feeder_stop(&self, stop: Option<oneshot::Sender<()>>) {
        self.state.lock().body_feeder_stop = stop;
    }

    /// Whether the client went away: the HTTP side dropped the response body.
    pub fn client_has_closed(&self) -> bool {
        let state = self.state.lock();
        Self::client_has_closed_locked(&state)
    }

    fn client_has_closed_locked(state: &ResponseState) -> bool {
        match &state.body_tx {
            Some(tx) => tx.is_closed(),
            None => false,
        }
    }

    pub fn is_done(&self) -> bool {
        self.state.lock().is_done
    }

    /// Adds a raw `Name: value` header line produced by PHP.
    pub fn add_raw_header(&self, raw: &[u8]) {
        let Some(colon) = raw.iter().position(|&c| c == b':') else {
            tracing::debug!(header = %String::from_utf8_lossy(raw), "invalid header");
            return;
        };

        let mut value_start = colon + 1;
        while value_start < raw.len() && raw[value_start] == b' ' {
            value_start += 1;
        }

        let name = HeaderName::from_bytes(&raw[..colon]);
        let value = HeaderValue::from_bytes(&raw[value_start..]);
        match (name, value) {
            (Ok(name), Ok(value)) => {
                self.state.lock().pending_headers.append(name, value);
            }
            _ => tracing::debug!(header = %String::from_utf8_lossy(raw), "invalid header"),
        }
    }

    /// Sends the response head. Returns false if the request is already finished.
    pub fn write_head(&self, status: i32) -> bool {
        let mut state = self.state.lock();
        if state.is_done {
            return false;
        }

        if state.body_tx.is_none() {
            // No client (worker boot): pretend the headers were sent so PHP still writes output.
            state.pending_headers.clear();
            return true;
        }

        let status = match u16::try_from(status)
            .ok()
            .and_then(|s| StatusCode::from_u16(s).ok())
        {
            Some(s) if (100..=999).contains(&s.as_u16()) => s,
            _ => {
                tracing::warn!(status_code = status, "Invalid response status code");
                StatusCode::INTERNAL_SERVER_ERROR
            }
        };

        let headers = std::mem::take(&mut state.pending_headers);

        if status.is_informational() {
            // Informational responses (103 Early Hints) go to the hook; their
            // headers are not kept for the final response.
            drop(state);
            if let Some(hook) = &self.data.on_informational {
                hook(status, &headers);
            }
            return true;
        }

        state.headers_written = true;
        if let Some(tx) = state.head_tx.take() {
            let _ = tx.send(ResponseHead { status, headers });
        }

        true
    }

    /// Writes a body chunk; blocks while the client is slow. Returns
    /// `(written, client_aborted)`.
    pub fn write_body(&self, data: &[u8]) -> (usize, bool) {
        let tx = {
            let state = self.state.lock();
            if state.is_done {
                return (data.len(), state.client_had_closed);
            }
            match &state.body_tx {
                Some(tx) => tx.clone(),
                None => {
                    drop(state);
                    if !data.is_empty() {
                        tracing::info!("{}", String::from_utf8_lossy(data));
                    }
                    return (data.len(), false);
                }
            }
        };

        if data.is_empty() {
            return (0, tx.is_closed());
        }

        match tx.blocking_send(Bytes::copy_from_slice(data)) {
            Ok(()) => (data.len(), false),
            Err(_) => (0, true),
        }
    }

    /// Reads up to `buf.len()` bytes of the request body, blocking until data
    /// arrives or the body ends. Returns `(read, too_large)`.
    pub fn read_body(&self, buf: &mut [u8]) -> (usize, bool) {
        let mut state = self.state.lock();
        if state.is_done {
            return (0, false);
        }

        let mut read = 0;
        while read < buf.len() {
            if state.request_body_pending.is_empty() {
                let Some(rx) = state.request_body.take() else {
                    break;
                };
                let timeout = self.data.body_timeout;

                // Do not hold the lock while waiting for the client.
                drop(state);
                let chunk = match timeout {
                    None => rx.recv().ok(),
                    Some(timeout) => match rx.recv_timeout(timeout) {
                        Ok(chunk) => Some(chunk),
                        Err(flume::RecvTimeoutError::Timeout) => {
                            tracing::debug!("request body read timed out");
                            None
                        }
                        Err(flume::RecvTimeoutError::Disconnected) => None,
                    },
                };
                state = self.state.lock();

                match chunk {
                    Some(chunk) if chunk.as_ref() == BODY_TOO_LARGE_MARKER => {
                        state.body_too_large = true;
                        break;
                    }
                    Some(chunk) => {
                        state.request_body = Some(rx);
                        state.request_body_pending = chunk;
                    }
                    None => break,
                }
                continue;
            }

            let n = (buf.len() - read).min(state.request_body_pending.len());
            buf[read..read + n].copy_from_slice(&state.request_body_pending[..n]);
            let _ = state.request_body_pending.split_to(n);
            read += n;
        }

        let too_large = state.body_too_large;
        drop(state);

        if too_large {
            self.reject_if_headers_not_sent(Rejection::RequestBodyTooLarge);
        }

        (read, too_large)
    }

    /// Finishes the response: the client receives everything written so far.
    pub fn close(&self) {
        let mut state = self.state.lock();
        if state.is_done {
            return;
        }

        state.client_had_closed = Self::client_has_closed_locked(&state);
        state.is_done = true;

        // Without an explicit head, the response defaults to 200 like net/http.
        if let Some(tx) = state.head_tx.take() {
            let headers = std::mem::take(&mut state.pending_headers);
            let _ = tx.send(ResponseHead {
                status: StatusCode::OK,
                headers,
            });
        }

        state.body_tx = None;
        state.request_body = None;
        state.body_feeder_stop = None;
        if let Some(tx) = state.done_tx.take() {
            let _ = tx.send(());
        }
    }

    /// Rejects the request with an error status and closes it, unless headers were already sent.
    pub fn reject_if_headers_not_sent(&self, rejection: Rejection) {
        {
            let mut state = self.state.lock();
            if state.is_done || state.headers_written {
                return;
            }
            if let Some(tx) = state.head_tx.take() {
                let mut headers = HeaderMap::new();
                headers.insert(
                    http::header::CONTENT_TYPE,
                    HeaderValue::from_static("text/plain; charset=utf-8"),
                );
                let _ = tx.send(ResponseHead {
                    status: rejection.status(),
                    headers,
                });
            }
            if let Some(tx) = &state.body_tx {
                let _ = tx.try_send(Bytes::from(rejection.message()));
            }
            state.headers_written = true;
        }
        self.close();
    }
}
