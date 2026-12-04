//! TOML configuration. The layout mirrors the Caddyfile: a `[frankenphp]`
//! table for the global `frankenphp` option, Caddy global options at the top
//! level, and one `[[site]]` table per `php_server` block.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Deserializer};

use crate::Error;

/// Default glob of `--watch` and `watch = true`, as upstream.
pub const DEFAULT_WATCH_PATTERN: &str = "./**/*.{env,php,twig,yaml,yml}";
/// Default idle timeout of request body reads.
pub const DEFAULT_REQUEST_BODY_TIMEOUT: Duration = Duration::from_secs(60);
pub const DEFAULT_ADMIN_LISTEN: &str = "127.0.0.1:2019";
pub const DEFAULT_GRACE_PERIOD: Duration = Duration::from_secs(30);
/// Default files watched by `hot_reload`, as upstream.
pub const DEFAULT_HOT_RELOAD_PATTERN: &str =
    "./**/*.{css,env,gif,htm,html,jpg,jpeg,js,mjs,php,png,svg,twig,webp,xml,yaml,yml}";
/// Port of the HTTP to HTTPS redirect listener of automatic HTTPS.
pub const DEFAULT_HTTP_PORT: u16 = 80;

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Global PHP runtime options (Caddy's `frankenphp` global option).
    #[serde(default)]
    pub frankenphp: GlobalConfig,
    #[serde(default)]
    pub admin: AdminConfig,
    #[serde(default)]
    pub log: LogConfig,
    /// Collects the FrankenPHP Prometheus metrics, served by the admin endpoint.
    #[serde(default)]
    pub metrics: bool,
    /// Time the server keeps accepting requests after a shutdown signal.
    #[serde(default)]
    pub shutdown_delay: Option<DurationValue>,
    /// Time in-flight requests get to finish once the listeners are closed.
    #[serde(default)]
    pub grace_period: Option<DurationValue>,
    /// Built-in Mercure hub, mounted on `/.well-known/mercure` of the sites
    /// that don't disable it.
    #[serde(default)]
    pub mercure: Option<MercureConfig>,
    /// Port of the HTTP to HTTPS redirect listener of ACME sites (Caddy's `http_port`).
    pub http_port: Option<u16>,
    /// Automatic HTTPS behavior (Caddy's `auto_https`).
    #[serde(default)]
    pub auto_https: AutoHttps,
    #[serde(default, rename = "site")]
    pub sites: Vec<SiteConfig>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutoHttps {
    /// ACME sites get an HTTP to HTTPS redirect listener on `http_port`.
    #[default]
    On,
    /// No redirect listener.
    DisableRedirects,
}

/// The `[mercure]` table: settings of the built-in hub.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MercureConfig {
    /// Verifies publisher tokens; without it, only `mercure_publish()` publishes.
    pub publisher_jwt: Option<JwtToml>,
    /// Verifies subscriber tokens; without it, only anonymous subscriptions work.
    pub subscriber_jwt: Option<JwtToml>,
    /// Accepted `iss` values; default `["https://localhost"]`.
    #[serde(default)]
    pub trusted_issuers: Vec<String>,
    /// Expected `aud` value; defaults to the URL of the hub the client contacted.
    pub resource_identifier: Option<String>,
    #[serde(default)]
    pub anonymous: bool,
    #[serde(default)]
    pub cors_origins: Vec<String>,
    #[serde(default)]
    pub publish_origins: Vec<String>,
    /// Keep-alive interval; `"0"` disables it. Default 40s.
    pub heartbeat: Option<DurationValue>,
    /// Maximum lifetime of a subscription; `"0"` disables it. Default 600s.
    pub write_timeout: Option<DurationValue>,
    /// Updates kept for `Last-Event-ID` reconciliation; 0 (default) disables history.
    #[serde(default)]
    pub history_size: usize,
    /// Pending events per subscriber before it is disconnected. Default 1024.
    pub subscriber_buffer: Option<usize>,
    /// Name of the cookie carrying the access token.
    pub cookie_name: Option<String>,
    /// `8` also accepts the 0.x drafts of the protocol.
    pub protocol_version_compatibility: Option<u32>,
    /// Maximum size of a publish request body. Default 1MiB.
    pub max_publish_body: Option<ByteSize>,
}

