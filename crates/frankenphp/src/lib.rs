//! PHP embedded in a Rust host: a port of FrankenPHP.
//!
//! The PHP side (SAPI, request lifecycle, worker mode) is the upstream
//! FrankenPHP C layer, compiled by `frankenphp-sys`. This crate implements the
//! host: thread orchestration, request dispatch and the CGI layer.
//!
//! ```no_run
//! # async fn example() -> Result<(), frankenphp::Error> {
//! frankenphp::init(frankenphp::Config::default())?;
//! let server = frankenphp::Server::new("/var/www/public")?;
//! let request = http::Request::get("/index.php").body(http_body_util::Empty::<bytes::Bytes>::new()).unwrap();
//! let response = server.handle(request, Default::default()).await?;
//! frankenphp::shutdown();
//! # Ok(())
//! # }
//! ```

mod callbacks;
pub mod cgi;
mod cli;
mod context;
mod debug;
mod embed;
mod error;
mod extension;
mod headers;
mod logfmt;
mod memory;
mod mercure;
pub mod metrics;
mod phpinfo;
mod pool;
mod prometheus_metrics;
mod runtime;
mod scaling;
mod server;
mod thread;
mod value;
mod watcher;
mod worker;
mod zval;

pub use cli::{execute_code_cli, execute_script_cli};
pub use context::{ConnectionInfo, TlsInfo};
pub use debug::{DebugState, ThreadDebugState, debug_state};
pub use embed::{embedded_app_path, extract_embedded_app, remove_embedded_app};
pub use error::{Error, Rejection};
pub use extension::WorkersHandle;
pub use metrics::{Metrics, StopReason};
pub use phpinfo::add_phpinfo_entry;
pub use prometheus;
pub use prometheus_metrics::PrometheusMetrics;
pub use runtime::{
    Config, HotReload, MaxThreads, PhpVersion, init, register_extension, is_running, php_version, restart_workers, shutdown,
    validate,
};
pub use mercure::{MercureError, MercureHub, MercureUpdate, SharedMercureHub};
pub use server::{InformationalHook, MercureHubHandle, RequestOptions, ResponseBody, Server};
pub use value::{ArrayKey, PhpValue};
pub use worker::{DEFAULT_MAX_CONSECUTIVE_FAILURES, RequestMatcher, WorkerConfig};
