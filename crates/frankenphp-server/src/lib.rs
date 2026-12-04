//! HTTP server and CLI of the Rust port of FrankenPHP: the `php_server`
//! routing of the upstream Caddy module, static files, compression, TLS,
//! the admin endpoint and graceful shutdown, on top of hyper and tokio.

mod acme;
mod admin;
mod app;
pub mod body;
pub mod cli;
pub mod config;
pub mod file_server;
mod http_server;
pub mod logging;
pub mod matcher;
pub mod php_server;
pub mod routes;

pub use app::App;
pub use config::Config;
pub use routes::NativeRoutes;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid configuration: {0}")]
    Config(String),
    #[error("{0}")]
    Io(String),
    #[error("TLS: {0}")]
    Tls(String),
    #[error(transparent)]
    Php(#[from] frankenphp::Error),
}
