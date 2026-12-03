//! Access token extraction and validation.

use http::HeaderMap;
use http::header::{AUTHORIZATION, COOKIE};
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use serde_json::Value;
use url::Url;

use crate::config::{ConfigError, JwtConfig};
use crate::topic::{Matcher, MatcherType};

/// Type of the Mercure authorization details.
pub const AUTHORIZATION_DETAIL_TYPE: &str = "https://mercure.rocks/authorization-detail";

const MAX_DETAILS: usize = 100;
const MAX_TOPICS_PER_DETAIL: usize = 100;
const MAX_TOKEN_LEN: usize = 16 * 1024;

/// Why a request failed authorization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthError {
    /// No token was presented while one is required (401, no error code).
    Missing,
    /// The token failed validation (401, `invalid_token`).
    InvalidToken(String),
    /// The token is valid but doesn't grant the operation (403, `insufficient_scope`).
    InsufficientScope,
    /// The token presentation is malformed (400, `invalid_request`).
    InvalidRequest(String),
}

/// Where the token came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenSource {
    Header,
    Cookie,
}

/// The rights granted by a validated access token.
#[derive(Debug, Default)]
pub struct Grants {
    pub publish: Vec<Matcher>,
    pub subscribe: Vec<Matcher>,
    /// Expiration time (seconds since the Unix epoch).
    pub exp: Option<u64>,
}

/// Verifies the tokens of one role (publisher or subscriber).
pub struct Verifier {
    alg: Algorithm,
    key: DecodingKey,
}

impl std::fmt::Debug for Verifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Verifier").field("alg", &self.alg).finish()
    }
}

/// Validation parameters shared by both roles.
pub struct Context<'a> {
    pub issuers: &'a [String],
    pub audience: &'a str,
    /// Base URL resolving relative URL patterns.
    pub hub_url: &'a Url,
    /// Accept the tokens of the 0.x drafts (`mercure` claim).
    pub legacy: bool,
}

impl Verifier {
    pub fn new(config: &JwtConfig, role: &'static str) -> Result<Self, ConfigError> {
        let (alg, key) = config.decoding_key(role)?;
        Ok(Self { alg, key })
    }

    /// Validates `token` and returns the rights it grants.
    pub fn verify(&self, token: &str, ctx: &Context<'_>) -> Result<Grants, AuthError> {
        let invalid = |message: String| AuthError::InvalidToken(message);
        if token.len() > MAX_TOKEN_LEN {
            return Err(invalid("token too large".into()));
        }
        let header = jsonwebtoken::decode_header(token).map_err(|e| invalid(e.to_string()))?;
        let access_token = header.typ.as_deref().is_some_and(|typ| {
            let typ = typ.to_ascii_lowercase();
            typ == "at+jwt" || typ == "application/at+jwt"
        });
        if !access_token && !ctx.legacy {
            return Err(invalid("the token type must be at+jwt".into()));
        }

        let mut validation = Validation::new(self.alg);
        validation.algorithms = vec![self.alg];
        validation.leeway = 0;
        validation.validate_nbf = true;
        if access_token {
            validation.set_required_spec_claims(&["exp", "iss", "aud"]);
            validation.set_issuer(ctx.issuers);
            validation.set_audience(&[ctx.audience]);
        } else {
            validation.set_required_spec_claims::<&str>(&[]);
            validation.validate_aud = false;
        }

        let data = jsonwebtoken::decode::<Value>(token, &self.key, &validation)
            .map_err(|e| invalid(e.to_string()))?;
        let claims = data.claims;
        let mut grants = if access_token {
            parse_authorization_details(claims.get("authorization_details"), ctx.hub_url)
        } else {
            parse_legacy_claim(claims.get("mercure"))
        }
        .map_err(invalid)?;
        grants.exp = claims.get("exp").and_then(Value::as_u64);
        Ok(grants)
    }
}

