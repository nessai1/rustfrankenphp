//! Topics, topic matchers and update field validation.

use icu_properties::CodePointMapData;
use icu_properties::props::GeneralCategory;
use url::Url;
use urlpattern::{UrlPattern, UrlPatternInit, UrlPatternMatchInput};

use crate::uritemplate::UriTemplate;

/// Maximum length of a single topic matcher pattern.
pub const MAX_PATTERN_LEN: usize = 2048;

/// The matcher type of a topic matcher.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MatcherType {
    Exact,
    UrlPattern,
}

impl MatcherType {
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "exact" => Some(Self::Exact),
            "urlpattern" => Some(Self::UrlPattern),
            _ => None,
        }
    }
}

/// A compiled topic matcher (a subscription or a grant of an access token).
#[derive(Debug)]
pub enum Matcher {
    /// The reserved `*` value, matching every topic.
    Wildcard,
    Exact(String),
    UrlPattern(Box<UrlPattern>),
    /// A URI template selector of the 0.x drafts.
    UriTemplate(UriTemplate),
}

impl Matcher {
    /// Compiles a matcher; relative URL patterns are resolved against `base`.
    pub fn new(kind: MatcherType, pattern: &str, base: &Url) -> Result<Self, String> {
        check_value(pattern)?;
        if pattern.len() > MAX_PATTERN_LEN {
            return Err(format!("matcher longer than {MAX_PATTERN_LEN} bytes"));
        }
        if pattern == "*" {
            return Ok(Self::Wildcard);
        }
        match kind {
            MatcherType::Exact => Ok(Self::Exact(pattern.to_owned())),
            MatcherType::UrlPattern => {
                let init = UrlPatternInit::parse_constructor_string::<regex::Regex>(
                    pattern,
                    Some(base.clone()),
                )
                .map_err(|e| format!("invalid URL pattern: {e}"))?;
                let compiled = <UrlPattern>::parse(init, Default::default())
                    .map_err(|e| format!("invalid URL pattern: {e}"))?;
                // Regexp groups are refused to bound the matching cost.
                if compiled.has_regexp_groups() {
                    return Err("URL patterns with regexp groups are not supported".into());
                }
                Ok(Self::UrlPattern(Box::new(compiled)))
            }
        }
    }

    /// Compiles a topic selector of the 0.x drafts: `*`, a URI template or an exact topic.
    pub fn legacy(selector: &str) -> Result<Self, String> {
        check_value(selector)?;
        if selector.len() > MAX_PATTERN_LEN {
            return Err(format!("selector longer than {MAX_PATTERN_LEN} bytes"));
        }
        if selector == "*" {
            return Ok(Self::Wildcard);
        }
        if selector.contains('{')
            && let Some(template) = UriTemplate::parse(selector)
        {
            return Ok(Self::UriTemplate(template));
        }
        Ok(Self::Exact(selector.to_owned()))
    }

    /// Whether `topic` matches; relative topics are resolved against `base`.
    pub fn matches(&self, topic: &str, base: &Url) -> bool {
        match self {
            Self::Wildcard => true,
            Self::Exact(exact) => exact == topic,
            Self::UriTemplate(template) => template.matches(topic),
            Self::UrlPattern(pattern) => match Url::options().base_url(Some(base)).parse(topic) {
                Ok(url) => pattern
                    .test(UrlPatternMatchInput::Url(url))
                    .unwrap_or(false),
                Err(_) => false,
            },
        }
    }
}

/// Whether one of `matchers` matches one of `topics`.
pub fn any_match(matchers: &[Matcher], topics: &[String], base: &Url) -> bool {
    topics
        .iter()
        .any(|topic| matchers.iter().any(|m| m.matches(topic, base)))
}

fn is_forbidden_char(c: char) -> bool {
    c.is_control() || CodePointMapData::<GeneralCategory>::new().get(c) == GeneralCategory::Format
}

