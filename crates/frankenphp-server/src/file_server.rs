//! Static file server, modeled on Caddy's `file_server` and Go's
//! `http.ServeContent`: index files, canonical trailing-slash redirects,
//! hidden files, precompressed sidecars, ETag/Last-Modified validators,
//! conditional requests and single byte ranges.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use futures_util::TryStreamExt;
use http::header::{self, HeaderMap, HeaderValue};
use http::{Method, Request, Response, StatusCode};
use http_body::Frame;
use http_body_util::{BodyExt, StreamBody};
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use crate::body::{self, Body, BoxError};
use crate::matcher::{decode_path, go_path_match};

const PRECOMPRESSED: [(&str, &str); 3] = [("zstd", ".zst"), ("br", ".br"), ("gzip", ".gz")];

#[derive(Clone, Debug)]
pub struct FileServer {
    root: String,
    hide: Vec<String>,
    precompressed: Vec<String>,
    index_names: Vec<String>,
}

impl FileServer {
    /// `root` must be absolute. Relative `hide` paths containing a slash are
    /// made absolute against the working directory, as Caddy does.
    pub fn new(
        root: &str,
        hide: Vec<String>,
        precompressed: Vec<String>,
        index_names: Option<Vec<String>>,
    ) -> Self {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
        let mut transformed = Vec::new();
        for h in hide {
            if h.contains('/') && !h.starts_with('/') {
                transformed.push(frankenphp::cgi::clean_path(&format!(
                    "{}/{h}",
                    cwd.display()
                )));
            } else {
                transformed.push(h);
            }
        }
        // Hide resolved forms too, so that a symlinked root cannot expose them.
        let extra: Vec<String> = transformed
            .iter()
            .filter(|h| h.starts_with('/'))
            .filter_map(|h| std::fs::canonicalize(h).ok())
            .map(|p| p.to_string_lossy().into_owned())
            .filter(|p| !transformed.contains(p))
            .collect();
        transformed.extend(extra);

        Self {
            root: frankenphp::cgi::clean_path(root),
            hide: transformed,
            precompressed,
            index_names: index_names
                .unwrap_or_else(|| vec!["index.html".to_owned(), "index.txt".to_owned()]),
        }
    }

    pub fn root(&self) -> &str {
        &self.root
    }

    fn is_hidden(&self, filename: &str) -> bool {
        file_hidden(filename, &self.hide)
            || std::fs::canonicalize(filename)
                .map(|p| {
                    let p = p.to_string_lossy();
                    p != filename && file_hidden(&p, &self.hide)
                })
                .unwrap_or(false)
    }

    /// Serves the file of the request path. `original_path` is the decoded
    /// path before any rewrite, used for canonical redirects.
    pub async fn serve<B>(&self, req: &Request<B>, original_path: &str) -> Response<Body> {
        let req_path = decode_path(req.uri().path());
        let joined = frankenphp::cgi::sanitized_path_join(&self.root, &req_path);
        let mut filename = joined.trim_end_matches('/').to_owned();
        if filename.is_empty() {
            filename = "/".to_owned();
        }

        let mut info = match tokio::fs::metadata(&filename).await {
            Ok(info) => info,
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                return body::status_response(StatusCode::FORBIDDEN, "");
            }
            Err(_) => return not_found(),
        };

        let mut implicit_index = false;
        if info.is_dir() {
            for index in &self.index_names {
                let index_path = frankenphp::cgi::sanitized_path_join(&filename, index);
                if self.is_hidden(&index_path) {
                    continue;
                }
                if let Ok(index_info) = tokio::fs::metadata(&index_path).await {
                    info = index_info;
                    filename = index_path;
                    implicit_index = true;
                    break;
                }
            }
        }

        if info.is_dir() || self.is_hidden(&filename) {
            return not_found();
        }