fn parse_authorization_details(details: Option<&Value>, hub_url: &Url) -> Result<Grants, String> {
    let mut grants = Grants::default();
    let Some(details) = details else {
        return Ok(grants);
    };
    let details = details
        .as_array()
        .ok_or("authorization_details must be an array")?;
    let mercure_details = details
        .iter()
        .filter(|d| d.get("type").and_then(Value::as_str) == Some(AUTHORIZATION_DETAIL_TYPE));
    if mercure_details.clone().count() > MAX_DETAILS {
        return Err("too many authorization details".into());
    }

    for detail in mercure_details {
        let actions = detail
            .get("actions")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
            .ok_or("authorization detail without actions")?;
        let mut publish = false;
        let mut subscribe = false;
        for action in actions {
            match action.as_str().ok_or("non-string action")? {
                "publish" => publish = true,
                "subscribe" => subscribe = true,
                // Unknown actions grant nothing.
                _ => {}
            }
        }

        let topics = detail
            .get("topics")
            .and_then(Value::as_array)
            .filter(|t| !t.is_empty())
            .ok_or("authorization detail without topics")?;
        if topics.len() > MAX_TOPICS_PER_DETAIL {
            return Err("too many topics in an authorization detail".into());
        }
        if detail.get("payload").is_some_and(|p| !p.is_object()) {
            return Err("payload must be an object".into());
        }

        for topic in topics {
            let topic = topic.as_object().ok_or("topic matcher must be an object")?;
            let pattern = topic
                .get("match")
                .and_then(Value::as_str)
                .ok_or("topic matcher without match")?;
            let kind = match topic.get("match_type") {
                None => MatcherType::Exact,
                Some(kind) => kind
                    .as_str()
                    .and_then(MatcherType::from_name)
                    .ok_or_else(|| format!("unsupported match_type {kind}"))?,
            };
            if publish {
                grants.publish.push(Matcher::new(kind, pattern, hub_url)?);
            }
            if subscribe {
                grants.subscribe.push(Matcher::new(kind, pattern, hub_url)?);
            }
        }
    }
    Ok(grants)
}

/// Parses the `mercure` claim of the 0.x drafts: `{"publish": [...], "subscribe": [...]}`.
fn parse_legacy_claim(claim: Option<&Value>) -> Result<Grants, String> {
    let mut grants = Grants::default();
    let Some(claim) = claim else {
        return Ok(grants);
    };
    let claim = claim
        .as_object()
        .ok_or("the mercure claim must be an object")?;
    let selectors = |name: &str| -> Result<Vec<Matcher>, String> {
        match claim.get(name) {
            None | Some(Value::Null) => Ok(Vec::new()),
            Some(Value::Array(values)) => {
                if values.len() > MAX_TOPICS_PER_DETAIL {
                    return Err(format!("too many {name} selectors"));
                }
                values
                    .iter()
                    .map(|v| Matcher::legacy(v.as_str().ok_or("non-string selector")?))
                    .collect()
            }
            Some(_) => Err(format!("mercure.{name} must be an array")),
        }
    };
    grants.publish = selectors("publish")?;
    grants.subscribe = selectors("subscribe")?;
    Ok(grants)
}

