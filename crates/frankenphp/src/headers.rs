//! Mapping of HTTP request header names to `$_SERVER` keys.
//!
//! Port of upstream `internal/phpheaders`. Common headers get a persistent,
//! pre-built `zend_string` key; other headers are registered through PHP's
//! safe registration, which also sanitizes the name.

use std::collections::HashMap;
use std::sync::OnceLock;

/// Common request headers (lowercase name, PHP variable name).
pub const COMMON_REQUEST_HEADERS: &[(&str, &str)] = &[
    ("accept", "HTTP_ACCEPT"),
    ("accept-charset", "HTTP_ACCEPT_CHARSET"),
    ("accept-encoding", "HTTP_ACCEPT_ENCODING"),
    ("accept-language", "HTTP_ACCEPT_LANGUAGE"),
    (
        "access-control-request-headers",
        "HTTP_ACCESS_CONTROL_REQUEST_HEADERS",
    ),
    (
        "access-control-request-method",
        "HTTP_ACCESS_CONTROL_REQUEST_METHOD",
    ),
    ("authorization", "HTTP_AUTHORIZATION"),
    ("cache-control", "HTTP_CACHE_CONTROL"),
    ("connection", "HTTP_CONNECTION"),
    ("content-disposition", "HTTP_CONTENT_DISPOSITION"),
    ("content-encoding", "HTTP_CONTENT_ENCODING"),
    ("content-length", "HTTP_CONTENT_LENGTH"),
    ("content-type", "HTTP_CONTENT_TYPE"),
    ("cookie", "HTTP_COOKIE"),
    ("date", "HTTP_DATE"),
    ("device-memory", "HTTP_DEVICE_MEMORY"),
    ("dnt", "HTTP_DNT"),
    ("downlink", "HTTP_DOWNLINK"),
    ("dpr", "HTTP_DPR"),
    ("early-data", "HTTP_EARLY_DATA"),
    ("ect", "HTTP_ECT"),
    ("am-i", "HTTP_AM_I"),
    ("expect", "HTTP_EXPECT"),
    ("forwarded", "HTTP_FORWARDED"),
    ("from", "HTTP_FROM"),
    ("if-match", "HTTP_IF_MATCH"),
    ("if-modified-since", "HTTP_IF_MODIFIED_SINCE"),
    ("if-none-match", "HTTP_IF_NONE_MATCH"),
    ("if-range", "HTTP_IF_RANGE"),
    ("if-unmodified-since", "HTTP_IF_UNMODIFIED_SINCE"),
    ("keep-alive", "HTTP_KEEP_ALIVE"),
    ("max-forwards", "HTTP_MAX_FORWARDS"),
    ("origin", "HTTP_ORIGIN"),
    ("pragma", "HTTP_PRAGMA"),
    ("proxy-authorization", "HTTP_PROXY_AUTHORIZATION"),
    ("range", "HTTP_RANGE"),
    ("referer", "HTTP_REFERER"),
    ("rtt", "HTTP_RTT"),
    ("save-data", "HTTP_SAVE_DATA"),
    ("sec-ch-ua", "HTTP_SEC_CH_UA"),
    ("sec-ch-ua-arch", "HTTP_SEC_CH_UA_ARCH"),
    ("sec-ch-ua-bitness", "HTTP_SEC_CH_UA_BITNESS"),
    ("sec-ch-ua-full-version", "HTTP_SEC_CH_UA_FULL_VERSION"),
    (
        "sec-ch-ua-full-version-list",
        "HTTP_SEC_CH_UA_FULL_VERSION_LIST",
    ),
    ("sec-ch-ua-mobile", "HTTP_SEC_CH_UA_MOBILE"),
    ("sec-ch-ua-model", "HTTP_SEC_CH_UA_MODEL"),
    ("sec-ch-ua-platform", "HTTP_SEC_CH_UA_PLATFORM"),
    (
        "sec-ch-ua-platform-version",
        "HTTP_SEC_CH_UA_PLATFORM_VERSION",
    ),
    ("sec-fetch-dest", "HTTP_SEC_FETCH_DEST"),
    ("sec-fetch-mode", "HTTP_SEC_FETCH_MODE"),
    ("sec-fetch-site", "HTTP_SEC_FETCH_SITE"),
    ("sec-fetch-user", "HTTP_SEC_FETCH_USER"),
    ("sec-gpc", "HTTP_SEC_GPC"),
    (
        "service-worker-navigation-preload",
        "HTTP_SERVICE_WORKER_NAVIGATION_PRELOAD",
    ),
    ("te", "HTTP_TE"),
    ("priority", "HTTP_PRIORITY"),
    ("trailer", "HTTP_TRAILER"),
    ("transfer-encoding", "HTTP_TRANSFER_ENCODING"),
    ("upgrade", "HTTP_UPGRADE"),
    (
        "upgrade-insecure-requests",
        "HTTP_UPGRADE_INSECURE_REQUESTS",
    ),
    ("user-agent", "HTTP_USER_AGENT"),
    ("via", "HTTP_VIA"),
    ("viewport-width", "HTTP_VIEWPORT_WIDTH"),
    ("want-digest", "HTTP_WANT_DIGEST"),
    ("warning", "HTTP_WARNING"),
    ("width", "HTTP_WIDTH"),
    ("x-forwarded-for", "HTTP_X_FORWARDED_FOR"),
    ("x-forwarded-host", "HTTP_X_FORWARDED_HOST"),
    ("x-forwarded-path", "HTTP_X_FORWARDED_PATH"),
    ("x-forwarded-prefix", "HTTP_X_FORWARDED_PREFIX"),
    ("x-forwarded-proto", "HTTP_X_FORWARDED_PROTO"),
    ("a-im", "HTTP_A_IM"),
    ("accept-datetime", "HTTP_ACCEPT_DATETIME"),
    ("content-md5", "HTTP_CONTENT_MD5"),
    ("http2-settings", "HTTP_HTTP2_SETTINGS"),
    ("prefer", "HTTP_PREFER"),
    ("x-requested-with", "HTTP_X_REQUESTED_WITH"),
    ("front-end-https", "HTTP_FRONT_END_HTTPS"),
    ("x-http-method-override", "HTTP_X_HTTP_METHOD_OVERRIDE"),
    ("x-att-deviceid", "HTTP_X_ATT_DEVICEID"),
    ("x-wap-profile", "HTTP_X_WAP_PROFILE"),
    ("proxy-connection", "HTTP_PROXY_CONNECTION"),
    ("x-uidh", "HTTP_X_UIDH"),
    ("x-csrf-token", "HTTP_X_CSRF_TOKEN"),
    ("x-request-id", "HTTP_X_REQUEST_ID"),
    ("x-correlation-id", "HTTP_X_CORRELATION_ID"),
    ("cloudflare-visitor", "HTTP_CLOUDFLARE_VISITOR"),
    (
        "cloudfront-viewer-address",
        "HTTP_CLOUDFRONT_VIEWER_ADDRESS",
    ),
    (
        "cloudfront-viewer-country",
        "HTTP_CLOUDFRONT_VIEWER_COUNTRY",
    ),
    ("x-amzn-trace-id", "HTTP_X_AMZN_TRACE_ID"),
    ("x-cloud-trace-context", "HTTP_X_CLOUD_TRACE_CONTEXT"),
    ("cf-ray", "HTTP_CF_RAY"),
    ("cf-visitor", "HTTP_CF_VISITOR"),
    ("cf-request-id", "HTTP_CF_REQUEST_ID"),
    ("cf-ipcountry", "HTTP_CF_IPCOUNTRY"),
    ("x-device-type", "HTTP_X_DEVICE_TYPE"),
    ("x-network-info", "HTTP_X_NETWORK_INFO"),
    ("x-client-id", "HTTP_X_CLIENT_ID"),
    ("x-livewire", "HTTP_X_LIVEWIRE"),
    ("x-real-ip", "HTTP_X_REAL_IP"),
];