        // Enforce the trailing slash convention, unless the last path element was rewritten.
        if base(original_path) == base(&req_path) {
            if implicit_index && !original_path.ends_with('/') {
                return redirect(&format!("{original_path}/"), req.uri().query());
            }
            if !implicit_index && original_path.ends_with('/') {
                return redirect(&original_path[..original_path.len() - 1], req.uri().query());
            }
        }

        let mut served_file = filename.clone();
        let mut content_encoding = None;
        if !self.precompressed.is_empty() {
            let accepted = accepted_encodings(req.headers());
            for encoding in &self.precompressed {
                if !accepted.iter().any(|a| a == encoding) {
                    continue;
                }
                let Some((_, ext)) = PRECOMPRESSED.iter().find(|(e, _)| e == encoding) else {
                    continue;
                };
                let candidate = format!("{filename}{ext}");
                if let Ok(candidate_info) = tokio::fs::metadata(&candidate).await
                    && candidate_info.is_file()
                    && !self.is_hidden(&candidate)
                {
                    info = candidate_info;
                    served_file = candidate;
                    content_encoding = Some(encoding.clone());
                    break;
                }
            }
        }

        if req.method() != Method::GET && req.method() != Method::HEAD {
            let mut response = body::status_response(StatusCode::METHOD_NOT_ALLOWED, "");
            response
                .headers_mut()
                .insert(header::ALLOW, HeaderValue::from_static("GET, HEAD"));
            return response;
        }

        let mut headers = HeaderMap::new();
        if !self.precompressed.is_empty() {
            headers.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
        }
        if let Some(encoding) = &content_encoding
            && let Ok(value) = HeaderValue::from_str(encoding)
        {
            headers.insert(header::CONTENT_ENCODING, value);
        }
        let etag = calculate_etag(&info);
        if let Some(etag) = &etag
            && let Ok(value) = HeaderValue::from_str(etag)
        {
            headers.insert(header::ETAG, value);
        }
        if let Some(content_type) = content_type_for(Path::new(&filename))
            && let Ok(value) = HeaderValue::from_str(&content_type)
        {
            headers.insert(header::CONTENT_TYPE, value);
        }

        serve_content(req, headers, &served_file, &info, etag.as_deref()).await
    }
}

fn not_found() -> Response<Body> {
    body::status_response(StatusCode::NOT_FOUND, "")
}

fn base(p: &str) -> &str {
    let trimmed = p.trim_end_matches('/');
    if trimmed.is_empty() {
        return "/";
    }
    trimmed.rsplit('/').next().unwrap_or(trimmed)
}

const PATH_ESCAPE: &percent_encoding::AsciiSet = &percent_encoding::CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'`')
    .add(b'{')
    .add(b'}')
    .add(b'\\')
    .add(b'^')
    .add(b'|');

/// Percent-encodes a decoded path so it can be used in a request target or `Location`.
pub fn escape_path(path: &str) -> String {
    percent_encoding::utf8_percent_encode(path, PATH_ESCAPE).to_string()
}

fn redirect(to: &str, query: Option<&str>) -> Response<Body> {
    // Prevent path-based open redirects ("//evil.example").
    let mut to = to;
    while to.starts_with("//") {
        to = &to[1..];
    }
    let mut location = escape_path(to);
    if let Some(query) = query.filter(|q| !q.is_empty()) {
        location.push('?');
        location.push_str(query);
    }

    let mut response = body::status_response(StatusCode::PERMANENT_REDIRECT, "");
    if let Ok(value) = HeaderValue::from_str(&location) {
        response.headers_mut().insert(header::LOCATION, value);
    }
    response
}

/// Caddy's `fileHidden`.
fn file_hidden(filename: &str, hide: &[String]) -> bool {
    for h in hide {
        if !h.contains('/') {
            if filename.split('/').any(|c| go_path_match(h, c)) {
                return true;
            }
        } else if let Some(rest) = filename.strip_prefix(h.as_str())
            && rest.starts_with('/')
        {
            return true;
        }
        if go_path_match(h, filename) {
            return true;
        }
    }
    false
}