/// Extracts the access token from the `Authorization` header, or else from
/// the first cookie named in `cookie_names`.
pub fn extract_token(
    headers: &HeaderMap,
    cookie_names: &[&str],
) -> Result<Option<(String, TokenSource)>, AuthError> {
    if let Some(value) = headers.get(AUTHORIZATION) {
        let value = value
            .to_str()
            .map_err(|_| AuthError::InvalidRequest("invalid Authorization header".into()))?;
        let token = value
            .split_once(' ')
            .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
            .map(|(_, token)| token.trim())
            .filter(|token| !token.is_empty())
            .ok_or_else(|| AuthError::InvalidRequest("expected a Bearer token".into()))?;
        return Ok(Some((token.to_owned(), TokenSource::Header)));
    }

    for name in cookie_names {
        for header in headers.get_all(COOKIE) {
            let Ok(header) = header.to_str() else {
                continue;
            };
            for pair in header.split(';') {
                if let Some((key, value)) = pair.trim().split_once('=')
                    && key == *name
                {
                    let value = value.trim_matches('"');
                    if !value.is_empty() {
                        return Ok(Some((value.to_owned(), TokenSource::Cookie)));
                    }
                }
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use jsonwebtoken::{EncodingKey, Header};
    use serde_json::json;
    use std::time::{SystemTime, UNIX_EPOCH};

    pub const KEY: &str = "!ChangeThisMercureHubJWTSecretKey!";
    pub const AUD: &str = "https://example.com/.well-known/mercure";

    pub fn now() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    pub fn hs_token(typ: Option<&str>, claims: &Value) -> String {
        let mut header = Header::new(Algorithm::HS256);
        header.typ = typ.map(str::to_owned);
        jsonwebtoken::encode(&header, claims, &EncodingKey::from_secret(KEY.as_bytes())).unwrap()
    }

    pub fn claims(actions: &[&str], topics: Value) -> Value {
        json!({
            "iss": "https://localhost",
            "aud": AUD,
            "sub": "user",
            "client_id": "https://localhost",
            "iat": now(),
            "jti": "1",
            "exp": now() + 3600,
            "authorization_details": [{
                "type": AUTHORIZATION_DETAIL_TYPE,
                "actions": actions,
                "topics": topics,
            }],
        })
    }

    fn verify(token: &str, legacy: bool) -> Result<Grants, AuthError> {
        let verifier = Verifier::new(&JwtConfig::new(KEY, "HS256"), "publisher").unwrap();
        let hub_url = Url::parse(AUD).unwrap();
        let issuers = vec!["https://localhost".to_owned()];
        verifier.verify(
            token,
            &Context {
                issuers: &issuers,
                audience: AUD,
                hub_url: &hub_url,
                legacy,
            },
        )
    }

    fn is_invalid(result: Result<Grants, AuthError>) -> bool {
        matches!(result, Err(AuthError::InvalidToken(_)))
    }

    #[test]
    fn valid_access_token() {
        let token = hs_token(
            Some("at+jwt"),
            &claims(
                &["publish", "subscribe", "future"],
                json!([{"match": "https://example.com/books/:id", "match_type": "urlpattern"}, {"match": "foo"}]),
            ),
        );
        let grants = verify(&token, false).unwrap();
        assert_eq!(grants.publish.len(), 2);
        assert_eq!(grants.subscribe.len(), 2);
        let base = Url::parse(AUD).unwrap();
        assert!(grants.publish[0].matches("https://example.com/books/3", &base));
        assert!(grants.publish[1].matches("foo", &base));
        assert!(grants.exp.is_some());

        let token = hs_token(
            Some("application/AT+JWT"),
            &claims(&["subscribe"], json!([{"match": "*"}])),
        );
        let grants = verify(&token, false).unwrap();
        assert!(grants.publish.is_empty());
        assert_eq!(grants.subscribe.len(), 1);
    }

    #[test]
    fn rejects_wrong_signature_type_and_algorithm() {
        let claims = claims(&["publish"], json!([{"match": "*"}]));
        let mut token = hs_token(Some("at+jwt"), &claims);
        token.push('x');
        assert!(is_invalid(verify(&token, false)));

        assert!(is_invalid(verify(&hs_token(Some("JWT"), &claims), false)));
        assert!(is_invalid(verify(&hs_token(None, &claims), false)));

        let mut header = Header::new(Algorithm::HS512);
        header.typ = Some("at+jwt".into());
        let hs512 =
            jsonwebtoken::encode(&header, &claims, &EncodingKey::from_secret(KEY.as_bytes()))
                .unwrap();
        assert!(is_invalid(verify(&hs512, false)));

        // alg=none
        let unsigned = format!(
            "{}.{}.",
            base64url(br#"{"alg":"none","typ":"at+jwt"}"#),
            base64url(claims.to_string().as_bytes())
        );
        assert!(is_invalid(verify(&unsigned, false)));
        assert!(is_invalid(verify("garbage", false)));
    }

    #[test]
    fn rejects_expired_and_not_yet_valid() {
        let mut c = claims(&["publish"], json!([{"match": "*"}]));
        c["exp"] = json!(now() - 10);
        assert!(is_invalid(verify(&hs_token(Some("at+jwt"), &c), false)));

        let mut c = claims(&["publish"], json!([{"match": "*"}]));
        c["nbf"] = json!(now() + 600);
        assert!(is_invalid(verify(&hs_token(Some("at+jwt"), &c), false)));
    }

    #[test]
    fn rejects_missing_or_wrong_claims() {
        for (claim, value) in [
            ("exp", None),
            ("iss", None),
            ("aud", None),
            ("iss", Some(json!("https://evil.example"))),
            (
                "aud",
                Some(json!("https://other.example/.well-known/mercure")),
            ),
        ] {
            let mut c = claims(&["publish"], json!([{"match": "*"}]));
            match value {
                Some(v) => c[claim] = v,
                None => {
                    c.as_object_mut().unwrap().remove(claim);
                }
            }
            assert!(
                is_invalid(verify(&hs_token(Some("at+jwt"), &c), false)),
                "{claim}"
            );
        }

        let mut c = claims(&["publish"], json!([{"match": "*"}]));
        c["aud"] = json!(["https://other.example", AUD]);
        assert!(verify(&hs_token(Some("at+jwt"), &c), false).is_ok());
    }

    #[test]
    fn rejects_malformed_authorization_details() {
        for topics in [
            json!([]),
            json!(["foo"]),
            json!([{"match_type": "exact"}]),
            json!([{"match": "foo", "match_type": "regex"}]),
            json!([{"match": "https://example.com/(a+)+", "match_type": "urlpattern"}]),
        ] {
            let c = claims(&["publish"], topics.clone());
            assert!(
                is_invalid(verify(&hs_token(Some("at+jwt"), &c), false)),
                "{topics}"
            );
        }
        let mut c = claims(&["publish"], json!([{"match": "*"}]));
        c["authorization_details"][0]["actions"] = json!([]);
        assert!(is_invalid(verify(&hs_token(Some("at+jwt"), &c), false)));
        c["authorization_details"][0]["actions"] = json!([1]);
        assert!(is_invalid(verify(&hs_token(Some("at+jwt"), &c), false)));

        // Details of other types are ignored; no Mercure detail grants nothing.
        let mut c = claims(&["publish"], json!([{"match": "*"}]));
        c["authorization_details"][0]["type"] = json!("https://example.com/other");
        let grants = verify(&hs_token(Some("at+jwt"), &c), false).unwrap();
        assert!(grants.publish.is_empty() && grants.subscribe.is_empty());
    }

    #[test]
    fn legacy_tokens() {
        let c =
            json!({"mercure": {"publish": ["*"], "subscribe": ["https://example.com/books/{id}"]}});
        let token = hs_token(Some("JWT"), &c);
        assert!(is_invalid(verify(&token, false)));
        let grants = verify(&token, true).unwrap();
        assert_eq!(grants.publish.len(), 1);
        let base = Url::parse(AUD).unwrap();
        assert!(grants.subscribe[0].matches("https://example.com/books/1", &base));

        let expired = hs_token(
            Some("JWT"),
            &json!({"exp": now() - 10, "mercure": {"publish": ["*"]}}),
        );
        assert!(is_invalid(verify(&expired, true)));
        let bad = hs_token(Some("JWT"), &json!({"mercure": {"publish": "*"}}));
        assert!(is_invalid(verify(&bad, true)));
    }

    #[test]
    fn extracts_tokens() {
        let mut headers = HeaderMap::new();
        assert_eq!(extract_token(&headers, &["a"]), Ok(None));
        headers.insert(COOKIE, "x=1; a=cookie-token".parse().unwrap());
        assert_eq!(
            extract_token(&headers, &["a"]),
            Ok(Some(("cookie-token".into(), TokenSource::Cookie)))
        );
        headers.insert(AUTHORIZATION, "bearer header-token".parse().unwrap());
        assert_eq!(
            extract_token(&headers, &["a"]),
            Ok(Some(("header-token".into(), TokenSource::Header)))
        );
        headers.insert(AUTHORIZATION, "Basic abc".parse().unwrap());
        assert!(matches!(
            extract_token(&headers, &["a"]),
            Err(AuthError::InvalidRequest(_))
        ));
    }

    fn base64url(data: &[u8]) -> String {
        const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let mut out = String::new();
        for chunk in data.chunks(3) {
            let n = chunk
                .iter()
                .enumerate()
                .fold(0u32, |acc, (i, b)| acc | (*b as u32) << (16 - 8 * i));
            for i in 0..=chunk.len() {
                out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
            }
        }
        out
    }
}