/// Rejects C0/C1 control characters, DEL and format (Cf) characters.
pub fn check_value(value: &str) -> Result<(), String> {
    match value.chars().find(|c| is_forbidden_char(*c)) {
        Some(c) => Err(format!("forbidden character U+{:04X}", c as u32)),
        None => Ok(()),
    }
}

/// Validates a published topic (see the publication section of the spec).
pub fn validate_topic(topic: &str, hub_url: &Url) -> Result<(), String> {
    check_value(topic).map_err(|e| format!("{topic:?}: invalid topic: {e}"))?;
    if topic == "*" {
        return Err(format!(
            "{topic:?}: the wildcard topic is reserved for subscriptions"
        ));
    }
    if addresses_hub(topic, hub_url) {
        return Err(format!(
            "{topic:?}: topic value resolves into the reserved {:?} namespace",
            hub_url.path()
        ));
    }
    Ok(())
}

/// Whether `topic`, resolved against the hub URL, addresses the hub namespace.
fn addresses_hub(topic: &str, hub_url: &Url) -> bool {
    let normalized = decode_unreserved(topic);
    let Ok(resolved) = Url::options().base_url(Some(hub_url)).parse(&normalized) else {
        return false;
    };
    let hub_path = hub_url.path().trim_end_matches('/');
    let path = resolved.path();
    path == hub_path
        || path
            .strip_prefix(hub_path)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Decodes the percent-encoded octets that correspond to unreserved characters.
fn decode_unreserved(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = String::with_capacity(value.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2]))
            && let byte = hi << 4 | lo
            && (byte.is_ascii_alphanumeric() || b"-._~".contains(&byte))
        {
            out.push(byte as char);
            i += 3;
            continue;
        }
        let c = value[i..].chars().next().unwrap_or_default();
        out.push(c);
        i += c.len_utf8().max(1);
    }
    out
}

/// Validates the data of an update (UTF-8 is guaranteed by `&str`).
pub fn check_data(data: &str) -> Result<(), String> {
    if data.contains('\0') {
        return Err("\"data\" field must not contain NUL bytes".into());
    }
    Ok(())
}

fn hex(b: u8) -> Option<u8> {
    (b as char).to_digit(16).map(|d| d as u8)
}

/// Validates an event ID supplied by a publisher.
pub fn validate_id(id: &str) -> Result<(), String> {
    let printable = id.bytes().all(|b| (0x20..=0x7e).contains(&b));
    if id.starts_with('#')
        || id == "earliest"
        || !printable
        || id.starts_with(' ')
        || id.ends_with(' ')
    {
        return Err("\"id\" field must be printable ASCII without surrounding spaces, must not start with \"#\" and must not be \"earliest\"".into());
    }
    Ok(())
}

