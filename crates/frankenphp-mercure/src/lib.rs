//! In-process [Mercure](https://mercure.rocks) hub for the Rust port of FrankenPHP.
//!
//! [`Hub`] receives the updates of `mercure_publish()` through the
//! [`frankenphp::MercureHub`] trait, serves the subscription endpoint
//! (`GET /.well-known/mercure`, Server-Sent Events) and the publication
//! endpoint (`POST /.well-known/mercure`) through [`Hub::handle`].
//!
//! ```no_run
//! # async fn example(req: http::Request<http_body_util::Full<bytes::Bytes>>) -> Result<(), frankenphp_mercure::ConfigError> {
//! use std::sync::Arc;
//! use frankenphp_mercure::{Config, Hub};
//!
//! let hub = Hub::new(Config::from_env()?)?;
//! // Hand the hub to the PHP runtime.
//! let shared: frankenphp::SharedMercureHub = Arc::new(hub.clone());
//! // Route the hub path to the handler.
//! if Hub::is_hub_path(req.uri().path()) {
//!     let response = hub.handle(req).await;
//! }
//! # Ok(())
//! # }
//! ```

mod auth;
mod config;
mod handler;
mod hub;
mod sse;
mod topic;
mod uritemplate;

pub use auth::{AUTHORIZATION_DETAIL_TYPE, AuthError};
pub use config::{
    Config, ConfigError, DEFAULT_COOKIE_NAME, DEFAULT_ISSUER, HUB_PATH, JwtConfig,
    LEGACY_COOKIE_NAME,
};
pub use handler::RequestScheme;
pub use hub::Hub;
pub use sse::{MercureBody, format_event};
pub use topic::{Matcher, MatcherType};
