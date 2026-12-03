//! CGI path handling: request path cleaning, script/PATH_INFO splitting and
//! traversal-safe joining with the document root.
//!
//! Port of the pure functions in upstream `cgi.go`. Only POSIX semantics are
//! implemented; Windows-specific checks are not ported yet.

/// Cleans a slash-separated path like Go's `path.Clean`.
pub fn clean_path(p: &str) -> String {
    if p.is_empty() {
        return ".".to_owned();
    }

    let bytes = p.as_bytes();
    let rooted = bytes[0] == b'/';
    let n = bytes.len();

    let mut out: Vec<u8> = Vec::with_capacity(n);
    let mut r = 0;
    let mut dotdot = 0;

    if rooted {
        out.push(b'/');
        r = 1;
        dotdot = 1;
    }

    // Same branch structure as Go's path.Clean, kept for a line-by-line comparison.
    #[allow(clippy::if_same_then_else)]
    while r < n {
        if bytes[r] == b'/' {
            r += 1;
        } else if bytes[r] == b'.' && (r + 1 == n || bytes[r + 1] == b'/') {
            r += 1;
        } else if bytes[r] == b'.' && bytes[r + 1] == b'.' && (r + 2 == n || bytes[r + 2] == b'/') {
            r += 2;
            if out.len() > dotdot {
                let mut w = out.len() - 1;
                while w > dotdot && out[w] != b'/' {
                    w -= 1;
                }
                out.truncate(w);
            } else if !rooted {
                if !out.is_empty() {
                    out.push(b'/');
                }
                out.extend_from_slice(b"..");
                dotdot = out.len();
            }
        } else {
            if (rooted && out.len() != 1) || (!rooted && !out.is_empty()) {
                out.push(b'/');
            }
            while r < n && bytes[r] != b'/' {
                out.push(bytes[r]);
                r += 1;
            }
        }
    }

    if out.is_empty() {
        return ".".to_owned();
    }

    // Only ASCII bytes were inserted or removed, so the result is valid UTF-8.
    String::from_utf8(out).expect("clean_path keeps UTF-8 validity")
}

/// Resolves dot segments as Caddy's matchers do, so the script run is the one they matched.
pub fn clean_request_path(req_path: &str) -> String {
    if !req_path.contains("/.") {
        return req_path.to_owned();
    }

    let mut cleaned = clean_path(&format!("/{req_path}"));
    if cleaned != "/" && req_path.ends_with('/') {
        cleaned.push('/');
    }

    cleaned
}

/// Returns the index where the path should be split into script and PATH_INFO,
/// or `None` if no split string matches.
///
/// Matching is strictly ASCII case-insensitive. Bytes >= 0x80 never match, see
/// GHSA-3g8v-8r37-cgjm and GHSA-v4h7-cj44-8fc8. The split strings must already
/// be lowercase ASCII.
pub fn split_pos(path: &str, split_path: &[String]) -> Option<usize> {
    if split_path.is_empty() {
        return Some(0);
    }

    let path = path.as_bytes();
    let path_len = path.len();

    for split in split_path {
        let split = split.as_bytes();
        let split_len = split.len();
        if split_len == 0 || split_len > path_len {
            continue;
        }

        for i in 0..=(path_len - split_len) {
            let matched = (0..split_len).all(|j| {
                let c = path[i + j];
                c < 0x80 && c.to_ascii_lowercase() == split[j]
            });

            if matched {
                let pos = i + split_len;
                // The split must end the path or a whole segment, like the "*.php/*" matcher.
                if pos != path_len && path[pos] != b'/' {
                    continue;
                }

                return Some(pos);
            }
        }
    }

    None
}

pub fn script_part<'a>(path: &'a str, split_path: &[String]) -> &'a str {
    match split_pos(path, split_path) {
        Some(pos) => &path[..pos],
        None => path,
    }
}

/// Reports whether cleaning the escaped path, as Caddy's path matchers do for
/// patterns containing "%", leads to another script than cleaning the decoded one.
pub fn escaped_path_selects_another_script(
    raw_path: &str,
    decoded_path: &str,
    split_path: &[String],
) -> bool {
    if !raw_path.contains('%') {
        return false;
    }

    let escaped_cleaned = clean_request_path(raw_path);
    let Ok(escaped) = percent_encoding::percent_decode_str(&escaped_cleaned).decode_utf8() else {
        return true;
    };

    script_part(&clean_request_path(decoded_path), split_path) != script_part(&escaped, split_path)
}

pub fn ensure_leading_slash(path: &str) -> String {
    if path.is_empty() || path.starts_with('/') {
        return path.to_owned();
    }

    format!("/{path}")
}

/// Joins root and an untrusted request path; the result never leaves root.
/// A trailing slash of the request path is preserved.
pub fn sanitized_path_join(root: &str, req_path: &str) -> String {
    let root = if root.is_empty() { "." } else { root };

    let rel_path = clean_path(&ensure_leading_slash(req_path))[1..].to_owned();

    let mut joined = if rel_path.is_empty() {
        clean_path(root)
    } else {
        clean_path(&format!("{root}/{rel_path}"))
    };

    if req_path.ends_with('/') && req_path.len() > 1 {
        joined.push('/');
    }

    joined
}

/// Splits "host:port" like Go's `net.SplitHostPort`.
pub fn split_host_port(s: &str) -> Option<(&str, &str)> {
    let last_colon = s.rfind(':')?;

    let (host, port_start) = if s.starts_with('[') {
        let end = s.find(']')?;
        if end + 1 == s.len() || s.as_bytes()[end + 1] != b':' {
            return None;
        }
        if end + 1 != last_colon {
            return None;
        }
        (&s[1..end], end + 2)
    } else {
        let host = &s[..last_colon];
        if host.contains(':') {
            return None;
        }
        (host, last_colon + 1)
    };

    if host.contains('[') || host.contains(']') {
        return None;
    }

    let port = &s[port_start..];
    if port.contains('[') || port.contains(']') {
        return None;
    }

    Some((host, port))
}

