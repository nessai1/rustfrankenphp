//! Listeners: TCP accept loops, TLS, HTTP/1.1 and HTTP/2 connections,
//! virtual hosts, the Mercure hub, compression, access logs, HTTP to HTTPS
//! redirects and graceful draining.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, RwLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::header::{ACCEPT_ENCODING, CONNECTION, HOST, LOCATION, USER_AGENT};
use http::{HeaderValue, Method, Request, Response, StatusCode};
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};
use tower::{Layer, ServiceExt};
use tower_http::compression::CompressionLayer;
use tower_http::compression::predicate::{NotForContentType, Predicate, SizeAbove};

use crate::Error;
use crate::admin::Admin;
use crate::body::{self, Body};
use crate::matcher::PathMatcher;
use crate::php_server::PhpServer;
use crate::routes::NativeRoutes;

/// Time a client gets to complete the TLS handshake.
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Time a client gets to send the request headers, like `php-server`.
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);
/// Minimum response size worth compressing, as Caddy's `encode`.
const MIN_COMPRESSED_LENGTH: u16 = 512;

/// A `php_server` block bound to listeners.
pub(crate) struct Site {
    pub php: PhpServer,
    pub hosts: Vec<String>,
    pub compression: bool,
    pub access_log: bool,
    /// Hub served on `/.well-known/mercure`, before PHP routing.
    pub mercure: Option<MercureMount>,
    /// Rust handlers, before PHP routing.
    pub routes: NativeRoutes,
    /// Paths answered with 403 before any other route.
    pub deny: PathMatcher,
}

/// A Mercure hub and the token ending its subscriptions when the hub is
/// replaced by a reload or the server stops.
#[derive(Clone)]
pub(crate) struct MercureMount {
    pub hub: frankenphp_mercure::Hub,
    pub closed: CancellationToken,
}

pub(crate) enum Handler {
    Sites(Vec<Arc<Site>>),
    Admin(Arc<Admin>),
    Redirect(Redirect),
}

/// HTTP to HTTPS redirects of automatic HTTPS: `(host pattern, HTTPS port)`.
pub(crate) struct Redirect {
    pub targets: Vec<(String, u16)>,
}

pub(crate) enum TlsMode {
    Static(Arc<rustls::ServerConfig>),
    /// Certificates managed by ACME; `challenge` answers TLS-ALPN-01 validations.
    Acme {
        default: Arc<rustls::ServerConfig>,
        challenge: Arc<rustls::ServerConfig>,
    },
}

pub(crate) struct ListenerSpec {
    pub tls: Option<TlsMode>,
    /// Allows HTTP/2: over TLS through ALPN, over cleartext with prior knowledge (h2c).
    pub http2: bool,
    pub handler: Handler,
    /// Time open connections get to finish once the listener stops.
    pub grace: Duration,
}

/// The specification of a bound listener, replaced in place when a reload
/// keeps the address. Connections read it when accepted (TLS, protocols)
/// and requests read it when dispatched (handler).
pub(crate) struct Listener {
    spec: RwLock<Arc<ListenerSpec>>,
}

impl Listener {
    pub fn new(spec: ListenerSpec) -> Arc<Self> {
        Arc::new(Self {
            spec: RwLock::new(Arc::new(spec)),
        })
    }

    pub fn current(&self) -> Arc<ListenerSpec> {
        self.spec.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn replace(&self, spec: ListenerSpec) {
        *self.spec.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(spec);
    }
}

/// Accepts connections until `shutdown` is cancelled, then lets open
/// connections finish their in-flight requests for up to the grace period.
pub(crate) async fn serve(
    listener: TcpListener,
    state: Arc<Listener>,
    shutdown: CancellationToken,
) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => break,
            accepted = listener.accept() => match accepted {
                Ok((stream, remote)) => {
                    connections.spawn(serve_connection(stream, remote, state.clone(), shutdown.clone()));
                }
                Err(e) => {
                    tracing::warn!(error = %e, "accept failed");
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            },
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }
    drop(listener);