/// Encodings the client accepts (q > 0), lowercased.
fn accepted_encodings(headers: &HeaderMap) -> Vec<String> {
    let mut out = Vec::new();
    for value in headers.get_all(header::ACCEPT_ENCODING) {
        let Ok(value) = value.to_str() else { continue };
        for item in value.split(',') {
            let mut parts = item.split(';');
            let name = parts.next().unwrap_or("").trim().to_ascii_lowercase();
            let q = parts
                .find_map(|p| p.trim().strip_prefix("q="))
                .and_then(|q| q.trim().parse::<f32>().ok())
                .unwrap_or(1.0);
            if !name.is_empty() && q > 0.0 {
                out.push(name);
            }
        }
    }
    out
}

/// Caddy's ETag: modification time in nanoseconds and size, in base 36.
fn calculate_etag(info: &std::fs::Metadata) -> Option<String> {
    let mtime = info.modified().ok()?;
    let nanos = match mtime.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_nanos() as i128,
        Err(e) => -(e.duration().as_nanos() as i128),
    };
    let secs = nanos.div_euclid(1_000_000_000);
    if secs == 0 || secs == 1 {
        return None;
    }
    Some(format!(
        "\"{}{}\"",
        base36(nanos),
        base36(info.len() as i128)
    ))
}

fn base36(mut n: i128) -> String {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if n == 0 {
        return "0".to_owned();
    }
    let negative = n < 0;
    let mut out = Vec::new();
    while n != 0 {
        out.push(DIGITS[(n % 36).unsigned_abs() as usize]);
        n /= 36;
    }
    if negative {
        out.push(b'-');
    }
    out.reverse();
    String::from_utf8(out).expect("ASCII digits")
}

/// MIME type from the extension, with a UTF-8 charset for text types like
/// Go's `mime.TypeByExtension`. `None` means no Content-Type (never sniffed).
fn content_type_for(path: &Path) -> Option<String> {
    let mime = mime_guess::from_path(path).first_raw()?;
    if mime.starts_with("text/") || mime == "application/javascript" {
        Some(format!("{mime}; charset=utf-8"))
    } else {
        Some(mime.to_owned())
    }
}

#[derive(PartialEq, Eq)]
enum Cond {
    None,
    True,
    False,
}

fn etag_strong_match(a: &str, b: &str) -> bool {
    a == b && !a.is_empty() && !a.starts_with("W/")
}

fn etag_weak_match(a: &str, b: &str) -> bool {
    a.trim_start_matches("W/") == b.trim_start_matches("W/")
}

/// Iterates the entity tags of an `If-Match`/`If-None-Match` header.
fn etag_list(value: &str) -> impl Iterator<Item = &str> {
    value.split(',').map(str::trim).filter(|s| !s.is_empty())
}

fn header_str<'a>(headers: &'a HeaderMap, name: &header::HeaderName) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

fn unix_secs(t: SystemTime) -> i64 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs() as i64,
        Err(e) => -(e.duration().as_secs() as i64),
    }
}

