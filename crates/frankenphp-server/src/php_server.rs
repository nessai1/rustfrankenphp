//! The `php_server` route list, reproduced from upstream `parsePhpServer`
//! (`caddy/module.go`):
//!
//! 1. worker `match` routes, preceded by a static file route when the file
//!    server is enabled;
//! 2. a 308 redirect of directories holding the index file to their
//!    canonical, slash-terminated path;
//! 3. a rewrite to the first existing `try_files` candidate, with the
//!    `split_path` remainder appended;
//! 4. the PHP route (`*.php`, `*.php/*` for each split extension);
//! 5. the file server for other paths, and a 404 for `.php` sources.

use std::time::Duration;

use http::header::{HeaderValue, LOCATION};
use http::uri::PathAndQuery;
use http::{Request, Response, StatusCode, Uri};
use http_body::Body as HttpBody;
use http_body_util::BodyExt;

use crate::body::{self, Body};
use crate::file_server::{FileServer, escape_path};
use crate::matcher::{PathMatcher, decode_path};

/// Routing configuration of one `php_server` block.
pub struct PhpServer {
    pub(crate) server: frankenphp::Server,
    /// Absolute configured root, used by the file matchers.
    root: String,
    /// Lowercase split extensions.
    split: Vec<String>,
    php_paths: PathMatcher,
    php_sources: PathMatcher,
    worker_static_excluded: PathMatcher,
    worker_matches: PathMatcher,
    /// `None` when `index off`.
    rewrite: Option<Rewrite>,
    file_server: Option<FileServer>,
    body_timeout: Option<Duration>,
    max_body_size: Option<u64>,
    /// Paths where scripts are not executed.
    no_php: PathMatcher,
}

struct Rewrite {
    try_files: Vec<String>,
    /// Index file probed by the canonical redirect, if enabled.
    redirect_index: Option<String>,
}

pub struct PhpServerOptions {
    pub root: String,
    pub split: Vec<String>,
    /// `None` disables the redirect and the rewrite (`index off`).
    pub index: Option<String>,
    pub try_files: Option<Vec<String>>,
    pub file_server: Option<FileServer>,
    pub worker_matches: Vec<String>,
    pub body_timeout: Option<Duration>,
    pub max_body_size: Option<u64>,
    /// Path patterns where PHP is never executed.
    pub no_php: Vec<String>,
}

impl PhpServer {
    pub fn new(server: frankenphp::Server, options: PhpServerOptions) -> Self {
        let split: Vec<String> = options
            .split
            .iter()
            .map(|s| s.to_ascii_lowercase())
            .collect();

        let mut php_paths = Vec::new();
        for ext in &split {
            php_paths.push(format!("*{ext}"));
            php_paths.push(format!("*{ext}/*"));
        }
        let php_sources = vec!["*.php".to_owned(), "*.php/*".to_owned()];
        let mut excluded = php_sources.clone();
        excluded.extend(php_paths.iter().cloned());

        let rewrite = options.index.map(|index| {
            let dir_index = format!("{{http.request.uri.path}}/{index}");
            let (try_files, redirect) = match options.try_files {
                None if options.file_server.is_none() => (vec![dir_index, index.clone()], true),
                None => (
                    vec![
                        "{http.request.uri.path}".to_owned(),
                        dir_index,
                        index.clone(),
                    ],
                    true,
                ),
                Some(try_files) => {
                    // Caddyfile expands placeholder shorthands before the comparison.
                    let try_files: Vec<String> =
                        try_files.iter().map(|t| expand_shorthands(t)).collect();
                    let redirect = try_files.contains(&dir_index);
                    (try_files, redirect)
                }
            };
            Rewrite {
                try_files,
                redirect_index: redirect.then_some(index),
            }
        });

        Self {
            server,
            root: frankenphp::cgi::clean_path(&options.root),
            split,
            php_paths: PathMatcher::new(&php_paths),
            php_sources: PathMatcher::new(&php_sources),
            worker_static_excluded: PathMatcher::new(&excluded),
            worker_matches: PathMatcher::new(&options.worker_matches),
            rewrite,
            file_server: options.file_server,
            body_timeout: options.body_timeout,
            max_body_size: options.max_body_size,
            no_php: PathMatcher::new(&options.no_php),
        }
    }

