//! Automatic HTTPS: certificates obtained and renewed through ACME with the
//! TLS-ALPN-01 challenge, cached on disk.

use std::path::PathBuf;
use std::sync::Arc;

use futures_util::StreamExt;
use rustls_acme::AcmeConfig;
use rustls_acme::caches::DirCache;
use tokio_util::sync::CancellationToken;

use crate::Error;
use crate::config::AcmeToml;

/// Let's Encrypt production directory, the default CA like Caddy's.
pub const LETS_ENCRYPT_DIRECTORY: &str = "https://acme-v02.api.letsencrypt.org/directory";

/// Resolved ACME settings of a site; equal settings share one certificate manager.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AcmeSettings {
    pub domains: Vec<String>,
    pub contact: Vec<String>,
    pub cache_dir: PathBuf,
    pub directory_url: String,
}

impl AcmeSettings {
    /// Applies the defaults: the site hosts as domains, the data directory
    /// as cache and Let's Encrypt as CA.
    pub fn resolve(acme: &AcmeToml, hosts: &[String]) -> Self {
        let domains = if acme.domains.is_empty() {
            hosts.to_vec()
        } else {
            acme.domains.clone()
        };
        let contact = acme
            .email
            .iter()
            .filter(|e| !e.is_empty())
            .map(|e| {
                if e.starts_with("mailto:") {
                    e.clone()
                } else {
                    format!("mailto:{e}")
                }
            })
            .collect();
        let cache_dir = acme
            .cache_dir
            .as_ref()
            .map(|dir| PathBuf::from(crate::app::absolutize(dir)))
            .unwrap_or_else(default_cache_dir);
        Self {
            domains,
            contact,
            cache_dir,
            directory_url: acme
                .directory_url
                .clone()
                .unwrap_or_else(|| LETS_ENCRYPT_DIRECTORY.to_owned()),
        }
    }
}

/// `$XDG_DATA_HOME/rustfrankenphp/acme`, else `~/.local/share/rustfrankenphp/acme`.
pub fn default_cache_dir() -> PathBuf {
    let base = std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|home| PathBuf::from(home).join(".local/share"))
        })
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("rustfrankenphp").join("acme")
}

/// Loads the cached certificate, then orders and renews it in the background.
/// Dropping the manager stops it.
pub(crate) struct AcmeManager {
    pub settings: AcmeSettings,
    resolver: Arc<rustls_acme::ResolvesServerCertAcme>,
    challenge: Arc<rustls::ServerConfig>,
    stop: CancellationToken,
}

impl AcmeManager {
    /// Must be called within a tokio runtime.
    pub fn start(settings: AcmeSettings) -> Result<Arc<Self>, Error> {
        std::fs::create_dir_all(&settings.cache_dir).map_err(|e| {
            Error::Tls(format!(
                "cannot create the ACME cache directory {}: {e}",
                settings.cache_dir.display()
            ))
        })?;

        let mut state = AcmeConfig::new(&settings.domains)
            .contact(&settings.contact)
            .cache(DirCache::new(settings.cache_dir.clone()))
            .directory(&settings.directory_url)
            .state();
        let resolver = state.resolver();
        let challenge = state.challenge_rustls_config();
        let stop = CancellationToken::new();

        let token = stop.clone();
        let domains = settings.domains.join(",");
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = token.cancelled() => break,
                    event = state.next() => match event {
                        Some(Ok(event)) => tracing::info!(domains, ?event, "ACME"),
                        Some(Err(error)) => tracing::warn!(domains, %error, "ACME"),
                        None => break,
                    },
                }
            }
        });

        Ok(Arc::new(Self {
            settings,
            resolver,
            challenge,
            stop,
        }))
    }

    /// The configuration of regular connections, serving the managed certificate.
    pub fn server_config(&self, http2: bool) -> Result<Arc<rustls::ServerConfig>, Error> {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| Error::Tls(e.to_string()))?
            .with_no_client_auth()
            .with_cert_resolver(self.resolver.clone());
        config.alpn_protocols = crate::http_server::alpn_protocols(http2);
        Ok(Arc::new(config))
    }

    /// The configuration answering TLS-ALPN-01 validation connections.
    pub fn challenge_config(&self) -> Arc<rustls::ServerConfig> {
        self.challenge.clone()
    }
}

impl Drop for AcmeManager {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_defaults() {
        let settings = AcmeSettings::resolve(
            &AcmeToml {
                email: Some("admin@example.com".into()),
                ..Default::default()
            },
            &["example.com".to_owned()],
        );
        assert_eq!(settings.domains, ["example.com"]);
        assert_eq!(settings.contact, ["mailto:admin@example.com"]);
        assert_eq!(settings.directory_url, LETS_ENCRYPT_DIRECTORY);
        assert!(settings.cache_dir.ends_with("rustfrankenphp/acme"));

        let settings = AcmeSettings::resolve(
            &AcmeToml {
                domains: vec!["a.example".into()],
                cache_dir: Some("/tmp/acme".into()),
                directory_url: Some("https://ca.example/dir".into()),
                ..Default::default()
            },
            &["ignored.example".to_owned()],
        );
        assert_eq!(settings.domains, ["a.example"]);
        assert!(settings.contact.is_empty());
        assert_eq!(settings.cache_dir, PathBuf::from("/tmp/acme"));
        assert_eq!(settings.directory_url, "https://ca.example/dir");
    }
}