/// Key and algorithm verifying the tokens of one role.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JwtToml {
    /// The shared secret for `HS*` algorithms, a PEM encoded public key otherwise.
    pub key: Option<String>,
    /// Name of an environment variable holding the key, read when the configuration loads.
    pub key_env: Option<String>,
    /// Default `HS256`.
    pub alg: Option<String>,
}

impl JwtToml {
    fn to_hub(&self, role: &str) -> Result<frankenphp_mercure::JwtConfig, Error> {
        let key = match (&self.key, &self.key_env) {
            (Some(key), None) => key.clone(),
            (None, Some(var)) => std::env::var(var)
                .ok()
                .filter(|v| !v.is_empty())
                .ok_or_else(|| {
                    Error::Config(format!(
                        "mercure.{role}_jwt: the {var:?} environment variable is not set"
                    ))
                })?,
            _ => {
                return Err(Error::Config(format!(
                    "mercure.{role}_jwt: exactly one of \"key\" and \"key_env\" must be set"
                )));
            }
        };
        Ok(frankenphp_mercure::JwtConfig::new(
            key,
            self.alg.clone().unwrap_or_else(|| "HS256".to_owned()),
        ))
    }
}

impl MercureConfig {
    /// The hub configuration; fails on missing keys and invalid values.
    pub fn to_hub_config(&self) -> Result<frankenphp_mercure::Config, Error> {
        let mut config = frankenphp_mercure::Config {
            publisher_jwt: self
                .publisher_jwt
                .as_ref()
                .map(|j| j.to_hub("publisher"))
                .transpose()?,
            subscriber_jwt: self
                .subscriber_jwt
                .as_ref()
                .map(|j| j.to_hub("subscriber"))
                .transpose()?,
            resource_identifier: self.resource_identifier.clone(),
            anonymous: self.anonymous,
            cors_origins: self.cors_origins.clone(),
            publish_origins: self.publish_origins.clone(),
            history_size: self.history_size,
            protocol_version_compatibility: self.protocol_version_compatibility,
            ..Default::default()
        };
        if !self.trusted_issuers.is_empty() {
            config.trusted_issuers = self.trusted_issuers.clone();
        }
        if let Some(d) = self.heartbeat {
            config.heartbeat = (!d.0.is_zero()).then_some(d.0);
        }
        if let Some(d) = self.write_timeout {
            config.write_timeout = (!d.0.is_zero()).then_some(d.0);
        }
        if let Some(n) = self.subscriber_buffer {
            config.subscriber_buffer = n;
        }
        if let Some(name) = &self.cookie_name {
            config.cookie_name = name.clone();
        }
        if let Some(size) = self.max_publish_body {
            config.max_publish_body = usize::try_from(size.0).unwrap_or(usize::MAX);
        }
        if let Some(version) = self.protocol_version_compatibility
            && version != 8
        {
            return Err(Error::Config(format!(
                "mercure.protocol_version_compatibility: only version 8 is supported, got {version}"
            )));
        }
        Ok(config)
    }