async fn serve_content<B>(
    req: &Request<B>,
    mut headers: HeaderMap,
    filename: &str,
    info: &std::fs::Metadata,
    etag: Option<&str>,
) -> Response<Body> {
    let size = info.len();
    let modtime = info.modified().ok().filter(|t| unix_secs(*t) > 1);
    if let Some(modtime) = modtime {
        headers.insert(
            header::LAST_MODIFIED,
            HeaderValue::from_str(&httpdate::fmt_http_date(modtime)).expect("valid date"),
        );
    }

    let req_headers = req.headers();
    let is_get_or_head = req.method() == Method::GET || req.method() == Method::HEAD;

    // If-Match / If-Unmodified-Since
    let mut cond = match header_str(req_headers, &header::IF_MATCH) {
        None => Cond::None,
        Some(v) => {
            if etag_list(v).any(|t| t == "*" || etag.is_some_and(|e| etag_strong_match(t, e))) {
                Cond::True
            } else {
                Cond::False
            }
        }
    };
    if cond == Cond::None
        && let (Some(v), Some(modtime)) = (
            header_str(req_headers, &header::IF_UNMODIFIED_SINCE),
            modtime,
        )
        && let Ok(since) = httpdate::parse_http_date(v)
    {
        cond = if unix_secs(modtime) <= unix_secs(since) {
            Cond::True
        } else {
            Cond::False
        };
    }
    if cond == Cond::False {
        return with_headers(StatusCode::PRECONDITION_FAILED, headers, body::empty());
    }

    // If-None-Match / If-Modified-Since
    let none_match = match header_str(req_headers, &header::IF_NONE_MATCH) {
        None => Cond::None,
        Some(v) => {
            if etag_list(v).any(|t| t == "*" || etag.is_some_and(|e| etag_weak_match(t, e))) {
                Cond::False
            } else {
                Cond::True
            }
        }
    };
    let not_modified = match none_match {
        Cond::False => {
            if !is_get_or_head {
                return with_headers(StatusCode::PRECONDITION_FAILED, headers, body::empty());
            }
            true
        }
        Cond::None if is_get_or_head => {
            match (header_str(req_headers, &header::IF_MODIFIED_SINCE), modtime) {
                (Some(v), Some(modtime)) => httpdate::parse_http_date(v)
                    .is_ok_and(|since| unix_secs(modtime) <= unix_secs(since)),
                _ => false,
            }
        }
        _ => false,
    };
    if not_modified {
        headers.remove(header::CONTENT_TYPE);
        headers.remove(header::CONTENT_LENGTH);
        headers.remove(header::CONTENT_ENCODING);
        if headers.contains_key(header::ETAG) {
            headers.remove(header::LAST_MODIFIED);
        }
        return with_headers(StatusCode::NOT_MODIFIED, headers, body::empty());
    }

    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));

    // Range / If-Range
    let mut range_header = header_str(req_headers, &header::RANGE).map(str::to_owned);
    if range_header.is_some()
        && let Some(if_range) = header_str(req_headers, &header::IF_RANGE)
    {
        let matches = if if_range.starts_with('"') || if_range.starts_with("W/") {
            etag.is_some_and(|e| etag_strong_match(if_range, e))
        } else {
            match (httpdate::parse_http_date(if_range), modtime) {
                (Ok(t), Some(modtime)) => unix_secs(t) == unix_secs(modtime),
                _ => false,
            }
        };
        if !matches {
            range_header = None;
        }
    }

    let (status, start, length) = match range_header.as_deref().map(|r| parse_range(r, size)) {
        None | Some(RangeResult::Ignore) => (StatusCode::OK, 0, size),
        Some(RangeResult::Unsatisfiable) => {
            headers.insert(
                header::CONTENT_RANGE,
                HeaderValue::from_str(&format!("bytes */{size}")).expect("valid header"),
            );
            return with_headers(
                StatusCode::RANGE_NOT_SATISFIABLE,
                headers,
                body::full("invalid range: failed to overlap"),
            );
        }
        Some(RangeResult::Single(start, length)) => {
            headers.insert(
                header::CONTENT_RANGE,
                HeaderValue::from_str(&format!("bytes {start}-{}/{size}", start + length - 1))
                    .expect("valid header"),
            );
            (StatusCode::PARTIAL_CONTENT, start, length)
        }
    };

    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(length));

    if req.method() == Method::HEAD || length == 0 {
        return with_headers(status, headers, body::empty());
    }

    match open_range(filename, start, length).await {
        Ok(body) => with_headers(status, headers, body),
        Err(e) => {
            tracing::warn!(file = filename, error = %e, "cannot open file");
            body::status_response(StatusCode::INTERNAL_SERVER_ERROR, "")
        }
    }
}