/// Validates an event type.
pub fn validate_type(event_type: &str) -> Result<(), String> {
    check_value(event_type).map_err(|e| format!("invalid \"type\" field: {e}"))?;
    if event_type == "mercure" {
        return Err("the \"mercure\" event type is reserved for the hub".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Url {
        Url::parse("https://example.com/.well-known/mercure").unwrap()
    }

    fn matches(kind: MatcherType, pattern: &str, topic: &str) -> bool {
        Matcher::new(kind, pattern, &base())
            .unwrap()
            .matches(topic, &base())
    }

    #[test]
    fn exact_matching_is_byte_for_byte() {
        assert!(matches(
            MatcherType::Exact,
            "https://example.com/foo",
            "https://example.com/foo"
        ));
        assert!(!matches(
            MatcherType::Exact,
            "https://example.com/foo",
            "https://example.com/Foo"
        ));
        assert!(!matches(
            MatcherType::Exact,
            "https://example.com/foo",
            "https://EXAMPLE.com/foo"
        ));
        assert!(!matches(
            MatcherType::Exact,
            "/foo",
            "https://example.com/foo"
        ));
        assert!(matches(MatcherType::Exact, "bar", "bar"));
    }

    #[test]
    fn wildcard_matches_everything() {
        assert!(matches(MatcherType::Exact, "*", "anything"));
        assert!(matches(
            MatcherType::UrlPattern,
            "*",
            "https://example.com/x"
        ));
        assert!(Matcher::legacy("*").unwrap().matches("x", &base()));
    }

    #[test]
    fn url_patterns() {
        let p = "https://example.com/books/:id";
        assert!(matches(
            MatcherType::UrlPattern,
            p,
            "https://example.com/books/1"
        ));
        assert!(!matches(
            MatcherType::UrlPattern,
            p,
            "https://example.com/books/1/reviews"
        ));
        assert!(!matches(
            MatcherType::UrlPattern,
            p,
            "https://example.org/books/1"
        ));
        assert!(matches(
            MatcherType::UrlPattern,
            "https://example.com/users/42/*",
            "https://example.com/users/42/books/1"
        ));
        // Relative patterns and topics are resolved against the hub URL.
        assert!(matches(
            MatcherType::UrlPattern,
            "/books/:id",
            "https://example.com/books/7"
        ));
        assert!(matches(MatcherType::UrlPattern, "/books/:id", "/books/7"));
        assert!(!matches(MatcherType::UrlPattern, p, "not a url \u{20}%%"));
    }

    #[test]
    fn url_patterns_reject_regexp_groups() {
        assert!(
            Matcher::new(
                MatcherType::UrlPattern,
                "https://example.com/(a+)+",
                &base()
            )
            .is_err()
        );
        assert!(
            Matcher::new(
                MatcherType::UrlPattern,
                "https://example.com/:id(\\d+)",
                &base()
            )
            .is_err()
        );
    }

    #[test]
    fn legacy_uri_templates() {
        let m = Matcher::legacy("https://example.com/books/{id}").unwrap();
        assert!(matches!(m, Matcher::UriTemplate(_)));
        assert!(m.matches("https://example.com/books/1", &base()));
        assert!(!m.matches("https://example.com/books/1/reviews", &base()));
        let exact = Matcher::legacy("https://example.com/books/1").unwrap();
        assert!(matches!(exact, Matcher::Exact(_)));
    }

    #[test]
    fn forbidden_characters() {
        assert!(check_value("ok topic").is_ok());
        assert!(check_value("a\nb").is_err());
        assert!(check_value("a\u{7f}").is_err());
        assert!(check_value("a\u{85}").is_err());
        assert!(check_value("a\u{200b}").is_err());
        assert!(check_value("a\u{202e}").is_err());
        assert!(Matcher::new(MatcherType::Exact, "a\u{200d}b", &base()).is_err());
    }

    #[test]
    fn reserved_namespace() {
        let hub = base();
        assert!(validate_topic("/.well-known/mercure", &hub).is_err());
        assert!(validate_topic("/.well-known/mercure/subscriptions/x", &hub).is_err());
        assert!(validate_topic("https://other.example/.well-known/mercure/x", &hub).is_err());
        assert!(validate_topic("/.well-known/%6Dercure/x", &hub).is_err());
        assert!(validate_topic("/.well-known/mercure/../mercure/x", &hub).is_err());
        assert!(validate_topic("/foo/../.well-known/mercure", &hub).is_err());
        assert!(validate_topic("/.well-known/mercurex", &hub).is_ok());
        assert!(validate_topic("https://example.com/books/1", &hub).is_ok());
        assert!(validate_topic("urn:isbn:1234", &hub).is_ok());
        assert!(validate_topic("*", &hub).is_err());
        assert!(validate_topic("a\u{0}b", &hub).is_err());
    }

    #[test]
    fn ids_and_types() {
        assert!(validate_id("urn:uuid:1").is_ok());
        assert!(validate_id("#1").is_err());
        assert!(validate_id("earliest").is_err());
        assert!(validate_id(" a").is_err());
        assert!(validate_id("a ").is_err());
        assert!(validate_id("é").is_err());
        assert!(validate_type("message").is_ok());
        assert!(validate_type("mercure").is_err());
        assert!(validate_type("a\rb").is_err());
    }
}
