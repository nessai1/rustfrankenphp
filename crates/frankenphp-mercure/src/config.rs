//! Hub configuration.

use std::time::Duration;

use jsonwebtoken::{Algorithm, DecodingKey};

/// Path of the hub, defined by the protocol.
pub const HUB_PATH: &str = "/.well-known/mercure";

/// Default issuer identifier trusted by `php-server --mercure`.
pub const DEFAULT_ISSUER: &str = "https://localhost";

/// Recommended name of the cookie carrying the access token.
pub const DEFAULT_COOKIE_NAME: &str = "__Secure-mercure_access_token";

/// Cookie name of the protocol drafts (0.x), accepted in compatibility mode.
pub const LEGACY_COOKIE_NAME: &str = "mercureAuthorization";

/// Errors raised while building a [`Config`] or a [`Hub`](crate::Hub).
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ConfigError {
    #[error("the {0:?} environment variable must be set to use the Mercure hub")]
    MissingEnv(&'static str),
    #[error("invalid value {value:?} for {name}: {message}")]
    InvalidValue {
        name: &'static str,
        value: String,
        message: String,
    },
    #[error("invalid {role} JWT key: {message}")]
    InvalidKey { role: &'static str, message: String },
}

/// Key and algorithm verifying the access tokens of one role.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JwtConfig {
    /// The shared secret for `HS*` algorithms, a PEM encoded public key otherwise.
    pub key: String,
    /// The JWS algorithm name, such as `HS256` or `RS256`.
    pub alg: String,
}

impl JwtConfig {
    pub fn new(key: impl Into<String>, alg: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            alg: alg.into(),
        }
    }

    pub(crate) fn decoding_key(
        &self,
        role: &'static str,
    ) -> Result<(Algorithm, DecodingKey), ConfigError> {
        let invalid = |message: String| ConfigError::InvalidKey { role, message };
        let alg: Algorithm = self
            .alg
            .parse()
            .map_err(|_| invalid(format!("unsupported algorithm {:?}", self.alg)))?;
        let pem = self.key.as_bytes();
        let key = match alg {
            Algorithm::HS256 | Algorithm::HS384 | Algorithm::HS512 => {
                if self.key.is_empty() {
                    return Err(invalid("empty key".into()));
                }
                Ok(DecodingKey::from_secret(pem))
            }
            Algorithm::RS256
            | Algorithm::RS384
            | Algorithm::RS512
            | Algorithm::PS256
            | Algorithm::PS384
            | Algorithm::PS512 => DecodingKey::from_rsa_pem(pem),
            Algorithm::ES256 | Algorithm::ES384 => DecodingKey::from_ec_pem(pem),
            Algorithm::EdDSA => DecodingKey::from_ed_pem(pem),
        }
        .map_err(|e| invalid(e.to_string()))?;
        Ok((alg, key))
    }
}

/// Configuration of the hub.
///
/// The fields mirror the environment variables read by upstream
/// `frankenphp php-server --mercure` and the directives of the reference hub.
#[derive(Clone, Debug)]
pub struct Config {
    /// Verifies publisher tokens. Without it, the POST endpoint is disabled and
    /// updates only come from `mercure_publish()` and [`Hub::publish_json`](crate::Hub::publish_json).
    pub publisher_jwt: Option<JwtConfig>,
    /// Verifies subscriber tokens. Without it, only anonymous subscriptions work.
    pub subscriber_jwt: Option<JwtConfig>,
    /// Identifiers accepted in the `iss` claim.
    pub trusted_issuers: Vec<String>,
    /// Value the `aud` claim must contain. Defaults to the URL of the hub the
    /// client contacted, built from the request.
    pub resource_identifier: Option<String>,
    /// Allows subscribers without an access token (public updates only).
    pub anonymous: bool,
    /// Origins allowed to subscribe cross-origin (`*` allows any origin, without credentials).
    pub cors_origins: Vec<String>,
    /// Origins allowed to publish with the cookie (CSRF protection).
    pub publish_origins: Vec<String>,
    /// Interval between keep-alive comments; `None` disables them.
    pub heartbeat: Option<Duration>,
    /// Maximum lifetime of a subscription connection; `None` disables the limit.
    pub write_timeout: Option<Duration>,
    /// Number of updates kept for `Last-Event-ID` reconciliation; 0 disables history.
    pub history_size: usize,
    /// Number of pending events per subscriber before it is disconnected.
    pub subscriber_buffer: usize,
    /// Name of the cookie carrying the access token.
    pub cookie_name: String,
    /// Accepts the 0.x drafts (version 8) too: `topic` subscribe parameter with URI
    /// templates, `mercure` claim, `mercureAuthorization` cookie, `lastEventID`.
    pub protocol_version_compatibility: Option<u32>,
    /// Maximum size of a publish request body, in bytes.
    pub max_publish_body: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            publisher_jwt: None,
            subscriber_jwt: None,
            trusted_issuers: vec![DEFAULT_ISSUER.to_owned()],
            resource_identifier: None,
            anonymous: false,
            cors_origins: Vec::new(),
            publish_origins: Vec::new(),
            heartbeat: Some(Duration::from_secs(40)),
            write_timeout: Some(Duration::from_secs(600)),
            history_size: 0,
            subscriber_buffer: 1024,
            cookie_name: DEFAULT_COOKIE_NAME.to_owned(),
            protocol_version_compatibility: None,
            max_publish_body: 1024 * 1024,
        }
    }
}