    let grace = state.current().grace;
    let drained = tokio::time::timeout(grace, async {
        while connections.join_next().await.is_some() {}
    })
    .await;
    if drained.is_err() {
        tracing::warn!(
            connections = connections.len(),
            "grace period elapsed, closing the remaining connections"
        );
        connections.shutdown().await;
    }
}

async fn serve_connection(
    stream: TcpStream,
    remote: SocketAddr,
    state: Arc<Listener>,
    shutdown: CancellationToken,
) {
    let _ = stream.set_nodelay(true);
    let mut info = frankenphp::ConnectionInfo {
        remote_addr: Some(remote),
        local_addr: stream.local_addr().ok(),
        tls: None,
    };
    let spec = state.current();
    let http2 = spec.http2;
    let Some(mode) = &spec.tls else {
        return serve_io(TokioIo::new(stream), info, state, http2, shutdown).await;
    };

    let tls = match tokio::time::timeout(TLS_HANDSHAKE_TIMEOUT, tls_handshake(mode, stream, remote))
        .await
    {
        Ok(Ok(Some(tls))) => tls,
        // A TLS-ALPN-01 validation, answered by the handshake itself.
        Ok(Ok(None)) => return,
        Ok(Err(e)) => {
            tracing::debug!(remote = %remote, error = %e, "TLS handshake failed");
            return;
        }
        Err(_) => {
            tracing::debug!(remote = %remote, "TLS handshake timed out");
            return;
        }
    };
    info.tls = Some(tls_info(tls.get_ref().1));
    serve_io(TokioIo::new(tls), info, state, http2, shutdown).await;
}

async fn tls_handshake(
    mode: &TlsMode,
    stream: TcpStream,
    remote: SocketAddr,
) -> std::io::Result<Option<tokio_rustls::server::TlsStream<TcpStream>>> {
    match mode {
        TlsMode::Static(config) => {
            let acceptor = tokio_rustls::TlsAcceptor::from(config.clone());
            acceptor.accept(stream).await.map(Some)
        }
        TlsMode::Acme { default, challenge } => {
            let start =
                tokio_rustls::LazyConfigAcceptor::new(rustls::server::Acceptor::default(), stream)
                    .await?;
            if rustls_acme::is_tls_alpn_challenge(&start.client_hello()) {
                tracing::info!(remote = %remote, "answering a TLS-ALPN-01 validation request");
                let mut tls = start.into_stream(challenge.clone()).await?;
                use tokio::io::AsyncWriteExt;
                let _ = tls.shutdown().await;
                return Ok(None);
            }
            start.into_stream(default.clone()).await.map(Some)
        }
    }
}

fn tls_info(conn: &rustls::ServerConnection) -> frankenphp::TlsInfo {
    let protocol = match conn.protocol_version() {
        Some(rustls::ProtocolVersion::TLSv1_2) => "TLSv1.2",
        Some(rustls::ProtocolVersion::TLSv1_3) => "TLSv1.3",
        _ => "",
    };
    let cipher = conn
        .negotiated_cipher_suite()
        .map(|suite| {
            let name = format!("{:?}", suite.suite());
            // IANA names, as Go reports them: TLS13_AES_128_GCM_SHA256 is TLS_AES_128_GCM_SHA256.
            match name.strip_prefix("TLS13_") {
                Some(rest) => format!("TLS_{rest}"),
                None => name,
            }
        })
        .unwrap_or_default();
    frankenphp::TlsInfo {
        protocol: protocol.to_owned(),
        cipher,
    }
}