fn with_headers(status: StatusCode, headers: HeaderMap, body: Body) -> Response<Body> {
    let mut response = Response::new(body);
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    response
}

async fn open_range(filename: &str, start: u64, length: u64) -> std::io::Result<Body> {
    let mut file = tokio::fs::File::open(filename).await?;
    if start > 0 {
        file.seek(std::io::SeekFrom::Start(start)).await?;
    }
    let stream = tokio_util::io::ReaderStream::with_capacity(file.take(length), 64 * 1024)
        .map_ok(Frame::data)
        .map_err(|e| -> BoxError { Box::new(e) });
    Ok(StreamBody::new(stream).boxed_unsync())
}

#[derive(Debug, PartialEq, Eq)]
enum RangeResult {
    /// Serve the whole content: no usable range, or several ranges.
    Ignore,
    Unsatisfiable,
    Single(u64, u64),
}

/// Parses a `Range` header like Go's `parseRange`. Multiple ranges are not
/// supported: the whole content is served instead of `multipart/byteranges`.
fn parse_range(header: &str, size: u64) -> RangeResult {
    let Some(spec) = header.strip_prefix("bytes=") else {
        return RangeResult::Ignore;
    };

    let mut ranges = Vec::new();
    let mut no_overlap = false;
    for part in spec.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let Some((start, end)) = part.split_once('-') else {
            return RangeResult::Unsatisfiable;
        };
        let (start, end) = (start.trim(), end.trim());
        if start.is_empty() {
            // Suffix range: the last N bytes.
            let Ok(n) = end.parse::<u64>() else {
                return RangeResult::Unsatisfiable;
            };
            if n == 0 {
                no_overlap = true;
                continue;
            }
            let n = n.min(size);
            ranges.push((size - n, n));
        } else {
            let Ok(first) = start.parse::<u64>() else {
                return RangeResult::Unsatisfiable;
            };
            if first >= size {
                no_overlap = true;
                continue;
            }
            let last = if end.is_empty() {
                size - 1
            } else {
                match end.parse::<u64>() {
                    Ok(last) if last >= first => last.min(size - 1),
                    _ => return RangeResult::Unsatisfiable,
                }
            };
            ranges.push((first, last - first + 1));
        }
    }

    match ranges.len() {
        0 if no_overlap => RangeResult::Unsatisfiable,
        0 => RangeResult::Ignore,
        1 => RangeResult::Single(ranges[0].0, ranges[0].1),
        _ => RangeResult::Ignore,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        assert_eq!(parse_range("bytes=0-4", 10), RangeResult::Single(0, 5));
        assert_eq!(parse_range("bytes=5-", 10), RangeResult::Single(5, 5));
        assert_eq!(parse_range("bytes=-3", 10), RangeResult::Single(7, 3));
        assert_eq!(parse_range("bytes=8-100", 10), RangeResult::Single(8, 2));
        assert_eq!(parse_range("bytes=10-", 10), RangeResult::Unsatisfiable);
        assert_eq!(parse_range("bytes=5-1", 10), RangeResult::Unsatisfiable);
        assert_eq!(parse_range("bytes=0-1,4-5", 10), RangeResult::Ignore);
        assert_eq!(parse_range("items=0-1", 10), RangeResult::Ignore);
    }

    #[test]
    fn hidden_files() {
        let hide = vec!["secret.txt".to_owned(), "/srv/conf".to_owned()];
        assert!(file_hidden("/srv/www/secret.txt", &hide));
        assert!(!file_hidden("/srv/www/secret.txt.bak", &hide));
        assert!(file_hidden("/srv/conf/app.toml", &hide));
        assert!(file_hidden("/srv/conf", &hide));
        assert!(!file_hidden("/srv/config", &hide));
    }

    #[test]
    fn base36_like_go() {
        assert_eq!(base36(0), "0");
        assert_eq!(base36(35), "z");
        assert_eq!(base36(36), "10");
        assert_eq!(base36(-36), "-10");
    }
}