/// Splits a remote address leniently: a missing port is accepted, and
/// malformed input never panics.
pub fn split_remote_addr(remote_addr: &str) -> (String, String) {
    if let Some((host, port)) = split_host_port(remote_addr) {
        return (host.to_owned(), port.to_owned());
    }

    let (mut ip, port) = match remote_addr.rfind(':') {
        Some(i) => (&remote_addr[..i], &remote_addr[i + 1..]),
        None => (remote_addr, ""),
    };

    if ip.len() >= 2 && ip.starts_with('[') && ip.ends_with(']') {
        ip = &ip[1..ip.len() - 1];
    }

    (ip.to_owned(), port.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn php() -> Vec<String> {
        vec![".php".to_owned()]
    }

    #[test]
    fn clean_path_matches_go() {
        let cases = [
            ("", "."),
            ("abc", "abc"),
            ("abc/def", "abc/def"),
            (".", "."),
            ("..", ".."),
            ("../..", "../.."),
            ("../../abc", "../../abc"),
            ("/abc", "/abc"),
            ("/", "/"),
            ("abc/", "abc"),
            ("abc/def/", "abc/def"),
            ("/abc/", "/abc"),
            ("abc//def//ghi", "abc/def/ghi"),
            ("//abc", "/abc"),
            ("abc//", "abc"),
            ("abc/./def", "abc/def"),
            ("/./abc/def", "/abc/def"),
            ("abc/.", "abc"),
            ("abc/def/ghi/../jkl", "abc/def/jkl"),
            ("abc/def/../ghi/../jkl", "abc/jkl"),
            ("abc/def/..", "abc"),
            ("abc/def/../..", "."),
            ("/abc/def/../..", "/"),
            ("abc/def/../../..", ".."),
            ("/abc/def/../../..", "/"),
            ("abc/def/../../../ghi/jkl/../../../mno", "../../mno"),
            ("abc/./../def", "def"),
            ("abc//./../def", "def"),
            ("abc/../../././../def", "../../def"),
        ];

        for (input, expected) in cases {
            assert_eq!(clean_path(input), expected, "clean_path({input:?})");
        }
    }

    #[test]
    fn split_pos_basic() {
        assert_eq!(split_pos("/path/to/script.php/some/path", &php()), Some(19));
        assert_eq!(split_pos("/path/to/script.PHP", &php()), Some(19));
        assert_eq!(split_pos("/a.php.txt/b.php", &php()), Some(16));
        assert_eq!(split_pos("/nothing", &php()), None);
        assert_eq!(split_pos("/anything", &[]), Some(0));
    }

    #[test]
    fn split_pos_rejects_non_ascii_folding() {
        // Fullwidth "ｐｈｐ" must not match ".php".
        assert_eq!(split_pos("/shell.\u{ff50}\u{ff48}\u{ff50}", &php()), None);
        // Kelvin sign folds to "k" in Unicode, never in ASCII matching.
        let split = vec![".k".to_owned()];
        assert_eq!(split_pos("/x.\u{212a}", &split), None);
    }

    #[test]
    fn sanitized_path_join_stays_in_root() {
        assert_eq!(
            sanitized_path_join("/var/www", "/index.php"),
            "/var/www/index.php"
        );
        assert_eq!(
            sanitized_path_join("/var/www", "/../../etc/passwd"),
            "/var/www/etc/passwd"
        );
        assert_eq!(sanitized_path_join("/var/www", "/dir/"), "/var/www/dir/");
        assert_eq!(sanitized_path_join("/var/www", "/"), "/var/www");
        assert_eq!(sanitized_path_join("", "/a"), "a");
    }

    #[test]
    fn split_remote_addr_is_lenient() {
        // Table from upstream TestSplitRemoteAddr.
        let cases = [
            ("1.2.3.4:5", "1.2.3.4", "5"),
            ("[::1]:443", "::1", "443"),
            ("[fe80::1%eth0]:443", "fe80::1%eth0", "443"),
            ("192.168.0.1", "192.168.0.1", ""),
            ("", "", ""),
            (":", "", ""),
            ("[", "[", ""),
            ("[:9000", "[", "9000"),
            ("[]", "", ""),
            ("[:", "[", ""),
            ("[::1:80", "[::1", "80"),
        ];

        for (addr, ip, port) in cases {
            assert_eq!(
                split_remote_addr(addr),
                (ip.to_owned(), port.to_owned()),
                "split_remote_addr({addr:?})"
            );
        }
    }

    #[test]
    fn clean_request_path_resolves_dots() {
        assert_eq!(
            clean_request_path("/dirindex/index.php/../../hello.php"),
            "/hello.php"
        );
        assert_eq!(clean_request_path("/a/./b/"), "/a/b/");
        assert_eq!(clean_request_path("/plain"), "/plain");
    }

    #[test]
    fn escaped_path_ambiguity() {
        assert!(escaped_path_selects_another_script(
            "/%2e%2e/hello.php",
            "/../hello.php",
            &php()
        ));
        assert!(!escaped_path_selects_another_script(
            "/hello.php/a%2fb",
            "/hello.php/a/b",
            &php()
        ));
        assert!(!escaped_path_selects_another_script(
            "/hello.php",
            "/hello.php",
            &php()
        ));
    }
}