async fn serve_io<I>(
    io: TokioIo<I>,
    info: frankenphp::ConnectionInfo,
    state: Arc<Listener>,
    http2: bool,
    shutdown: CancellationToken,
) where
    I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let mut builder = auto::Builder::new(TokioExecutor::new());
    builder
        .http1()
        .timer(TokioTimer::new())
        .header_read_timeout(HEADER_READ_TIMEOUT);
    builder.http2().timer(TokioTimer::new());
    let builder = if http2 { builder } else { builder.http1_only() };

    let service = service_fn(move |mut req: Request<Incoming>| {
        req.extensions_mut().insert(info.clone());
        let spec = state.current();
        async move { Ok::<_, Infallible>(dispatch(&spec, req).await) }
    });

    let conn = builder.serve_connection(io, service);
    tokio::pin!(conn);
    tokio::select! {
        result = conn.as_mut() => {
            if let Err(e) = result {
                tracing::debug!(error = %e, "connection error");
            }
        }
        _ = shutdown.cancelled() => {
            conn.as_mut().graceful_shutdown();
            if let Err(e) = conn.await {
                tracing::debug!(error = %e, "connection error during shutdown");
            }
        }
    }
}

async fn dispatch(spec: &ListenerSpec, req: Request<Incoming>) -> Response<Body> {
    match &spec.handler {
        Handler::Admin(admin) => admin.handle(req).await,
        Handler::Sites(sites) => match select_site(sites, &req) {
            Some(site) => handle_site(site, req).await,
            None => body::status_response(StatusCode::NOT_FOUND, ""),
        },
        Handler::Redirect(redirect) => redirect_to_https(redirect, &req),
    }
}

/// Caddy's automatic HTTP to HTTPS redirect: 308 to the same host and URI.
fn redirect_to_https<B>(redirect: &Redirect, req: &Request<B>) -> Response<Body> {
    let host = request_host(req);
    let Some((_, port)) = redirect
        .targets
        .iter()
        .find(|(pattern, _)| host_matches(pattern, &host))
    else {
        return body::status_response(StatusCode::NOT_FOUND, "");
    };
    let host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host
    };
    let port = if *port == 443 {
        String::new()
    } else {
        format!(":{port}")
    };
    let path = req.uri().path_and_query().map_or("/", |pq| pq.as_str());
    let Ok(location) = HeaderValue::try_from(format!("https://{host}{port}{path}")) else {
        return body::status_response(StatusCode::BAD_REQUEST, "");
    };
    let mut response = Response::new(body::empty());
    *response.status_mut() = StatusCode::PERMANENT_REDIRECT;
    response.headers_mut().insert(LOCATION, location);
    response
        .headers_mut()
        .insert(CONNECTION, HeaderValue::from_static("close"));
    response
}

fn request_host<B>(req: &Request<B>) -> String {
    let host = req
        .uri()
        .host()
        .map(str::to_owned)
        .or_else(|| {
            req.headers()
                .get(HOST)
                .and_then(|h| h.to_str().ok())
                .map(str::to_owned)
        })
        .unwrap_or_default();

    let host = match host.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or("").to_owned(),
        None => host
            .rsplit_once(':')
            .map_or(host.clone(), |(h, _)| h.to_owned()),
    };
    host.to_ascii_lowercase()
}

fn host_matches(pattern: &str, host: &str) -> bool {
    let pattern = pattern.to_ascii_lowercase();
    match pattern.strip_prefix("*.") {
        Some(suffix) => host
            .split_once('.')
            .is_some_and(|(label, rest)| !label.is_empty() && rest == suffix),
        None => pattern == host,
    }
}

fn select_site<'a, B>(sites: &'a [Arc<Site>], req: &Request<B>) -> Option<&'a Arc<Site>> {
    if sites.len() == 1 && sites[0].hosts.is_empty() {
        return sites.first();
    }
    let host = request_host(req);
    sites
        .iter()
        .find(|s| s.hosts.iter().any(|h| host_matches(h, &host)))
        .or_else(|| sites.iter().find(|s| s.hosts.is_empty()))
}

