//! Command line interface: `run`, `reload`, `php-server`, `php-cli` and `version`.

use std::path::{Path, PathBuf};

use clap::{Args, Parser, Subcommand};

use crate::config::{
    AcmeToml, AdminConfig, Config, DEFAULT_WATCH_PATTERN, LogConfig, MercureConfig, SiteConfig,
    TlsConfig, WatchValue, WorkerToml,
};

#[derive(Debug, Parser)]
#[command(
    name = "rustfrankenphp",
    about = "FrankenPHP: the modern PHP app server, in Rust"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Starts the server with a TOML configuration file.
    Run {
        /// Configuration file.
        #[arg(long, short = 'c')]
        config: PathBuf,
    },
    /// Changes the configuration of the running server through its admin endpoint (`POST /load`).
    Reload {
        /// Configuration file.
        #[arg(long, short = 'c')]
        config: PathBuf,
        /// Admin endpoint address; default: the `[admin]` listen address of the configuration.
        #[arg(long)]
        address: Option<String>,
    },
    /// Spins up a production-ready PHP server.
    PhpServer(PhpServerArgs),
    /// Runs a PHP script like the CLI SAPI: `php-cli script.php [args...]` or `php-cli -r <code>`.
    PhpCli {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Prints the version.
    Version,
}

#[derive(Debug, Args)]
pub struct PhpServerArgs {
    /// Domain name at which to serve the files, with automatic HTTPS (ACME).
    #[arg(long, short = 'd')]
    pub domain: Option<String>,
    /// The path to the root of the site.
    #[arg(long, short = 'r')]
    pub root: Option<String>,
    /// The address to which to bind the listener.
    #[arg(long, short = 'l')]
    pub listen: Option<String>,
    /// Worker script, optionally followed by the number of threads: `file.php[,num]`.
    #[arg(long, short = 'w')]
    pub worker: Vec<String>,
    /// Glob pattern of directories and files to watch for changes (applies to the first worker).
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = DEFAULT_WATCH_PATTERN)]
    pub watch: Vec<String>,
    /// Enable the access log.
    #[arg(long, short = 'a')]
    pub access_log: bool,
    /// Enable verbose debug logs.
    #[arg(long, short = 'v')]
    pub debug: bool,
    /// Disable Zstandard, Brotli and Gzip compression.
    #[arg(long)]
    pub no_compress: bool,
    /// Enable the built-in Mercure.rocks hub, configured from the `MERCURE_*` environment variables.
    #[arg(long, short = 'm')]
    pub mercure: bool,
}

impl PhpServerArgs {
    /// Builds the configuration equivalent to upstream `php-server`.
    pub fn to_config(&self) -> Result<Config, String> {
        let mut workers = Vec::new();
        for worker in &self.worker {
            let (file, num) = match worker.split_once(',') {
                Some((file, num)) => (file, num.trim().parse().unwrap_or(0)),
                None => (worker.as_str(), 0),
            };
            let mut w = WorkerToml::new(file);
            w.num = num;
            workers.push(w);
        }
        if let Some(first) = workers.first_mut()
            && !self.watch.is_empty()
        {
            first.watch = Some(WatchValue::Patterns(self.watch.clone()));
        }

        let default_listen = if self.domain.is_some() { ":443" } else { ":80" };
        let mut site = SiteConfig::new(
            self.listen
                .clone()
                .unwrap_or_else(|| default_listen.to_owned()),
        );
        if let Some(domain) = &self.domain {
            site.hosts = vec![domain.clone()];
            site.tls = Some(TlsConfig {
                acme: Some(AcmeToml {
                    domains: vec![domain.clone()],
                    ..Default::default()
                }),
                ..Default::default()
            });
        }
        site.root = self.root.clone();
        site.compression = Some(!self.no_compress);
        site.access_log = self.access_log;

        let mut config = Config {
            admin: AdminConfig {
                disabled: true,
                ..Default::default()
            },
            log: LogConfig {
                level: if self.debug { "debug" } else { "info" }.to_owned(),
                ..Default::default()
            },
            sites: vec![site],
            ..Default::default()
        };
        config.frankenphp.workers = workers;
        if self.mercure {
            let hub = frankenphp_mercure::Config::from_env().map_err(|e| e.to_string())?;
            config.mercure = Some(MercureConfig::from_hub_config(&hub));
        }
        Ok(config)
    }
}

/// `reload`: posts the configuration file to the admin endpoint of the running server.
pub async fn reload(config: &Path, address: Option<&str>) -> Result<(), String> {
    use http_body_util::{BodyExt, Full};

    let content = std::fs::read_to_string(config)
        .map_err(|e| format!("cannot read config file {}: {e}", config.display()))?;
    let address = match address {
        Some(address) => address.to_owned(),
        None => {
            let parsed: Config =
                toml::from_str(&content).map_err(|e| format!("{}: {e}", config.display()))?;
            if parsed.admin.disabled {
                return Err(
                    "the admin endpoint of this configuration is disabled; pass --address".into(),
                );
            }
            parsed.admin.listen
        }
    };
    let address = address
        .strip_prefix("http://")
        .unwrap_or(&address)
        .trim_end_matches('/')
        .to_owned();
    let socket = crate::config::parse_listen_address(&address)?;
    // `:port` means all interfaces for listening; connect through loopback.
    let socket = if socket.ip().is_unspecified() {
        std::net::SocketAddr::from(([127, 0, 0, 1], socket.port()))
    } else {
        socket
    };

    let stream = tokio::net::TcpStream::connect(socket)
        .await
        .map_err(|e| format!("cannot connect to the admin endpoint {address}: {e}"))?;
    let (mut sender, connection) =
        hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(stream))
            .await
            .map_err(|e| format!("admin endpoint {address}: {e}"))?;
    tokio::spawn(connection);

    let request = http::Request::post("/load")
        .header(http::header::HOST, &address)
        .header(http::header::CONTENT_TYPE, "application/toml")
        .body(Full::new(bytes::Bytes::from(content)))
        .map_err(|e| e.to_string())?;
    let response = sender
        .send_request(request)
        .await
        .map_err(|e| format!("admin endpoint {address}: {e}"))?;
    let status = response.status();
    let body = response
        .into_body()
        .collect()
        .await
        .map(|b| b.to_bytes())
        .unwrap_or_default();
    if status.is_success() {
        return Ok(());
    }
    let body = String::from_utf8_lossy(&body);
    let message = serde_json::from_str::<serde_json::Value>(&body)
        .ok()
        .and_then(|v| v["error"].as_str().map(str::to_owned))
        .unwrap_or_else(|| body.into_owned());
    Err(format!("reload failed ({status}): {message}"))
}
