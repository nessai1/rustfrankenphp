//! HTTP endpoints of the hub: subscription (GET) and publication (POST).

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http::header::{
    ACCEPT, ACCESS_CONTROL_ALLOW_CREDENTIALS, ACCESS_CONTROL_ALLOW_HEADERS,
    ACCESS_CONTROL_ALLOW_METHODS, ACCESS_CONTROL_ALLOW_ORIGIN, ACCESS_CONTROL_EXPOSE_HEADERS,
    ALLOW, CACHE_CONTROL, CONTENT_TYPE, HOST, ORIGIN, REFERER, VARY, WWW_AUTHENTICATE,
};
use http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode};
use http_body::Body;
use http_body_util::{BodyExt, Limited};
use tokio::time::Instant;
use url::Url;

use crate::auth::{self, AuthError, Context, Grants, TokenSource, Verifier};
use crate::config::{HUB_PATH, LEGACY_COOKIE_NAME};
use crate::hub::{Hub, NewUpdate, Subscriber};
use crate::sse::MercureBody;
use crate::topic::{Matcher, MatcherType};

/// Maximum number of topic matchers in a subscription request.
const MAX_MATCHERS: usize = 100;
/// Maximum number of topics of a published update.
const MAX_TOPICS: usize = 100;

/// Scheme of the connection, set as a request extension by servers that
/// serve the hub over plain HTTP or behind a TLS-terminating proxy.
///
/// It is used to build the hub URL (the default `aud` value) when
/// [`Config::resource_identifier`](crate::Config::resource_identifier) is unset.
/// Without it, the scheme of the request URI is used, else `https`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestScheme {
    Http,
    Https,
}

type HttpResponse = Response<MercureBody>;