async fn handle_site(site: &Site, req: Request<Incoming>) -> Response<Body> {
    let started = Instant::now();
    let method = req.method().clone();
    let log = site.access_log.then(|| AccessLogEntry::new(&req));
    let accept_encoding: Vec<HeaderValue> = if site.compression && method != Method::HEAD {
        req.headers()
            .get_all(ACCEPT_ENCODING)
            .iter()
            .cloned()
            .collect()
    } else {
        Vec::new()
    };

    if let Some(mercure) = &site.mercure
        && frankenphp_mercure::Hub::is_hub_path(req.uri().path())
    {
        // Like upstream's default configuration, hub responses are not compressed.
        let response = handle_mercure(mercure, req).await;
        if let Some(log) = log {
            log.emit(response.status(), started.elapsed());
        }
        return response;
    }

    let response = if site.deny.matches_raw(req.uri().path()) {
        body::status_response(StatusCode::FORBIDDEN, "")
    } else {
        match site.routes.find(&req) {
            Some(handler) => handler.call(req).await,
            None => match site.php.handle(req).await {
                Some(response) => response,
                None => body::status_response(StatusCode::NOT_FOUND, ""),
            },
        }
    };

    let response = if accept_encoding.is_empty() {
        response
    } else {
        compress(response, accept_encoding).await
    };

    if let Some(log) = log {
        log.emit(response.status(), started.elapsed());
    }
    response
}

async fn handle_mercure(mercure: &MercureMount, mut req: Request<Incoming>) -> Response<Body> {
    let tls = req
        .extensions()
        .get::<frankenphp::ConnectionInfo>()
        .is_some_and(|c| c.tls.is_some());
    // Builds the expected `aud` claim with the scheme the client used.
    req.extensions_mut().insert(if tls {
        frankenphp_mercure::RequestScheme::Https
    } else {
        frankenphp_mercure::RequestScheme::Http
    });
    let closed = mercure.closed.clone();
    mercure.hub.handle(req).await.map(|b| {
        UntilClosed {
            inner: b,
            closed: Box::pin(closed.cancelled_owned()),
        }
        .boxed_unsync()
    })
}

/// A hub response body that ends when its hub is closed, so that
/// subscriptions don't hold graceful shutdowns and reloads.
struct UntilClosed {
    inner: frankenphp_mercure::MercureBody,
    closed: Pin<Box<WaitForCancellationFutureOwned>>,
}

impl http_body::Body for UntilClosed {
    type Data = Bytes;
    type Error = body::BoxError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Bytes>, Self::Error>>> {
        if self.closed.as_mut().poll(cx).is_ready() {
            return Poll::Ready(None);
        }
        match Pin::new(&mut self.inner).poll_frame(cx) {
            Poll::Ready(Some(Ok(frame))) => Poll::Ready(Some(Ok(frame))),
            Poll::Ready(Some(Err(never))) => match never {},
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.inner.size_hint()
    }
}

struct AccessLogEntry {
    method: String,
    uri: String,
    proto: String,
    host: String,
    remote_ip: String,
    user_agent: String,
}

impl AccessLogEntry {
    fn new<B>(req: &Request<B>) -> Self {
        let remote_ip = req
            .extensions()
            .get::<frankenphp::ConnectionInfo>()
            .and_then(|c| c.remote_addr)
            .map(|a| a.ip().to_string())
            .unwrap_or_default();
        Self {
            method: req.method().to_string(),
            uri: req
                .uri()
                .path_and_query()
                .map_or_else(|| "/".to_owned(), |pq| pq.to_string()),
            proto: format!("{:?}", req.version()),
            host: req
                .headers()
                .get(HOST)
                .and_then(|h| h.to_str().ok())
                .or_else(|| req.uri().authority().map(|a| a.as_str()))
                .unwrap_or("")
                .to_owned(),
            remote_ip,
            user_agent: req
                .headers()
                .get(USER_AGENT)
                .and_then(|h| h.to_str().ok())
                .unwrap_or("")
                .to_owned(),
        }
    }