impl Config {
    /// Builds the configuration from the environment, like `php-server --mercure`.
    ///
    /// Required: `MERCURE_PUBLISHER_JWT_KEY`, `MERCURE_SUBSCRIBER_JWT_KEY`.
    /// Optional: `MERCURE_PUBLISHER_JWT_ALG`, `MERCURE_SUBSCRIBER_JWT_ALG` (default `HS256`),
    /// `MERCURE_TRUSTED_ISSUERS` (comma or space separated, default `https://localhost`),
    /// `MERCURE_RESOURCE_IDENTIFIER`. Extensions of this port: `MERCURE_ANONYMOUS`,
    /// `MERCURE_CORS_ORIGINS`, `MERCURE_PUBLISH_ORIGINS` (space or comma separated),
    /// `MERCURE_HEARTBEAT`, `MERCURE_WRITE_TIMEOUT` (durations such as `40s`, `0` disables),
    /// `MERCURE_HISTORY_SIZE`, `MERCURE_PROTOCOL_VERSION_COMPATIBILITY`.
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    /// Same as [`Config::from_env`], reading variables through `lookup`.
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        let get = |name: &str| lookup(name).filter(|v| !v.is_empty());
        let required = |name: &'static str| get(name).ok_or(ConfigError::MissingEnv(name));
        let alg = |name: &str| get(name).unwrap_or_else(|| "HS256".to_owned());

        let mut config = Config {
            publisher_jwt: Some(JwtConfig::new(
                required("MERCURE_PUBLISHER_JWT_KEY")?,
                alg("MERCURE_PUBLISHER_JWT_ALG"),
            )),
            subscriber_jwt: Some(JwtConfig::new(
                required("MERCURE_SUBSCRIBER_JWT_KEY")?,
                alg("MERCURE_SUBSCRIBER_JWT_ALG"),
            )),
            resource_identifier: get("MERCURE_RESOURCE_IDENTIFIER"),
            ..Config::default()
        };

        let issuers = split_list(&get("MERCURE_TRUSTED_ISSUERS").unwrap_or_default());
        if !issuers.is_empty() {
            config.trusted_issuers = issuers;
        }
        if let Some(v) = get("MERCURE_ANONYMOUS") {
            config.anonymous = parse_bool("MERCURE_ANONYMOUS", &v)?;
        }
        if let Some(v) = get("MERCURE_CORS_ORIGINS") {
            config.cors_origins = split_list(&v);
        }
        if let Some(v) = get("MERCURE_PUBLISH_ORIGINS") {
            config.publish_origins = split_list(&v);
        }
        if let Some(v) = get("MERCURE_HEARTBEAT") {
            config.heartbeat = parse_duration("MERCURE_HEARTBEAT", &v)?;
        }
        if let Some(v) = get("MERCURE_WRITE_TIMEOUT") {
            config.write_timeout = parse_duration("MERCURE_WRITE_TIMEOUT", &v)?;
        }
        if let Some(v) = get("MERCURE_HISTORY_SIZE") {
            config.history_size = parse_number("MERCURE_HISTORY_SIZE", &v)?;
        }
        if let Some(v) = get("MERCURE_PROTOCOL_VERSION_COMPATIBILITY") {
            let version: u32 = parse_number("MERCURE_PROTOCOL_VERSION_COMPATIBILITY", &v)?;
            if version != 8 {
                return Err(ConfigError::InvalidValue {
                    name: "MERCURE_PROTOCOL_VERSION_COMPATIBILITY",
                    value: v,
                    message: "only version 8 is supported".into(),
                });
            }
            config.protocol_version_compatibility = Some(version);
        }