impl Hub {
    /// Serves a request addressed to `/.well-known/mercure`.
    ///
    /// `GET` (and `HEAD`) subscribes, `POST` publishes, `OPTIONS` answers CORS
    /// preflight requests. Other paths get a 404 response.
    pub async fn handle<B>(&self, req: Request<B>) -> Response<MercureBody>
    where
        B: Body,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        let origin = req.headers().get(ORIGIN).cloned();
        let mut response = if req.uri().path() != HUB_PATH {
            plain(StatusCode::NOT_FOUND, "not found")
        } else {
            match *req.method() {
                Method::GET | Method::HEAD => self.subscribe_request(&req),
                Method::POST => self.publish_request(req).await,
                Method::OPTIONS => self.preflight(),
                _ => {
                    let mut r = plain(StatusCode::METHOD_NOT_ALLOWED, "method not allowed");
                    r.headers_mut()
                        .insert(ALLOW, HeaderValue::from_static("GET, HEAD, POST, OPTIONS"));
                    r
                }
            }
        };
        self.apply_cors(origin.as_ref(), response.headers_mut());
        response
    }

    fn hub_url<B>(&self, req: &Request<B>) -> Url {
        if self.shared.config.resource_identifier.is_some() {
            return self.shared.default_hub_url.clone();
        }
        let scheme = match req.extensions().get::<RequestScheme>() {
            Some(RequestScheme::Http) => "http",
            Some(RequestScheme::Https) => "https",
            None => req.uri().scheme_str().unwrap_or("https"),
        };
        let host = req
            .uri()
            .authority()
            .map(|a| a.as_str().to_owned())
            .or_else(|| {
                req.headers()
                    .get(HOST)
                    .and_then(|h| h.to_str().ok())
                    .map(str::to_owned)
            });
        host.and_then(|host| Url::parse(&format!("{scheme}://{host}{HUB_PATH}")).ok())
            .unwrap_or_else(|| self.shared.default_hub_url.clone())
    }

    fn authenticate(
        &self,
        headers: &HeaderMap,
        verifier: Option<&Verifier>,
        hub_url: &Url,
    ) -> Result<Option<(Grants, TokenSource)>, AuthError> {
        let config = &self.shared.config;
        let mut cookies = vec![config.cookie_name.as_str()];
        if config.legacy() {
            cookies.push(LEGACY_COOKIE_NAME);
        }
        let Some((token, source)) = auth::extract_token(headers, &cookies)? else {
            return Ok(None);
        };
        let verifier = verifier.ok_or_else(|| {
            AuthError::InvalidToken("no key is configured to verify this token".into())
        })?;
        let audience = config
            .resource_identifier
            .clone()
            .unwrap_or_else(|| hub_url.to_string());
        let grants = verifier.verify(
            &token,
            &Context {
                issuers: &config.trusted_issuers,
                audience: &audience,
                hub_url,
                legacy: config.legacy(),
            },
        )?;
        Ok(Some((grants, source)))
    }

    fn subscribe_request<B>(&self, req: &Request<B>) -> HttpResponse {
        let config = &self.shared.config;
        if !accepts_event_stream(req.headers()) {
            return plain(StatusCode::NOT_ACCEPTABLE, "text/event-stream is required");
        }
        let hub_url = self.hub_url(req);

        let mut matchers = Vec::new();
        let mut query_last_event_id = None;
        for (name, value) in match parse_form(req.uri().query().unwrap_or("").as_bytes()) {
            Ok(pairs) => pairs,
            Err(e) => return plain(StatusCode::BAD_REQUEST, &e),
        } {
            let kind = match name.as_str() {
                "match" | "match_exact" => Some(MatcherType::Exact),
                "match_urlpattern" => Some(MatcherType::UrlPattern),
                n if n.len() >= 5 && n[..5].eq_ignore_ascii_case("match") => {
                    return plain(
                        StatusCode::BAD_REQUEST,
                        &format!("unsupported topic matcher parameter {name:?}"),
                    );
                }
                _ => None,
            };
            let matcher = match (kind, name.as_str()) {
                (Some(kind), _) => Matcher::new(kind, &value, &hub_url),
                (None, "topic") if config.legacy() => Matcher::legacy(&value),
                (None, "last_event_id") => {
                    query_last_event_id.get_or_insert(value);
                    continue;
                }
                (None, "lastEventID") if config.legacy() => {
                    query_last_event_id.get_or_insert(value);
                    continue;
                }
                _ => continue,
            };
            match matcher {
                Ok(m) => matchers.push(m),
                Err(e) => return plain(StatusCode::BAD_REQUEST, &format!("{name}: {e}")),
            }
            if matchers.len() > MAX_MATCHERS {
                return plain(StatusCode::BAD_REQUEST, "too many topic matchers");
            }
        }
        if matchers.is_empty() {
            return plain(StatusCode::BAD_REQUEST, "missing \"match\" parameter");
        }

        let grants =
            match self.authenticate(req.headers(), self.shared.subscriber.as_ref(), &hub_url) {
                Ok(Some((grants, _))) => Some(grants),
                Ok(None) if config.anonymous => None,
                Ok(None) => return auth_error(AuthError::Missing),
                Err(e) => return auth_error(e),
            };

        let last_event_id = req
            .headers()
            .get("last-event-id")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
            .or(query_last_event_id);

        let mut deadline = config.write_timeout.map(|t| Instant::now() + t);
        if let Some(exp) = grants.as_ref().and_then(|g| g.exp) {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let expires = Instant::now() + Duration::from_secs(exp.saturating_sub(now));
            deadline = Some(deadline.map_or(expires, |d| d.min(expires)));
        }

        let mut response = Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, "text/event-stream")
            .header(
                CACHE_CONTROL,
                "private, no-cache, no-store, must-revalidate, max-age=0",
            )
            .header("x-accel-buffering", "no")
            .header("incremental", "?1");

        if req.method() == Method::HEAD {
            if let Some(id) = last_event_id
                .as_deref()
                .and_then(|id| HeaderValue::from_str(id).ok())
            {
                response = response.header("mercure-last-event-id", id);
            }
            return response.body(MercureBody::empty()).expect("valid response");
        }

        let subscription = self.subscribe(
            Subscriber {
                matchers,
                grants: grants.map(|g| Arc::new(g.subscribe)),
                hub_url,
                sender: None,
            },
            last_event_id.as_deref(),
        );
        if let Some(id) = subscription
            .last_event_id
            .as_deref()
            .and_then(|id| HeaderValue::from_str(id).ok())
        {
            if config.legacy() {
                response = response.header("last-event-id", id.clone());
            }
            response = response.header("mercure-last-event-id", id);
        }

        let mut pending = subscription.replay;
        // An initial comment flushes the headers through buffering proxies.
        pending.push_front(Bytes::from_static(b":\n"));
        response
            .body(MercureBody::stream(
                pending,
                subscription.receiver,
                config.heartbeat,
                deadline,
                Box::new(subscription.guard),
            ))
            .expect("valid response")
    }

    async fn publish_request<B>(&self, req: Request<B>) -> HttpResponse
    where
        B: Body,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        let config = &self.shared.config;
        let Some(verifier) = self.shared.publisher.as_ref() else {
            let mut r = plain(StatusCode::METHOD_NOT_ALLOWED, "publishing is disabled");
            r.headers_mut()
                .insert(ALLOW, HeaderValue::from_static("GET, HEAD, OPTIONS"));
            return r;
        };
        let hub_url = self.hub_url(&req);

        let grants = match self.authenticate(req.headers(), Some(verifier), &hub_url) {
            Ok(Some((grants, TokenSource::Cookie))) => {
                if !self.publish_origin_allowed(req.headers()) {
                    return plain(StatusCode::FORBIDDEN, "origin not allowed to publish");
                }
                grants
            }
            Ok(Some((grants, TokenSource::Header))) => grants,
            Ok(None) => return auth_error(AuthError::Missing),
            Err(e) => return auth_error(e),
        };

        let form = req
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(';').next())
            .is_some_and(|v| {
                v.trim()
                    .eq_ignore_ascii_case("application/x-www-form-urlencoded")
            });
        if !form {
            return plain(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "expected application/x-www-form-urlencoded",
            );
        }

        let body = match Limited::new(req.into_body(), config.max_publish_body)
            .collect()
            .await
        {
            Ok(body) => body.to_bytes(),
            Err(e) if e.is::<http_body_util::LengthLimitError>() => {
                return plain(StatusCode::PAYLOAD_TOO_LARGE, "request body too large");
            }
            Err(_) => return plain(StatusCode::BAD_REQUEST, "cannot read the request body"),
        };
        let fields = match parse_form(&body) {
            Ok(fields) => fields,
            Err(e) => return plain(StatusCode::BAD_REQUEST, &e),
        };

        let mut topics = Vec::new();
        let (mut data, mut private, mut id, mut event_type, mut retry) =
            (String::new(), false, None, String::new(), 0u64);
        for (name, value) in fields {
            match name.as_str() {
                "topic" => topics.push(value),
                "data" => data = value,
                "private" => private = true,
                "id" => id = Some(value),
                "type" => event_type = value,
                "retry" => {
                    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                        return plain(StatusCode::BAD_REQUEST, "invalid \"retry\" field");
                    }
                    retry = value.parse().unwrap_or(u64::MAX);
                }
                _ => {}
            }
        }
        if topics.len() > MAX_TOPICS {
            return plain(StatusCode::PAYLOAD_TOO_LARGE, "too many topics");
        }
        if topics.is_empty() {
            return plain(StatusCode::BAD_REQUEST, "missing \"topic\" field");
        }
        // An explicitly empty ID is invalid; only an absent one is generated.
        if let Some(id) = &id
            && id.is_empty()
        {
            return plain(StatusCode::BAD_REQUEST, "invalid \"id\" field");
        }

        // Protocol violations are reported before authorization (400 first).
        for topic in &topics {
            if let Err(e) = crate::topic::validate_topic(topic, &hub_url) {
                return plain(StatusCode::BAD_REQUEST, &e);
            }
        }
        let allowed = topics
            .iter()
            .all(|topic| grants.publish.iter().any(|m| m.matches(topic, &hub_url)));
        if !allowed {
            return auth_error(AuthError::InsufficientScope);
        }

        match self.publish_validated(
            NewUpdate {
                topics,
                data: &data,
                private,
                id,
                event_type: &event_type,
                retry,
            },
            &hub_url,
        ) {
            Ok(id) => Response::builder()
                .status(StatusCode::OK)
                .header(CONTENT_TYPE, "text/plain; charset=utf-8")
                .body(MercureBody::full(id))
                .expect("valid response"),
            Err(frankenphp::MercureError::InvalidUpdate { message, .. }) => {
                plain(StatusCode::BAD_REQUEST, &message)
            }
            Err(frankenphp::MercureError::PublishFailed(message)) => {
                plain(StatusCode::INTERNAL_SERVER_ERROR, &message)
            }
        }
    }

    fn publish_origin_allowed(&self, headers: &HeaderMap) -> bool {
        let origin = headers
            .get(ORIGIN)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
            .or_else(|| {
                headers
                    .get(REFERER)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|r| Url::parse(r).ok())
                    .map(|u| u.origin().ascii_serialization())
            });
        let Some(origin) = origin else {
            return false;
        };
        self.shared
            .config
            .publish_origins
            .iter()
            .any(|allowed| allowed == "*" || *allowed == origin)
    }

    fn preflight(&self) -> HttpResponse {
        let mut r = Response::builder()
            .status(StatusCode::NO_CONTENT)
            .body(MercureBody::empty())
            .expect("valid response");
        let headers = r.headers_mut();
        headers.insert(
            ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("GET, HEAD, POST, OPTIONS"),
        );
        headers.insert(
            ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static("authorization, cache-control, content-type, last-event-id"),
        );
        r
    }

    fn apply_cors(&self, origin: Option<&HeaderValue>, headers: &mut HeaderMap) {
        let Some(origin) = origin else {
            return;
        };
        let origins = &self.shared.config.cors_origins;
        headers.append(VARY, HeaderValue::from_static("origin"));
        let allowed = origin
            .to_str()
            .is_ok_and(|o| origins.iter().any(|allowed| allowed == o));
        if allowed {
            headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, origin.clone());
            headers.insert(
                ACCESS_CONTROL_ALLOW_CREDENTIALS,
                HeaderValue::from_static("true"),
            );
        } else if origins.iter().any(|o| o == "*") {
            // A wildcard never comes with credentials.
            headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
        } else {
            return;
        }
        headers.insert(
            ACCESS_CONTROL_EXPOSE_HEADERS,
            HeaderValue::from_static("mercure-last-event-id, last-event-id"),
        );
    }
}