    fn emit(self, status: StatusCode, duration: Duration) {
        tracing::info!(
            target: "http.log.access",
            method = %self.method,
            uri = %self.uri,
            proto = %self.proto,
            host = %self.host,
            remote_ip = %self.remote_ip,
            user_agent = %self.user_agent,
            status = status.as_u16(),
            duration = duration.as_secs_f64(),
            "handled request"
        );
    }
}

fn compression_predicate() -> impl Predicate {
    SizeAbove::new(MIN_COMPRESSED_LENGTH)
        .and(NotForContentType::GRPC)
        .and(NotForContentType::IMAGES)
        .and(NotForContentType::SSE)
        .and(
            |status: StatusCode, _: http::Version, _: &http::HeaderMap, _: &http::Extensions| {
                !status.is_informational()
                    && status != StatusCode::NO_CONTENT
                    && status != StatusCode::NOT_MODIFIED
                    && status != StatusCode::PARTIAL_CONTENT
            },
        )
}

/// Compresses a response with zstd, br or gzip according to `Accept-Encoding`.
async fn compress(response: Response<Body>, accept_encoding: Vec<HeaderValue>) -> Response<Body> {
    let mut req = Request::new(());
    for value in accept_encoding {
        req.headers_mut().append(ACCEPT_ENCODING, value);
    }

    let mut response = Some(response);
    let service = CompressionLayer::new()
        .compress_when(compression_predicate())
        .layer(tower::service_fn(move |_: Request<()>| {
            let response = response.take().expect("the service is called once");
            async move { Ok::<_, Infallible>(response) }
        }));

    match service.oneshot(req).await {
        Ok(response) => response.map(|b| b.map_err(Into::into).boxed_unsync()),
        Err(never) => match never {},
    }
}

/// ALPN protocols offered by HTTPS listeners.
pub(crate) fn alpn_protocols(http2: bool) -> Vec<Vec<u8>> {
    if http2 {
        vec![b"h2".to_vec(), b"http/1.1".to_vec()]
    } else {
        vec![b"http/1.1".to_vec()]
    }
}

/// Loads a certificate chain and its private key from PEM files.
pub(crate) fn load_tls_config(
    cert: &Path,
    key: &Path,
    http2: bool,
) -> Result<Arc<rustls::ServerConfig>, Error> {
    use rustls_pki_types::pem::PemObject;
    use rustls_pki_types::{CertificateDer, PrivateKeyDer};

    let certs = CertificateDer::pem_file_iter(cert)
        .and_then(|iter| iter.collect::<Result<Vec<_>, _>>())
        .map_err(|e| Error::Tls(format!("cannot read certificate {}: {e}", cert.display())))?;
    if certs.is_empty() {
        return Err(Error::Tls(format!(
            "no certificate found in {}",
            cert.display()
        )));
    }
    let key = PrivateKeyDer::from_pem_file(key)
        .map_err(|e| Error::Tls(format!("cannot read private key {}: {e}", key.display())))?;

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| Error::Tls(e.to_string()))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| Error::Tls(e.to_string()))?;
    config.alpn_protocols = alpn_protocols(http2);

    Ok(Arc::new(config))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts() {
        assert!(host_matches("example.com", "example.com"));
        assert!(host_matches("*.example.com", "a.example.com"));
        assert!(!host_matches("*.example.com", "a.b.example.com"));
        assert!(!host_matches("*.example.com", "example.com"));

        let req = Request::get("/")
            .header(HOST, "Example.com:8080")
            .body(())
            .unwrap();
        assert_eq!(request_host(&req), "example.com");
        let req = Request::get("/")
            .header(HOST, "[::1]:8080")
            .body(())
            .unwrap();
        assert_eq!(request_host(&req), "::1");
    }
}
