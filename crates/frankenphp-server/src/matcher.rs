//! Request path matching with the semantics of Caddy's `path` matcher
//! (`caddyhttp.MatchPath`): case-insensitive, exact, prefix (`/foo*`),
//! suffix (`*.php`), substring (`*.php/*`) and glob patterns, evaluated on the
//! cleaned request path.

use percent_encoding::percent_decode_str;

/// A list of path patterns; a request matches if any pattern matches.
#[derive(Clone, Debug, Default)]
pub struct PathMatcher {
    patterns: Vec<String>,
}

impl PathMatcher {
    /// Patterns are lowercased, as Caddy does when provisioning the matcher.
    pub fn new<I, S>(patterns: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        Self {
            patterns: patterns
                .into_iter()
                .map(|p| p.as_ref().to_lowercase())
                .collect(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.patterns.is_empty()
    }

    pub fn patterns(&self) -> &[String] {
        &self.patterns
    }

    /// Matches the raw (escaped) request path, as found in the request target.
    pub fn matches_raw(&self, raw_path: &str) -> bool {
        self.matches(&decode_path(raw_path), raw_path)
    }

    /// Matches a request given its decoded path and its escaped form.
    pub fn matches(&self, decoded_path: &str, raw_path: &str) -> bool {
        let req_path = decoded_path.to_lowercase();

        for pattern in &self.patterns {
            if pattern == "*" {
                return true;
            }

            let merge_slashes = !pattern.contains("//");

            // A "%" in the pattern means the pattern is written in escaped space.
            if pattern.contains('%') {
                let escaped = clean_path(&raw_path.to_lowercase(), merge_slashes);
                if go_path_match(pattern, &escaped) {
                    return true;
                }
                continue;
            }

            let path = clean_path(&req_path, merge_slashes);
            let stars = pattern.matches('*').count();

            if stars == 2
                && pattern.len() >= 2
                && pattern.starts_with('*')
                && pattern.ends_with('*')
            {
                if path.contains(&pattern[1..pattern.len() - 1]) {
                    return true;
                }
                continue;
            }

            if stars == 1 {
                if let Some(prefix) = pattern.strip_suffix('*') {
                    if path.starts_with(prefix) {
                        return true;
                    }
                    continue;
                }
                if let Some(suffix) = pattern.strip_prefix('*') {
                    if path.ends_with(suffix) {
                        return true;
                    }
                    continue;
                }
            }

            if go_path_match(pattern, &path) {
                return true;
            }
        }

        false
    }
}

/// Percent-decodes a request path like Go's `url.URL.Path`. Invalid UTF-8 is
/// replaced rather than rejected: matching must never fail open.
pub fn decode_path(raw_path: &str) -> String {
    percent_decode_str(raw_path)
        .decode_utf8_lossy()
        .into_owned()
}

/// Caddy's `CleanPath`: `path.Clean` that keeps a trailing slash and, when
/// `merge_slashes` is false, keeps empty segments (`//`).
pub fn clean_path(p: &str, merge_slashes: bool) -> String {
    if merge_slashes {
        return clean_keep_trailing_slash(p);
    }

    // Insert a placeholder between consecutive slashes so that cleaning does
    // not merge them, then remove it.
    const TMP: char = '\u{F8FF}';
    let mut expanded = String::with_capacity(p.len() + 4);
    let mut prev_slash = false;
    for ch in p.chars() {
        if ch == '/' && prev_slash {
            expanded.push(TMP);
        }
        prev_slash = ch == '/';
        expanded.push(ch);
    }

    clean_keep_trailing_slash(&expanded).replace(TMP, "")
}

fn clean_keep_trailing_slash(p: &str) -> String {
    let mut cleaned = frankenphp::cgi::clean_path(p);
    if cleaned != "/" && p.ends_with('/') {
        cleaned.push('/');
    }
    cleaned
}

/// Go's `path.Match`. A malformed pattern never matches.
pub fn go_path_match(pattern: &str, name: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let name: Vec<char> = name.chars().collect();
    match_from(&pattern, &name).unwrap_or(false)
}

fn match_from(pattern: &[char], name: &[char]) -> Option<bool> {
    let (mut p, mut n) = (0, 0);
    // Backtracking point for the last '*': (pattern index after '*', name index).
    let mut star: Option<(usize, usize)> = None;

    loop {
        if p < pattern.len() {
            match pattern[p] {
                '*' => {
                    star = Some((p + 1, n));
                    p += 1;
                    continue;
                }
                '?' => {
                    if n < name.len() && name[n] != '/' {
                        p += 1;
                        n += 1;
                        continue;
                    }
                }
                '[' => {
                    if n < name.len() && name[n] != '/' {
                        let (matched, next) = match_class(pattern, p, name[n])?;
                        if matched {
                            p = next;
                            n += 1;
                            continue;
                        }
                    } else {
                        // Validate the class even when there is nothing to match.
                        match_class(pattern, p, '\0')?;
                    }
                }
                '\\' => {
                    let escaped = *pattern.get(p + 1)?;
                    if n < name.len() && name[n] == escaped {
                        p += 2;
                        n += 1;
                        continue;
                    }
                }
                c => {
                    if n < name.len() && name[n] == c {
                        p += 1;
                        n += 1;
                        continue;
                    }
                }
            }
        } else if n == name.len() {
            return Some(true);
        }

        // Mismatch: let the last '*' absorb one more character, never a '/'.
        match star {
            Some((sp, sn)) if sn < name.len() && name[sn] != '/' => {
                star = Some((sp, sn + 1));
                p = sp;
                n = sn + 1;
            }
            _ => {
                // Go reports malformed patterns even after a mismatch.
                validate_rest(&pattern[p.min(pattern.len())..])?;
                return Some(false);
            }
        }
    }
}

fn validate_rest(pattern: &[char]) -> Option<()> {
    let mut i = 0;
    while i < pattern.len() {
        match pattern[i] {
            '\\' => {
                pattern.get(i + 1)?;
                i += 2;
            }
            '[' => {
                let (_, next) = match_class(pattern, i, '\0')?;
                i = next;
            }
            _ => i += 1,
        }
    }
    Some(())
}

/// Matches `c` against the character class starting at `pattern[start] == '['`.
/// Returns whether it matched and the index after the class, or `None` if the
/// class is malformed.
fn match_class(pattern: &[char], start: usize, c: char) -> Option<(bool, usize)> {
    let mut i = start + 1;
    let negated = pattern.get(i) == Some(&'^');
    if negated {
        i += 1;
    }

    let mut matched = false;
    let mut first = true;
    loop {
        let ch = *pattern.get(i)?;
        if ch == ']' && !first {
            i += 1;
            break;
        }
        first = false;

        let lo = class_char(pattern, &mut i)?;
        let mut hi = lo;
        if pattern.get(i) == Some(&'-') && pattern.get(i + 1).is_some_and(|&c| c != ']') {
            i += 1;
            hi = class_char(pattern, &mut i)?;
        }
        if lo <= c && c <= hi {
            matched = true;
        }
    }

    Some((matched != negated, i))
}

fn class_char(pattern: &[char], i: &mut usize) -> Option<char> {
    let mut ch = *pattern.get(*i)?;
    if ch == '-' || ch == ']' {
        return None;
    }
    if ch == '\\' {
        *i += 1;
        ch = *pattern.get(*i)?;
    }
    *i += 1;
    Some(ch)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(patterns: &[&str], path: &str) -> bool {
        PathMatcher::new(patterns).matches(&decode_path(path), path)
    }

    #[test]
    fn caddy_path_matcher_semantics() {
        assert!(m(&["/matched-path*"], "/matched-path"));
        assert!(m(&["/matched-path*"], "/matched-path/anywhere"));
        assert!(!m(&["/matched-path*"], "/elsewhere"));
        assert!(m(&["*.php"], "/index.PHP"));
        assert!(m(&["*.php/*"], "/index.php/foo"));
        assert!(!m(&["*.php"], "/index.php/foo"));
        assert!(m(&["/some-path"], "/some-path"));
        assert!(!m(&["/some-path"], "/some-path/x"));
        assert!(m(&["*"], "/anything"));
        assert!(m(&["/match/*"], "/match/anything"));
        assert!(m(&["/api/*/x"], "/api/v1/x"));
        assert!(!m(&["/api/*/x"], "/api/v1/v2/x"));
        assert!(m(&["*/"], "/dir/"));
        assert!(!m(&["*/"], "/dir"));
        // Dot segments are resolved before matching.
        assert!(m(&["*.php"], "/dirindex/index.php/../../hello.php"));
        assert!(m(&["/foo/*"], "/foo/../foo/bar"));
        assert!(!m(&["/foo/*"], "/foo/../bar"));
    }

    #[test]
    fn go_glob() {
        assert!(go_path_match("/a/[bc]", "/a/b"));
        assert!(!go_path_match("/a/[^bc]", "/a/b"));
        assert!(go_path_match("/a/[a-z]?", "/a/xy"));
        assert!(go_path_match("/a/\\*", "/a/*"));
        assert!(!go_path_match("/a/\\*", "/a/b"));
        assert!(!go_path_match("/a/[", "/a/b"));
        assert!(go_path_match("*.txt", "file.txt"));
        assert!(!go_path_match("*.txt", "dir/file.txt"));
    }

    #[test]
    fn clean_path_keeps_double_slashes_on_request() {
        assert_eq!(clean_path("/a//b/", true), "/a/b/");
        assert_eq!(clean_path("/a//b/", false), "/a//b/");
    }
}