fn plain(status: StatusCode, message: &str) -> HttpResponse {
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(MercureBody::full(format!("{message}\n")))
        .expect("valid response")
}

fn auth_error(error: AuthError) -> HttpResponse {
    let (status, challenge, message) = match &error {
        AuthError::Missing => (StatusCode::UNAUTHORIZED, "Bearer", "access token required"),
        AuthError::InvalidToken(reason) => {
            tracing::debug!(reason, "invalid Mercure access token");
            (
                StatusCode::UNAUTHORIZED,
                "Bearer error=\"invalid_token\"",
                "invalid access token",
            )
        }
        AuthError::InsufficientScope => (
            StatusCode::FORBIDDEN,
            "Bearer error=\"insufficient_scope\"",
            "insufficient scope",
        ),
        AuthError::InvalidRequest(_) => (
            StatusCode::BAD_REQUEST,
            "Bearer error=\"invalid_request\"",
            "invalid authorization",
        ),
    };
    let mut response = plain(status, message);
    response
        .headers_mut()
        .insert(WWW_AUTHENTICATE, HeaderValue::from_static(challenge));
    response
}

/// Whether the `Accept` header allows `text/event-stream` (an absent header does).
fn accepts_event_stream(headers: &HeaderMap) -> bool {
    let mut values = headers.get_all(ACCEPT).iter().peekable();
    if values.peek().is_none() {
        return true;
    }
    values
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|range| {
            let mut parts = range.split(';');
            let media = parts.next().unwrap_or("").trim().to_ascii_lowercase();
            let zero_quality = parts.any(|p| {
                p.trim()
                    .strip_prefix("q=")
                    .and_then(|q| q.trim().parse::<f32>().ok())
                    .is_some_and(|q| q == 0.0)
            });
            !zero_quality && matches!(media.as_str(), "text/event-stream" | "text/*" | "*/*")
        })
}