    pub fn server(&self) -> &frankenphp::Server {
        &self.server
    }

    /// Routes a request. Returns `None` when no route handles it (only
    /// possible with the file server disabled).
    pub async fn handle<B>(&self, req: Request<B>) -> Option<Response<Body>>
    where
        B: HttpBody<Data = bytes::Bytes> + Send + 'static,
        B::Error: std::fmt::Display + Send,
    {
        let original_uri = req
            .uri()
            .path_and_query()
            .map_or_else(|| "/".to_owned(), |pq| pq.as_str().to_owned());
        let original_path = decode_path(req.uri().path());

        // 1. worker match routes
        if !self.worker_matches.is_empty() {
            if let Some(file_server) = &self.file_server
                && self
                    .file_matches(
                        &["{http.request.uri.path}".to_owned()],
                        &original_path,
                        false,
                    )
                    .is_some()
                && !self
                    .worker_static_excluded
                    .matches(&original_path, req.uri().path())
            {
                return Some(file_server.serve(&req, &original_path).await);
            }

            if self
                .worker_matches
                .matches(&original_path, req.uri().path())
            {
                return Some(self.php(req, original_uri).await);
            }
        }

        let mut req = req;
        if let Some(rewrite) = &self.rewrite {
            // 2. canonical directory redirect
            if let Some(index) = &rewrite.redirect_index
                && !PathMatcher::new(["*/"]).matches(&original_path, req.uri().path())
                && self
                    .file_matches(
                        &[format!("{{http.request.uri.path}}/{index}")],
                        &original_path,
                        false,
                    )
                    .is_some()
            {
                return Some(canonical_redirect(req.uri()));
            }

            // 3. try_files rewrite
            if let Some(m) = self.file_matches(&rewrite.try_files, &original_path, true) {
                let new_path = format!("{}{}", m.relative, m.remainder);
                if new_path != original_path {
                    req = rewrite_path(req, &new_path);
                }
            }
        }

        let path = decode_path(req.uri().path());

        // 4. PHP route
        if self.php_paths.matches(&path, req.uri().path()) {
            if self.no_php.matches(&path, req.uri().path()) {
                return Some(body::status_response(StatusCode::FORBIDDEN, ""));
            }
            return Some(self.php(req, original_uri).await);
        }

        // 5. file server and hidden PHP sources
        match &self.file_server {
            Some(file_server) => {
                if self.php_sources.matches(&path, req.uri().path()) {
                    Some(body::status_response(StatusCode::NOT_FOUND, ""))
                } else {
                    Some(file_server.serve(&req, &original_path).await)
                }
            }
            None => None,
        }
    }

    async fn php<B>(&self, req: Request<B>, original_uri: String) -> Response<Body>
    where
        B: HttpBody<Data = bytes::Bytes> + Send + 'static,
        B::Error: std::fmt::Display + Send,
    {
        let options = frankenphp::RequestOptions {
            original_uri: Some(original_uri),
            body_timeout: self.body_timeout,
            max_body_size: self.max_body_size,
            ..Default::default()
        };

        match self.server.handle(req, options).await {
            Ok(response) => response.map(|b| {
                b.map_err(|never| -> crate::body::BoxError { match never {} })
                    .boxed_unsync()
            }),
            Err(frankenphp::Error::NotRunning) => {
                body::status_response(StatusCode::SERVICE_UNAVAILABLE, "FrankenPHP is not running")
            }
            Err(e) => {
                tracing::error!(error = %e, "PHP request failed");
                body::status_response(StatusCode::INTERNAL_SERVER_ERROR, "")
            }
        }
    }

