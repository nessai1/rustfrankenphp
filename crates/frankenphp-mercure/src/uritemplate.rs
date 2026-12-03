//! Matching of topics against RFC 6570 URI templates (levels 1 to 4), used by
//! the topic selectors of the 0.x protocol drafts.
//!
//! A template is compiled to an anchored regular expression accepting every
//! string the template can expand to, like the reference hub does.

use regex::{Regex, RegexBuilder};

const UNRESERVED: &str = r"(?:[A-Za-z0-9\-._~]|%[0-9A-Fa-f]{2})";
const RESERVED: &str = r"(?:[A-Za-z0-9\-._~:/?#\[\]@!$&'()*+,;=]|%[0-9A-Fa-f]{2})";
const NAME: &str = r"(?:[A-Za-z0-9_.]|%[0-9A-Fa-f]{2})+";

#[derive(Debug)]
pub struct UriTemplate {
    regex: Regex,
}

impl UriTemplate {
    /// Compiles `template`, or returns `None` when it isn't a valid template
    /// with at least one expression.
    pub fn parse(template: &str) -> Option<Self> {
        let mut pattern = String::from("^");
        let mut rest = template;
        let mut expressions = 0;
        while let Some(start) = rest.find(['{', '}']) {
            if rest.as_bytes()[start] == b'}' {
                return None;
            }
            pattern.push_str(&regex::escape(&rest[..start]));
            let end = rest[start..].find('}')? + start;
            pattern.push_str(&expression(&rest[start + 1..end])?);
            expressions += 1;
            rest = &rest[end + 1..];
        }
        if expressions == 0 {
            return None;
        }
        pattern.push_str(&regex::escape(rest));
        pattern.push('$');

        let regex = RegexBuilder::new(&pattern)
            .size_limit(1 << 20)
            .build()
            .ok()?;
        Some(Self { regex })
    }

    pub fn matches(&self, topic: &str) -> bool {
        self.regex.is_match(topic)
    }
}

/// Translates the content of a `{...}` expression into a regular expression.
fn expression(content: &str) -> Option<String> {
    let (operator, varlist) = match content.chars().next()? {
        op @ ('+' | '#' | '.' | '/' | ';' | '?' | '&') => (Some(op), &content[1..]),
        '=' | ',' | '!' | '@' | '|' => return None,
        _ => (None, content),
    };

    let mut explode = false;
    for spec in varlist.split(',') {
        let (name, modifier) = match spec.find([':', '*']) {
            Some(i) => spec.split_at(i),
            None => (spec, ""),
        };
        let valid_name = !name.is_empty()
            && name
                .split('.')
                .all(|part| !part.is_empty() && is_varname(part));
        let valid_modifier = match modifier {
            "" => true,
            "*" => {
                explode = true;
                true
            }
            m => m.strip_prefix(':').is_some_and(|len| {
                !len.is_empty()
                    && len.len() <= 4
                    && len.bytes().all(|b| b.is_ascii_digit())
                    && !len.starts_with('0')
            }),
        };
        if !valid_name || !valid_modifier {
            return None;
        }
    }

    let u = UNRESERVED;
    let r = RESERVED;
    // Exploded associative values expand to `key=value` pairs.
    let item = |chars: &str| {
        if explode {
            format!("(?:{chars}|=)*")
        } else {
            format!("{chars}*")
        }
    };
    let list = |chars: &str, sep: &str| format!("(?:{}(?:{sep}{})*)", item(chars), item(chars));
    let named = |sep: &str| format!("{NAME}(?:={})?", list(u, &format!("(?:,|{sep})")));

    Some(match operator {
        None => format!("{}?", list(u, ",")),
        Some('+') => format!("{r}*"),
        Some('#') => format!("(?:#{r}*)?"),
        Some('.') => format!("(?:\\.{})*", item(u)),
        Some('/') => format!("(?:/{})*", item(&format!("(?:{u}|,)"))),
        Some(';') => format!("(?:;{})*", named(";")),
        Some('?') => format!("(?:\\?{}(?:&{})*)?", named("&"), named("&")),
        Some('&') => format!("(?:&{})*", named("&")),
        Some(_) => unreachable!(),
    })
}

fn is_varname(part: &str) -> bool {
    let bytes = part.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len()
                && bytes[i + 1].is_ascii_hexdigit()
                && bytes[i + 2].is_ascii_hexdigit() =>
            {
                i += 3;
            }
            b if b.is_ascii_alphanumeric() || b == b'_' => i += 1,
            _ => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(template: &str, topic: &str) -> bool {
        UriTemplate::parse(template)
            .unwrap_or_else(|| panic!("invalid template {template}"))
            .matches(topic)
    }

    #[test]
    fn level1() {
        assert!(m(
            "https://example.com/books/{id}",
            "https://example.com/books/1"
        ));
        assert!(m(
            "https://example.com/books/{id}",
            "https://example.com/books/"
        ));
        assert!(m(
            "https://example.com/books/{id}.jsonld",
            "https://example.com/books/a%20b.jsonld"
        ));
        assert!(!m(
            "https://example.com/books/{id}",
            "https://example.com/books/1/2"
        ));
        assert!(!m(
            "https://example.com/books/{id}",
            "https://example.org/books/1"
        ));
        assert!(!m(
            "https://example.com/books/{id}",
            "https://example.com/books/a b"
        ));
    }

    #[test]
    fn level2() {
        assert!(m(
            "https://example.com/{+path}",
            "https://example.com/a/b/c"
        ));
        assert!(m(
            "https://example.com/x{#frag}",
            "https://example.com/x#a/b"
        ));
        assert!(m("https://example.com/x{#frag}", "https://example.com/x"));
    }

    #[test]
    fn level3_and_4() {
        assert!(m(
            "https://example.com/books/{id,rev}",
            "https://example.com/books/1,2"
        ));
        assert!(m("https://example.com{/a,b}", "https://example.com/x/y"));
        assert!(m(
            "https://example.com/f{.ext}",
            "https://example.com/f.json"
        ));
        assert!(m(
            "https://example.com/s{?q,lang}",
            "https://example.com/s?q=a&lang=fr"
        ));
        assert!(m(
            "https://example.com/s?x=1{&q}",
            "https://example.com/s?x=1&q=a"
        ));
        assert!(m(
            "https://example.com/m{;x,y}",
            "https://example.com/m;x=1;y=2"
        ));
        assert!(m("https://example.com/{var:3}", "https://example.com/val"));
        assert!(m(
            "https://example.com{/list*}",
            "https://example.com/a/b/c"
        ));
        assert!(m(
            "https://example.com/s{?keys*}",
            "https://example.com/s?a=1&b=2"
        ));
        assert!(!m("https://example.com/s{?q}", "https://example.com/s#q=1"));
    }

    #[test]
    fn invalid_templates() {
        for t in [
            "a{",
            "a}b{c}",
            "a{}",
            "a{=x}",
            "a{x:0}",
            "a{x y}",
            "no-expression",
        ] {
            assert!(UriTemplate::parse(t).is_none(), "{t}");
        }
    }

    #[test]
    fn literals_are_escaped() {
        assert!(!m(
            "https://example.com/a.b/{id}",
            "https://example.com/aXb/1"
        ));
    }
}