/// Parses `application/x-www-form-urlencoded` data, rejecting invalid UTF-8.
fn parse_form(input: &[u8]) -> Result<Vec<(String, String)>, String> {
    let decode = |part: &[u8]| -> Result<String, String> {
        let replaced: Vec<u8> = part
            .iter()
            .map(|b| if *b == b'+' { b' ' } else { *b })
            .collect();
        let decoded: Vec<u8> = percent_encoding::percent_decode(&replaced).collect();
        String::from_utf8(decoded).map_err(|_| "parameters must be valid UTF-8".to_owned())
    };
    input
        .split(|b| *b == b'&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (name, value) = match pair.iter().position(|b| *b == b'=') {
                Some(i) => (&pair[..i], &pair[i + 1..]),
                None => (pair, &b""[..]),
            };
            Ok((decode(name)?, decode(value)?))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn form_parsing() {
        assert_eq!(
            parse_form(b"topic=a&topic=b%2Fc&data=hello+world&private").unwrap(),
            vec![
                ("topic".into(), "a".into()),
                ("topic".into(), "b/c".into()),
                ("data".into(), "hello world".into()),
                ("private".into(), String::new()),
            ]
        );
        assert!(parse_form(b"data=%FF").is_err());
    }

    #[test]
    fn accept_negotiation() {
        let mut headers = HeaderMap::new();
        assert!(accepts_event_stream(&headers));
        headers.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));
        assert!(accepts_event_stream(&headers));
        headers.insert(
            ACCEPT,
            HeaderValue::from_static("application/json, */*;q=0.1"),
        );
        assert!(accepts_event_stream(&headers));
        headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
        assert!(!accepts_event_stream(&headers));
        headers.insert(ACCEPT, HeaderValue::from_static("text/event-stream;q=0"));
        assert!(!accepts_event_stream(&headers));
    }
}