        Ok(config)
    }

    pub(crate) fn legacy(&self) -> bool {
        self.protocol_version_compatibility.is_some()
    }
}

fn split_list(value: &str) -> Vec<String> {
    value
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

fn parse_bool(name: &'static str, value: &str) -> Result<bool, ConfigError> {
    match value.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err(ConfigError::InvalidValue {
            name,
            value: value.to_owned(),
            message: "expected a boolean".into(),
        }),
    }
}

fn parse_number<T: std::str::FromStr>(name: &'static str, value: &str) -> Result<T, ConfigError> {
    value.parse().map_err(|_| ConfigError::InvalidValue {
        name,
        value: value.to_owned(),
        message: "expected a non-negative integer".into(),
    })
}

/// Parses `0`, `500ms`, `40s`, `10m`, `1h` or a bare number of seconds.
pub(crate) fn parse_duration(
    name: &'static str,
    value: &str,
) -> Result<Option<Duration>, ConfigError> {
    let invalid = || ConfigError::InvalidValue {
        name,
        value: value.to_owned(),
        message: "expected a duration such as 40s".into(),
    };
    let split = value
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(value.len());
    let (number, unit) = value.split_at(split);
    let number: u64 = number.parse().map_err(|_| invalid())?;
    let duration = match unit {
        "" | "s" => Duration::from_secs(number),
        "ms" => Duration::from_millis(number),
        "m" => Duration::from_secs(number * 60),
        "h" => Duration::from_secs(number * 3600),
        _ => return Err(invalid()),
    };
    Ok((!duration.is_zero()).then_some(duration))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn lookup(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |name| map.get(name).cloned()
    }

    #[test]
    fn requires_keys() {
        assert_eq!(
            Config::from_lookup(lookup(&[])).unwrap_err(),
            ConfigError::MissingEnv("MERCURE_PUBLISHER_JWT_KEY")
        );
        assert_eq!(
            Config::from_lookup(lookup(&[("MERCURE_PUBLISHER_JWT_KEY", "a")])).unwrap_err(),
            ConfigError::MissingEnv("MERCURE_SUBSCRIBER_JWT_KEY")
        );
    }

    #[test]
    fn reads_env() {
        let config = Config::from_lookup(lookup(&[
            ("MERCURE_PUBLISHER_JWT_KEY", "pub"),
            ("MERCURE_SUBSCRIBER_JWT_KEY", "sub"),
            ("MERCURE_SUBSCRIBER_JWT_ALG", "RS256"),
            (
                "MERCURE_TRUSTED_ISSUERS",
                "https://a.example, https://b.example",
            ),
            ("MERCURE_ANONYMOUS", "true"),
            ("MERCURE_CORS_ORIGINS", "https://app.example"),
            ("MERCURE_HEARTBEAT", "15s"),
            ("MERCURE_WRITE_TIMEOUT", "0"),
            ("MERCURE_HISTORY_SIZE", "100"),
        ]))
        .unwrap();
        assert_eq!(config.publisher_jwt, Some(JwtConfig::new("pub", "HS256")));
        assert_eq!(config.subscriber_jwt, Some(JwtConfig::new("sub", "RS256")));
        assert_eq!(
            config.trusted_issuers,
            ["https://a.example", "https://b.example"]
        );
        assert!(config.anonymous);
        assert_eq!(config.cors_origins, ["https://app.example"]);
        assert_eq!(config.heartbeat, Some(Duration::from_secs(15)));
        assert_eq!(config.write_timeout, None);
        assert_eq!(config.history_size, 100);
        assert_eq!(config.trusted_issuers.len(), 2);
    }

    #[test]
    fn defaults_issuer_to_localhost() {
        let config = Config::from_lookup(lookup(&[
            ("MERCURE_PUBLISHER_JWT_KEY", "pub"),
            ("MERCURE_SUBSCRIBER_JWT_KEY", "sub"),
        ]))
        .unwrap();
        assert_eq!(config.trusted_issuers, [DEFAULT_ISSUER]);
        assert!(!config.anonymous);
    }

    #[test]
    fn durations() {
        assert_eq!(
            parse_duration("X", "500ms").unwrap(),
            Some(Duration::from_millis(500))
        );
        assert_eq!(
            parse_duration("X", "2m").unwrap(),
            Some(Duration::from_secs(120))
        );
        assert_eq!(
            parse_duration("X", "30").unwrap(),
            Some(Duration::from_secs(30))
        );
        assert!(parse_duration("X", "1d").is_err());
        assert!(parse_duration("X", "s").is_err());
    }
}