    /// The TOML equivalent of a hub configuration, e.g. one read from the environment.
    pub fn from_hub_config(config: &frankenphp_mercure::Config) -> Self {
        let jwt = |j: &frankenphp_mercure::JwtConfig| JwtToml {
            key: Some(j.key.clone()),
            key_env: None,
            alg: Some(j.alg.clone()),
        };
        Self {
            publisher_jwt: config.publisher_jwt.as_ref().map(jwt),
            subscriber_jwt: config.subscriber_jwt.as_ref().map(jwt),
            trusted_issuers: config.trusted_issuers.clone(),
            resource_identifier: config.resource_identifier.clone(),
            anonymous: config.anonymous,
            cors_origins: config.cors_origins.clone(),
            publish_origins: config.publish_origins.clone(),
            heartbeat: Some(DurationValue(config.heartbeat.unwrap_or(Duration::ZERO))),
            write_timeout: Some(DurationValue(
                config.write_timeout.unwrap_or(Duration::ZERO),
            )),
            history_size: config.history_size,
            subscriber_buffer: Some(config.subscriber_buffer),
            cookie_name: Some(config.cookie_name.clone()),
            protocol_version_compatibility: config.protocol_version_compatibility,
            max_publish_body: Some(ByteSize(config.max_publish_body as u64)),
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GlobalConfig {
    pub num_threads: Option<usize>,
    pub max_threads: Option<MaxThreadsValue>,
    pub max_wait_time: Option<DurationValue>,
    pub max_idle_time: Option<DurationValue>,
    #[serde(default)]
    pub max_requests: u64,
    #[serde(default)]
    pub php_ini: BTreeMap<String, IniValue>,
    #[serde(default)]
    pub workers: Vec<WorkerToml>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerToml {
    pub file: String,
    pub name: Option<String>,
    /// Number of threads; 0 means twice the number of CPUs.
    #[serde(default)]
    pub num: usize,
    #[serde(default)]
    pub max_threads: usize,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// `true` for the default pattern, or a list of glob patterns.
    #[serde(default)]
    pub watch: Option<WatchValue>,
    /// Caddy path patterns routed to this worker (site workers only).
    #[serde(default, rename = "match")]
    pub match_paths: Vec<String>,
    pub max_consecutive_failures: Option<i32>,
}

impl WorkerToml {
    pub fn new(file: impl Into<String>) -> Self {
        Self {
            file: file.into(),
            name: None,
            num: 0,
            max_threads: 0,
            env: BTreeMap::new(),
            watch: None,
            match_paths: Vec::new(),
            max_consecutive_failures: None,
        }
    }

    pub fn watch_patterns(&self) -> Vec<String> {
        match &self.watch {
            None | Some(WatchValue::Enabled(false)) => Vec::new(),
            Some(WatchValue::Enabled(true)) => vec![DEFAULT_WATCH_PATTERN.to_owned()],
            Some(WatchValue::Patterns(p)) if p.is_empty() => {
                vec![DEFAULT_WATCH_PATTERN.to_owned()]
            }
            Some(WatchValue::Patterns(p)) => p.clone(),
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub enum WatchValue {
    Enabled(bool),
    Patterns(Vec<String>),
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdminConfig {
    #[serde(default = "default_admin_listen")]
    pub listen: String,
    #[serde(default)]
    pub disabled: bool,
}

fn default_admin_listen() -> String {
    DEFAULT_ADMIN_LISTEN.to_owned()
}

impl Default for AdminConfig {
    fn default() -> Self {
        Self {
            listen: default_admin_listen(),
            disabled: false,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogFormat {
    #[default]
    Text,
    Json,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LogConfig {
    #[serde(default)]
    pub format: LogFormat,
    /// A `tracing` filter directive such as `info` or `frankenphp=debug`.
    #[serde(default = "default_log_level")]
    pub level: String,
}

fn default_log_level() -> String {
    "info".to_owned()
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            format: LogFormat::Text,
            level: default_log_level(),
        }
    }
}

/// One `php_server` block and the listeners serving it.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SiteConfig {
    /// Name used for logs and worker names; defaults to the first host or listen address.
    pub name: Option<String>,
    /// Socket addresses, e.g. `127.0.0.1:8080` or `:80` (all interfaces).
    pub listen: Vec<String>,
    /// Host names served by this site when several sites share a listener.
    #[serde(default)]
    pub hosts: Vec<String>,
    /// Document root; defaults to the working directory.
    pub root: Option<String>,
    /// Split extensions; default `[".php"]`.
    pub split: Option<Vec<String>>,
    /// Index file used by the default `try_files`; `off` disables the redirect and the rewrite.
    pub index: Option<String>,
    pub try_files: Option<Vec<String>>,
    /// `true`/`false`, or a table with file server options.
    pub file_server: Option<FileServerValue>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub workers: Vec<WorkerToml>,
    pub resolve_root_symlink: Option<bool>,
    /// Idle timeout of request body reads; `0` disables it. Default 60s.
    pub request_body_timeout: Option<DurationValue>,
    /// Maximum request body size in bytes, or a string such as `10MB`.
    pub max_body_size: Option<ByteSize>,
    pub tls: Option<TlsConfig>,
    /// zstd, br and gzip compression of responses. Default true.
    pub compression: Option<bool>,
    #[serde(default)]
    pub access_log: bool,
    /// Protocols: `h1`, `h2` (with TLS), `h2c` (HTTP/2 over cleartext). Default `["h1", "h2"]`.
    pub protocols: Option<Vec<String>>,
    /// Mounts the `[mercure]` hub on this site. Default true when `[mercure]` is set.
    pub mercure: Option<bool>,
    /// `true` for the default patterns, a list of glob patterns, or a table
    /// with `topic` and `watch`.
    pub hot_reload: Option<HotReloadValue>,
    /// Path patterns answered with 403 before any other route, like the
    /// `deny` rules of an nginx or Apache configuration. Matched
    /// case-insensitively on the cleaned request path (`/bitrix/modules/*`).
    #[serde(default)]
    pub deny: Vec<String>,
    /// Path patterns where PHP is never executed: a request whose script
    /// resolves under them is answered with 403 (upload directories).
    #[serde(default)]
    pub no_php: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum HotReloadValue {
    Enabled(bool),
    Patterns(Vec<String>),
    Options(HotReloadOptions),
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HotReloadOptions {
    /// Mercure topic of the reload events; default derived from the site.
    pub topic: Option<String>,
    #[serde(default)]
    pub watch: Vec<String>,
}

impl SiteConfig {
    pub fn new(listen: impl Into<String>) -> Self {
        Self {
            name: None,
            listen: vec![listen.into()],
            hosts: Vec::new(),
            root: None,
            split: None,
            index: None,
            try_files: None,
            file_server: None,
            env: BTreeMap::new(),
            workers: Vec::new(),
            resolve_root_symlink: None,
            request_body_timeout: None,
            max_body_size: None,
            tls: None,
            compression: None,
            access_log: false,
            protocols: None,
            mercure: None,
            hot_reload: None,
            deny: Vec::new(),
            no_php: Vec::new(),
        }
    }

    /// The explicit topic (if any) and the watched patterns, when hot reload is enabled.
    pub fn hot_reload_settings(&self) -> Option<(Option<String>, Vec<String>)> {
        let (topic, patterns) = match self.hot_reload.as_ref()? {
            HotReloadValue::Enabled(false) => return None,
            HotReloadValue::Enabled(true) => (None, Vec::new()),
            HotReloadValue::Patterns(p) => (None, p.clone()),
            HotReloadValue::Options(o) => {
                (o.topic.clone().filter(|t| !t.is_empty()), o.watch.clone())
            }
        };
        let patterns = if patterns.is_empty() {
            vec![DEFAULT_HOT_RELOAD_PATTERN.to_owned()]
        } else {
            patterns
        };
        Some((topic, patterns))
    }

    /// Whether the `[mercure]` hub is mounted on this site.
    pub fn mercure_enabled(&self, config: &Config) -> bool {
        config.mercure.is_some() && self.mercure.unwrap_or(true)
    }
}

/// Either a certificate and its key (PEM files), or `acme` for certificates
/// obtained automatically (TLS-ALPN-01 challenge).
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TlsConfig {
    pub cert: Option<String>,
    pub key: Option<String>,
    pub acme: Option<AcmeToml>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcmeToml {
    /// Contact address given to the CA.
    pub email: Option<String>,
    /// Names of the certificate; default: the site `hosts`.
    #[serde(default)]
    pub domains: Vec<String>,
    /// Storage of the account and certificates; default
    /// `$XDG_DATA_HOME/rustfrankenphp/acme` (`~/.local/share/rustfrankenphp/acme`).
    pub cache_dir: Option<String>,
    /// ACME directory; default Let's Encrypt production.
    pub directory_url: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub enum FileServerValue {
    Enabled(bool),
    Options(FileServerOptions),
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileServerOptions {
    /// Files to hide: a name without `/` hides any path component matching
    /// it (globs allowed); a path hides that file or directory.
    #[serde(default)]
    pub hide: Vec<String>,
    /// Precompressed sidecar files to look for, in order: `zstd`, `br`, `gzip`.
    #[serde(default)]
    pub precompressed: Vec<String>,
    /// Index files of directories; default `index.html`, `index.txt`.
    pub index_names: Option<Vec<String>>,
}

/// php.ini values may be written as strings, integers or booleans.
#[derive(Clone, Debug)]
pub struct IniValue(pub String);

impl<'de> Deserialize<'de> for IniValue {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        match toml::Value::deserialize(d)? {
            toml::Value::String(s) => Ok(Self(s)),
            toml::Value::Integer(i) => Ok(Self(i.to_string())),
            toml::Value::Float(f) => Ok(Self(f.to_string())),
            toml::Value::Boolean(b) => Ok(Self(if b { "1" } else { "0" }.to_owned())),
            other => Err(serde::de::Error::custom(format!(
                "php_ini values must be strings, numbers or booleans, got {}",
                other.type_str()
            ))),
        }
    }
}

/// A duration written as a string such as `30s`, `500ms`, `1ns` or `0`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DurationValue(pub Duration);

impl<'de> Deserialize<'de> for DurationValue {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        parse_duration(&s)
            .map(Self)
            .map_err(serde::de::Error::custom)
    }
}

pub fn parse_duration(s: &str) -> Result<Duration, String> {
    let s = s.trim();
    if s == "0" {
        return Ok(Duration::ZERO);
    }
    humantime::parse_duration(s)
        .map_err(|e| format!("invalid duration {s:?} ({e}), expected a value such as \"30s\""))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MaxThreadsValue {
    Count(usize),
    Auto,
}

impl<'de> Deserialize<'de> for MaxThreadsValue {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        match toml::Value::deserialize(d)? {
            toml::Value::Integer(i) if i >= 0 => Ok(Self::Count(i as usize)),
            toml::Value::String(s) if s == "auto" => Ok(Self::Auto),
            other => Err(serde::de::Error::custom(format!(
                "max_threads must be a non-negative integer or \"auto\", got {other}"
            ))),
        }
    }
}

/// A size in bytes: an integer or a string with a unit (`KB`, `MB`, `GB`,
/// `KiB`, `MiB`, `GiB`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ByteSize(pub u64);

impl<'de> Deserialize<'de> for ByteSize {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        match toml::Value::deserialize(d)? {
            toml::Value::Integer(i) if i >= 0 => Ok(Self(i as u64)),
            toml::Value::String(s) => parse_byte_size(&s)
                .map(Self)
                .map_err(serde::de::Error::custom),
            other => Err(serde::de::Error::custom(format!(
                "invalid size {other}, expected a number of bytes or a string such as \"10MB\""
            ))),
        }
    }
}

pub fn parse_byte_size(s: &str) -> Result<u64, String> {
    let s = s.trim();
    let split = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let (number, unit) = s.split_at(split);
    let number: u64 = number.parse().map_err(|_| format!("invalid size {s:?}"))?;
    let multiplier: u64 = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "kb" | "k" => 1_000,
        "mb" | "m" => 1_000_000,
        "gb" | "g" => 1_000_000_000,
        "kib" => 1 << 10,
        "mib" => 1 << 20,
        "gib" => 1 << 30,
        _ => return Err(format!("invalid size unit in {s:?}")),
    };
    number
        .checked_mul(multiplier)
        .ok_or_else(|| format!("size {s:?} is too large"))
}

impl Config {
    pub fn from_toml_str(s: &str) -> Result<Self, Error> {
        let config: Self = toml::from_str(s).map_err(|e| Error::Config(e.to_string()))?;
        config.validate()?;
        Ok(config)
    }

    pub fn from_file(path: &Path) -> Result<Self, Error> {
        let content = std::fs::read_to_string(path).map_err(|e| {
            Error::Config(format!("cannot read config file {}: {e}", path.display()))
        })?;
        toml::from_str::<Self>(&content)
            .map_err(|e| Error::Config(format!("{}: {e}", path.display())))
            .and_then(|config| {
                config.validate()?;
                Ok(config)
            })
    }

    /// Checks what the runtime cannot check by itself.
    pub fn validate(&self) -> Result<(), Error> {
        let global = &self.frankenphp;

        if let (Some(num), Some(MaxThreadsValue::Count(max))) =
            (global.num_threads, global.max_threads)
            && max > 0
            && num > 0
            && max < num
        {
            return Err(Error::Config(
                "\"max_threads\" must be greater than or equal to \"num_threads\"".into(),
            ));
        }

        let mut files = Vec::new();
        for worker in &global.workers {
            validate_worker(worker, "frankenphp.workers")?;
            if !worker.match_paths.is_empty() {
                return Err(Error::Config(format!(
                    "\"match\" can only be used in a site worker, not in a global one: {:?}",
                    worker.file
                )));
            }
            if files.contains(&&worker.file) {
                return Err(Error::Config(format!(
                    "global workers must not have duplicate filenames: {:?}",
                    worker.file
                )));
            }
            files.push(&worker.file);
        }

        if let Some(mercure) = &self.mercure {
            let hub = mercure.to_hub_config()?;
            frankenphp_mercure::Hub::new(hub)
                .map_err(|e| Error::Config(format!("mercure: {e}")))?;
        }
        if self.http_port == Some(0) {
            return Err(Error::Config("\"http_port\" must not be 0".into()));
        }

        if !self.admin.disabled {
            parse_listen_address(&self.admin.listen)
                .map_err(|e| Error::Config(format!("admin.listen: {e}")))?;
        }

        for (i, site) in self.sites.iter().enumerate() {
            let ctx = format!("site[{i}]");
            if site.listen.is_empty() {
                return Err(Error::Config(format!(
                    "{ctx}: \"listen\" must contain at least one address"
                )));
            }
            for addr in &site.listen {
                parse_listen_address(addr).map_err(|e| Error::Config(format!("{ctx}: {e}")))?;
            }
            if let Some(split) = &site.split {
                if split.is_empty() {
                    return Err(Error::Config(format!(
                        "{ctx}: \"split\" must contain at least one extension"
                    )));
                }
                if split.iter().any(|s| !s.is_ascii() || s.is_empty()) {
                    return Err(Error::Config(format!(
                        "{ctx}: split extensions must be non-empty ASCII strings"
                    )));
                }
            }
            if let Some(index) = &site.index
                && index.is_empty()
            {
                return Err(Error::Config(format!(
                    "{ctx}: \"index\" must be a file name or \"off\""
                )));
            }
            if let Some(try_files) = &site.try_files
                && try_files.is_empty()
            {
                return Err(Error::Config(format!(
                    "{ctx}: \"try_files\" must contain at least one entry"
                )));
            }
            if let Some(FileServerValue::Options(options)) = &site.file_server {
                for encoding in &options.precompressed {
                    if !matches!(encoding.as_str(), "zstd" | "br" | "gzip") {
                        return Err(Error::Config(format!(
                            "{ctx}: unknown precompressed encoding {encoding:?} (allowed: zstd, br, gzip)"
                        )));
                    }
                }
            }
            if let Some(protocols) = &site.protocols {
                for p in protocols {
                    if !matches!(p.as_str(), "h1" | "h2" | "h2c") {
                        return Err(Error::Config(format!(
                            "{ctx}: unknown protocol {p:?} (allowed: h1, h2, h2c)"
                        )));
                    }
                }
                if !protocols.iter().any(|p| p == "h1") {
                    return Err(Error::Config(format!("{ctx}: \"h1\" cannot be disabled")));
                }
            }

            if let Some(tls) = &site.tls {
                match (&tls.cert, &tls.key, &tls.acme) {
                    (Some(_), Some(_), None) => {}
                    (None, None, Some(acme)) => {
                        if acme.domains.is_empty() && site.hosts.is_empty() {
                            return Err(Error::Config(format!(
                                "{ctx}: tls.acme needs \"domains\" or site \"hosts\""
                            )));
                        }
                        if acme
                            .domains
                            .iter()
                            .chain(&site.hosts)
                            .any(|d| d.contains('*'))
                        {
                            return Err(Error::Config(format!(
                                "{ctx}: tls.acme cannot obtain wildcard certificates (TLS-ALPN-01 challenge)"
                            )));
                        }
                    }
                    _ => {
                        return Err(Error::Config(format!(
                            "{ctx}: tls needs either \"cert\" and \"key\", or \"acme\""
                        )));
                    }
                }
            }
            if site.hot_reload_settings().is_some() && !site.mercure_enabled(self) {
                return Err(Error::Config(format!(
                    "{ctx}: unable to enable hot reloading: no Mercure hub configured"
                )));
            }

            let mut files = Vec::new();
            for worker in &site.workers {
                validate_worker(worker, &format!("{ctx}.workers"))?;
                if files.contains(&&worker.file) {
                    return Err(Error::Config(format!(
                        "{ctx}: workers of a site must not have duplicate filenames: {:?}",
                        worker.file
                    )));
                }
                if worker.match_paths.is_empty() {
                    files.push(&worker.file);
                }
            }
        }

        Ok(())
    }
}

fn validate_worker(worker: &WorkerToml, ctx: &str) -> Result<(), Error> {
    if worker.file.is_empty() {
        return Err(Error::Config(format!(
            "{ctx}: the \"file\" argument must be specified"
        )));
    }
    if let Some(max) = worker.max_consecutive_failures
        && max < -1
    {
        return Err(Error::Config(format!(
            "{ctx}: max_consecutive_failures must be >= -1"
        )));
    }
    Ok(())
}

/// Parses `host:port`, `:port` (all interfaces) or `[v6]:port`.
pub fn parse_listen_address(addr: &str) -> Result<std::net::SocketAddr, String> {
    use std::net::ToSocketAddrs;

    let normalized = match addr.strip_prefix(':') {
        Some(port) => format!("0.0.0.0:{port}"),
        None => addr.to_owned(),
    };
    normalized
        .to_socket_addrs()
        .map_err(|e| format!("invalid listen address {addr:?}: {e}"))?
        .next()
        .ok_or_else(|| format!("listen address {addr:?} does not resolve"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_complete_config() {
        let config = Config::from_toml_str(
            r#"
            metrics = true
            shutdown_delay = "500ms"

            [frankenphp]
            num_threads = 2
            max_threads = "auto"
            max_wait_time = "1ns"
            php_ini = { memory_limit = 10000000, "upload_max_filesize" = "100M" }

            [[frankenphp.workers]]
            file = "worker.php"
            num = 1
            env = { FOO = "bar" }
            watch = true

            [admin]
            listen = "127.0.0.1:0"

            [[site]]
            listen = ["127.0.0.1:0"]
            root = "public"
            max_body_size = "1MiB"
            request_body_timeout = "0"
            file_server = { hide = ["secret.txt"] }

            [[site.workers]]
            file = "w.php"
            match = ["/api/*"]
            "#,
        )
        .unwrap();

        assert_eq!(config.frankenphp.max_threads, Some(MaxThreadsValue::Auto));
        assert_eq!(
            config.frankenphp.max_wait_time,
            Some(DurationValue(Duration::from_nanos(1)))
        );
        assert_eq!(config.frankenphp.php_ini["memory_limit"].0, "10000000");
        assert_eq!(
            config.frankenphp.workers[0].watch_patterns(),
            vec![DEFAULT_WATCH_PATTERN]
        );
        assert_eq!(config.sites[0].max_body_size, Some(ByteSize(1 << 20)));
        assert_eq!(
            config.sites[0].request_body_timeout,
            Some(DurationValue(Duration::ZERO))
        );
    }

    #[test]
    fn rejects_invalid_configs() {
        let err = |s: &str| Config::from_toml_str(s).unwrap_err().to_string();

        assert!(err("[frankenphp]\nmax_threads = \"many\"").contains("max_threads"));
        assert!(err("[frankenphp]\nmax_wait_time = \"soon\"").contains("invalid duration"));
        assert!(err("[frankenphp]\nnum_threads = 4\nmax_threads = 2").contains("max_threads"));
        assert!(err("unknown = 1").contains("unknown field"));
        assert!(
            err("[[frankenphp.workers]]\nfile = \"a.php\"\nmatch = [\"/a\"]")
                .contains("\"match\" can only be used")
        );
        assert!(
            err(
                "[[frankenphp.workers]]\nfile = \"a.php\"\n[[frankenphp.workers]]\nfile = \"a.php\""
            )
            .contains("duplicate")
        );
        assert!(err("[[site]]\nlisten = []").contains("at least one address"));
        assert!(err("[[site]]\nlisten = [\"nope\"]").contains("invalid listen address"));
        assert!(err("[[site]]\nlisten = [\":80\"]\nsplit = []").contains("split"));
    }

    #[test]
    fn mercure_and_hot_reload() {
        let config = Config::from_toml_str(
            r#"
            [mercure]
            publisher_jwt = { key = "pub" }
            subscriber_jwt = { key = "sub", alg = "HS512" }
            anonymous = true
            cors_origins = ["https://app.example"]
            heartbeat = "0"
            history_size = 5
            max_publish_body = "2KiB"

            [[site]]
            listen = [":80"]
            hot_reload = ["src/**/*.php"]

            [[site]]
            listen = [":81"]
            mercure = false

            [[site]]
            listen = [":82"]
            hot_reload = { topic = "t", watch = [] }
            "#,
        )
        .unwrap();
        let hub = config.mercure.as_ref().unwrap().to_hub_config().unwrap();
        assert_eq!(
            hub.subscriber_jwt,
            Some(frankenphp_mercure::JwtConfig::new("sub", "HS512"))
        );
        assert_eq!(hub.publisher_jwt.as_ref().unwrap().alg, "HS256");
        assert!(hub.anonymous);
        assert_eq!(hub.heartbeat, None);
        assert_eq!(hub.history_size, 5);
        assert_eq!(hub.max_publish_body, 2048);
        assert_eq!(hub.trusted_issuers, [frankenphp_mercure::DEFAULT_ISSUER]);
        assert_eq!(
            MercureConfig::from_hub_config(&hub)
                .to_hub_config()
                .unwrap()
                .heartbeat,
            None
        );

        assert!(config.sites[0].mercure_enabled(&config));
        assert!(!config.sites[1].mercure_enabled(&config));
        assert_eq!(
            config.sites[0].hot_reload_settings(),
            Some((None, vec!["src/**/*.php".to_owned()]))
        );
        assert_eq!(config.sites[1].hot_reload_settings(), None);
        assert_eq!(
            config.sites[2].hot_reload_settings(),
            Some((
                Some("t".to_owned()),
                vec![DEFAULT_HOT_RELOAD_PATTERN.to_owned()]
            ))
        );

        let err = |s: &str| Config::from_toml_str(s).unwrap_err().to_string();
        assert!(err("[mercure]\nprotocol_version_compatibility = 7").contains("version 8"));
        assert!(err("[mercure]\npublisher_jwt = { alg = \"HS256\" }").contains("key_env"));
        assert!(
            err("[mercure]\nsubscriber_jwt = { key = \"k\", alg = \"XX1\" }")
                .contains("unsupported algorithm")
        );
        assert!(err("[[site]]\nlisten = [\":80\"]\nhot_reload = true").contains("Mercure"));
    }

    #[test]
    fn byte_sizes() {
        assert_eq!(parse_byte_size("10MB").unwrap(), 10_000_000);
        assert_eq!(parse_byte_size("1KiB").unwrap(), 1024);
        assert_eq!(parse_byte_size("42").unwrap(), 42);
        assert!(parse_byte_size("1XB").is_err());
    }
}
