//! Admin endpoint, port of upstream `caddy/admin.go` plus Caddy's
//! `/metrics` and `/load`.

use std::sync::Weak;

use http::header::{CONTENT_TYPE, HeaderValue};
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Limited};
use serde::Serialize;

use crate::app::Controller;
use crate::body::{self, Body};
use crate::config::Config;

/// Maximum size of a configuration posted to `/load`.
const MAX_CONFIG_SIZE: usize = 16 << 20;

pub(crate) struct Admin {
    pub ctl: Weak<Controller>,
}

impl Admin {
    pub async fn handle<B>(&self, req: Request<B>) -> Response<Body>
    where
        B: http_body::Body,
        B::Error: Into<body::BoxError>,
    {
        match req.uri().path() {
            "/load" => self.load(req).await,
            "/frankenphp/workers/restart" => {
                if req.method() != Method::POST {
                    return api_error(StatusCode::METHOD_NOT_ALLOWED, "method not allowed");
                }

                let restarted = tokio::task::spawn_blocking(frankenphp::restart_workers)
                    .await
                    .unwrap_or(false);
                if !restarted {
                    return api_error(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "workers not restarted: FrankenPHP is starting, stopping or already restarting them",
                    );
                }
                tracing::info!("workers restarted from admin api");
                text(
                    StatusCode::OK,
                    "workers restarted successfully\n".to_owned(),
                )
            }
            "/frankenphp/threads" => {
                let state = frankenphp::debug_state();
                match to_pretty_json(&state) {
                    Ok(json) => text(StatusCode::OK, json),
                    Err(e) => api_error(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
                }
            }
            "/metrics" => {
                let rendered = self
                    .ctl
                    .upgrade()
                    .and_then(|ctl| ctl.metrics())
                    .map(|m| m.render())
                    .unwrap_or_default();
                let mut response = Response::new(body::full(rendered));
                response.headers_mut().insert(
                    CONTENT_TYPE,
                    HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
                );
                response
            }
            _ => api_error(StatusCode::NOT_FOUND, "resource not found"),
        }
    }
}

impl Admin {
    /// Caddy's `POST /load` with a TOML configuration (`Content-Type:
    /// application/toml`): replaces the running configuration, or keeps it
    /// and answers 400 when the new one is invalid or cannot start.
    async fn load<B>(&self, req: Request<B>) -> Response<Body>
    where
        B: http_body::Body,
        B::Error: Into<body::BoxError>,
    {
        if req.method() != Method::POST {
            return api_error(StatusCode::METHOD_NOT_ALLOWED, "method not allowed");
        }
        let content_type = req
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|v| {
                v.split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase()
            });
        if let Some(content_type) = content_type
            && !matches!(content_type.as_str(), "application/toml" | "text/toml")
        {
            return api_error(
                StatusCode::BAD_REQUEST,
                &format!("unsupported Content-Type {content_type:?}, expected application/toml"),
            );
        }

        let bytes = match Limited::new(req.into_body(), MAX_CONFIG_SIZE)
            .collect()
            .await
        {
            Ok(collected) => collected.to_bytes(),
            Err(e) => {
                return api_error(
                    StatusCode::BAD_REQUEST,
                    &format!("reading the configuration: {e}"),
                );
            }
        };
        let Ok(content) = std::str::from_utf8(&bytes) else {
            return api_error(StatusCode::BAD_REQUEST, "the configuration is not UTF-8");
        };
        let Some(ctl) = self.ctl.upgrade() else {
            return api_error(StatusCode::SERVICE_UNAVAILABLE, "the server is stopping");
        };

        let result = match Config::from_toml_str(content) {
            Ok(config) => ctl.reload(config).await,
            Err(e) => Err(e),
        };
        match result {
            Ok(()) => text(StatusCode::OK, String::new()),
            Err(e) => {
                tracing::error!(error = %e, "configuration reload through the admin API failed");
                api_error(StatusCode::BAD_REQUEST, &e.to_string())
            }
        }
    }
}

/// JSON indented with four spaces, like Go's `json.MarshalIndent(v, "", "    ")`.
fn to_pretty_json<T: Serialize>(value: &T) -> Result<String, serde_json::Error> {
    let mut out = Vec::new();
    let formatter = serde_json::ser::PrettyFormatter::with_indent(b"    ");
    let mut serializer = serde_json::Serializer::with_formatter(&mut out, formatter);
    value.serialize(&mut serializer)?;
    Ok(String::from_utf8(out).expect("JSON is UTF-8"))
}

fn text(status: StatusCode, message: String) -> Response<Body> {
    let mut response = Response::new(body::full(message));
    *response.status_mut() = status;
    response
}

/// Caddy's admin API error format.
fn api_error(status: StatusCode, message: &str) -> Response<Body> {
    let json = serde_json::json!({ "error": message }).to_string();
    let mut response = Response::new(body::full(json));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}