    /// Caddy's `file` matcher with the `first_exist` policy: returns the
    /// first candidate that exists, honoring the trailing slash convention
    /// (directory if and only if the candidate ends with `/`).
    fn file_matches(&self, try_files: &[String], path: &str, split: bool) -> Option<FileMatch> {
        for pattern in try_files {
            let expanded = expand_placeholders(pattern, path);
            let cleaned = frankenphp::cgi::clean_path(&expanded);
            let (mut before, remainder) = if split {
                self.first_split(&cleaned)
            } else {
                (cleaned, String::new())
            };
            if pattern.ends_with('/') && !before.ends_with('/') {
                before.push('/');
            }

            let full = frankenphp::cgi::sanitized_path_join(&self.root, &before);
            let Ok(info) = std::fs::metadata(&full) else {
                continue;
            };
            if full.ends_with('/') != info.is_dir() {
                continue;
            }

            let relative = full
                .strip_prefix(self.root.as_str())
                .unwrap_or(&full)
                .to_owned();
            return Some(FileMatch {
                relative,
                remainder,
            });
        }
        None
    }

    fn first_split(&self, path: &str) -> (String, String) {
        if self.split.is_empty() {
            return (path.to_owned(), String::new());
        }
        match frankenphp::cgi::split_pos(path, &self.split) {
            Some(pos) => (path[..pos].to_owned(), path[pos..].to_owned()),
            None => (path.to_owned(), String::new()),
        }
    }
}

struct FileMatch {
    relative: String,
    remainder: String,
}

/// Replaces the Caddyfile placeholder shorthands with their full names.
fn expand_shorthands(pattern: &str) -> String {
    pattern
        .replace("{path}", "{http.request.uri.path}")
        .replace("{dir}", "{http.request.uri.path.dir}")
        .replace("{file}", "{http.request.uri.path.file}")
}

/// Replaces the request path placeholders of a `try_files` entry.
fn expand_placeholders(pattern: &str, path: &str) -> String {
    let (dir, file) = match path.rfind('/') {
        Some(i) => (&path[..=i], &path[i + 1..]),
        None => ("", path),
    };
    pattern
        .replace("{http.request.uri.path.dir}", dir)
        .replace("{http.request.uri.path.file}", file)
        .replace("{http.request.uri.path}", path)
        .replace("{path}", path)
        .replace("{dir}", dir)
        .replace("{file}", file)
}

/// `./{last escaped segment}/{?query}`: a reference relative to the last
/// segment resolves against the requested URL, so it cannot leave the origin.
fn canonical_redirect(uri: &Uri) -> Response<Body> {
    let raw_path = uri.path();
    let file = raw_path.rsplit('/').next().unwrap_or("");
    let mut location = format!("./{file}/");
    if let Some(query) = uri.query().filter(|q| !q.is_empty()) {
        location.push('?');
        location.push_str(query);
    }

    let mut response = body::status_response(StatusCode::PERMANENT_REDIRECT, "");
    match HeaderValue::from_str(&location) {
        Ok(value) => {
            response.headers_mut().insert(LOCATION, value);
            response
        }
        Err(_) => body::status_response(StatusCode::BAD_REQUEST, ""),
    }
}

/// Replaces the request path, keeping the query string like Caddy's
/// `rewrite` does when the new URI has none.
fn rewrite_path<B>(req: Request<B>, new_path: &str) -> Request<B> {
    let (mut parts, body) = req.into_parts();
    let mut pq = escape_path(new_path);
    if let Some(query) = parts.uri.query() {
        pq.push('?');
        pq.push_str(query);
    }

    let mut uri_parts = parts.uri.clone().into_parts();
    match PathAndQuery::try_from(pq) {
        Ok(pq) => {
            uri_parts.path_and_query = Some(pq);
            if let Ok(uri) = Uri::from_parts(uri_parts) {
                parts.uri = uri;
            }
        }
        Err(e) => tracing::debug!(error = %e, "cannot rewrite the request path"),
    }

    Request::from_parts(parts, body)
}