/// Persistent `zend_string` keys for common headers, stored as addresses so the
/// map is `Send + Sync`. Created once per process; the strings are never freed.
static COMMON_KEYS: OnceLock<HashMap<&'static str, usize>> = OnceLock::new();

/// Creates the persistent keys. Must run after PHP module startup.
pub(crate) fn init_common_keys() {
    COMMON_KEYS.get_or_init(|| {
        COMMON_REQUEST_HEADERS
            .iter()
            .map(|(name, php_name)| {
                // SAFETY: frankenphp_init_persistent_string copies the bytes into persistent memory.
                let key = unsafe {
                    frankenphp_sys::frankenphp_init_persistent_string(
                        php_name.as_ptr().cast(),
                        php_name.len(),
                    )
                };
                (*name, key as usize)
            })
            .collect()
    });
}

/// Returns the persistent key of a common header (lowercase name).
pub(crate) fn common_key(name: &str) -> Option<*mut frankenphp_sys::zend_string> {
    COMMON_KEYS
        .get()?
        .get(name)
        .map(|&ptr| ptr as *mut frankenphp_sys::zend_string)
}

/// Converts a header name to its NUL-terminated PHP variable name:
/// `x-custom-header` becomes `HTTP_X_CUSTOM_HEADER\0`.
pub fn uncommon_header_key(name: &str) -> Vec<u8> {
    let mut key = Vec::with_capacity(name.len() + 6);
    key.extend_from_slice(b"HTTP_");
    for &c in name.as_bytes() {
        key.push(match c {
            b'a'..=b'z' => c - (b'a' - b'A'),
            b'-' => b'_',
            _ => c,
        });
    }
    key.push(0);
    key
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uncommon_header_name() {
        assert_eq!(uncommon_header_key("x-foo-bar"), b"HTTP_X_FOO_BAR\0");
        assert_eq!(uncommon_header_key("foo_bar.baz"), b"HTTP_FOO_BAR.BAZ\0");
    }

    #[test]
    fn common_headers_are_lowercase_and_unique() {
        let mut seen = std::collections::HashSet::new();
        for (name, php_name) in COMMON_REQUEST_HEADERS {
            assert_eq!(*name, name.to_ascii_lowercase());
            assert!(php_name.starts_with("HTTP_"));
            assert!(seen.insert(*name), "duplicate {name}");
        }
    }
}
