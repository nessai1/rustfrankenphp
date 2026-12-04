# frankenphp-server

HTTP server and command line of the Rust port of FrankenPHP. It runs the
`frankenphp` runtime behind hyper/tokio and reproduces the `php_server`
directive of the upstream Caddy module.

## Usage

```sh
# Serve the current directory on :80
rustfrankenphp php-server

# Common options (same flags as upstream)
rustfrankenphp php-server --root public --listen 127.0.0.1:8080 \
    --worker public/index.php,4 --watch --access-log --debug --no-compress

# Serve a domain with automatic HTTPS (ACME) and the built-in Mercure hub
MERCURE_PUBLISHER_JWT_KEY=... MERCURE_SUBSCRIBER_JWT_KEY=... \
    rustfrankenphp php-server --domain example.com --mercure

# Start from a configuration file
rustfrankenphp run --config frankenphp.toml

# Apply a new configuration to the running server (admin endpoint POST /load)
rustfrankenphp reload --config frankenphp.toml [--address 127.0.0.1:2019]

# Run a PHP script or code like the CLI SAPI; the exit status is the script's
rustfrankenphp php-cli script.php arg1 arg2
rustfrankenphp php-cli -r 'echo PHP_VERSION;'

rustfrankenphp version
```

`--watch` without a value uses `./**/*.{env,php,twig,yaml,yml}` and applies
to the first worker. `--domain` serves the site on `:443` (unless `--listen`
is given) for that host only, obtains its certificate with ACME and redirects
HTTP requests on `:80` to HTTPS. `--mercure` (`-m`) mounts the Mercure hub,
configured from the `MERCURE_*` environment variables as upstream (see the
`frankenphp-mercure` README; `MERCURE_PUBLISHER_JWT_KEY` and
`MERCURE_SUBSCRIBER_JWT_KEY` are required).

The server stops gracefully on SIGINT and SIGTERM: it keeps serving during
`shutdown_delay`, ends Mercure subscriptions, closes the listeners, lets
in-flight requests finish within `grace_period`, then stops PHP. SIGHUP
reloads the configuration file given to `run`.

## Configuration

The TOML file mirrors the Caddyfile: Caddy global options at the top level,
the `frankenphp` global option in `[frankenphp]`, and one `[[site]]` per
`php_server` block. Durations are strings such as `"30s"`, `"500ms"` or `"0"`.
Unknown keys are rejected.

```toml
metrics = true              # FrankenPHP Prometheus metrics on the admin endpoint
shutdown_delay = "0s"       # keep serving after a shutdown signal
grace_period = "30s"        # time given to in-flight requests

http_port = 80              # HTTP to HTTPS redirect listener of ACME sites
auto_https = "on"           # or "disable_redirects"

[admin]
listen = "127.0.0.1:2019"   # default
disabled = false

[mercure]                   # built-in hub, mounted on the sites (see below)
publisher_jwt = { key = "!ChangeMe!", alg = "HS256" }   # or key_env = "VAR"
subscriber_jwt = { key_env = "MERCURE_SUBSCRIBER_JWT_KEY" }
trusted_issuers = ["https://localhost"]   # default
resource_identifier = "https://example.com/.well-known/mercure"  # default: URL the client used
anonymous = false
cors_origins = ["https://app.example.com"]
publish_origins = []
heartbeat = "40s"           # "0" disables keep-alive comments
write_timeout = "600s"      # maximum subscription lifetime, "0" disables it
history_size = 0            # updates kept for Last-Event-ID; 0 disables history
subscriber_buffer = 1024
cookie_name = "__Secure-mercure_access_token"
protocol_version_compatibility = 8        # also accept the 0.x drafts
max_publish_body = "1MiB"

[log]
format = "text"             # or "json"
level = "info"              # tracing filter; RUST_LOG takes precedence

[frankenphp]
num_threads = 8
max_threads = "auto"        # or an integer
max_wait_time = "10s"
max_idle_time = "5s"
max_requests = 0
php_ini = { memory_limit = "256M", "opcache.enable" = 1 }

[[frankenphp.workers]]      # global worker, path relative to the working directory
file = "public/index.php"
name = "app"                # default: absolute path of the file
num = 4                     # default: twice the number of CPUs
max_threads = 8
env = { APP_ENV = "prod" }
watch = true                # or a list of glob patterns
max_consecutive_failures = 6

[[site]]
listen = [":8080"]          # ":port" listens on all IPv4 interfaces
hosts = []                  # virtual hosts when several sites share a listener
name = "app"                # default: first host, then first listen address
root = "public"             # default: working directory
split = [".php"]
index = "index.php"         # "off" disables the directory redirect and the rewrite
try_files = ["{path}", "{path}/index.php", "index.php"]  # default shown
file_server = true          # false, or { hide = [...], precompressed = ["zstd", "br", "gzip"], index_names = [...] }
resolve_root_symlink = true
env = { FOO = "bar" }
request_body_timeout = "60s" # idle timeout of body reads; "0" disables
max_body_size = "10MB"      # 413 above it; integer bytes also accepted
compression = true          # zstd, br, gzip
access_log = false
protocols = ["h1", "h2"]    # add "h2c" for HTTP/2 over cleartext
tls = { cert = "cert.pem", key = "key.pem" }
# or automatic HTTPS:
# tls = { acme = { email = "admin@example.com", domains = ["example.com"],
#                  cache_dir = "/var/lib/rustfrankenphp/acme",
#                  directory_url = "https://acme-v02.api.letsencrypt.org/directory" } }
mercure = true              # default true when [mercure] is set
hot_reload = true           # or ["src/**/*.php"], or { topic = "...", watch = [...] }
deny = ["/private/*"]       # Caddy path patterns answered with 403 before any route
no_php = ["/uploads/*"]     # 403 instead of running a script resolved under these paths

[[site.workers]]            # site worker, path relative to the site root
file = "worker.php"
match = ["/api/*"]          # Caddy path patterns routed to this worker
```

`try_files` placeholders: `{path}` / `{http.request.uri.path}`, `{dir}` /
`{http.request.uri.path.dir}`, `{file}` / `{http.request.uri.path.file}`.

## Routing

Each site applies the `php_server` route list of upstream `parsePhpServer`:

1. worker `match` routes, preceded by a static file route when the file
   server is enabled and the path is not a PHP path;
2. a 308 redirect of directories containing the index file to the
   slash-terminated path, with a relative `Location` (`./<segment>/?query`);
3. a rewrite to the first existing `try_files` candidate (Caddy `file`
   matcher semantics: candidates relative to the root, trailing `/` means
   directory only, split at the first split extension ending a segment);
4. PHP for `*.php` and `*.php/*` paths of each split extension, with the
   original URI as `REQUEST_URI`;
5. the static file server for other paths, and 404 for `.php` sources.

Two options of this server, not present upstream, add access rules to the
list: `deny` answers matching request paths with 403 before any route,
including native Rust routes; `no_php` answers with 403 when the script to run
(step 4, after the `try_files` rewrite) is under a matching path. Both use the
Caddy path matcher: case-insensitive, on the cleaned and decoded path.

The static file server sends `ETag` and `Last-Modified`, answers
conditional requests (`If-Match`, `If-None-Match`, `If-Modified-Since`,
`If-Unmodified-Since`, `If-Range`) and single byte ranges, serves directory
index files with canonical slash redirects, and hides the configuration file.

Sites with the Mercure hub answer `/.well-known/mercure` with the hub
before this route list; hub responses are never compressed.

## Mercure

`[mercure]` creates one hub for the process. It is mounted on every site
unless the site sets `mercure = false`, and `mercure_publish()` publishes to
it. Over plain HTTP the expected `aud` claim of access tokens is built with
the `http` scheme unless `resource_identifier` is set. A reload keeps the hub
and its subscribers when the `[mercure]` table is unchanged; otherwise the
subscriptions of the previous hub end and clients reconnect.

## Hot reload

`hot_reload` (per site, requires the site to mount the hub) watches the
given glob patterns, `./**/*.{css,env,gif,htm,html,jpg,jpeg,js,mjs,php,png,svg,twig,webp,xml,yaml,yml}`
by default, and publishes the changed paths as a JSON array of strings to
the topic, `https://frankenphp.dev/hot-reload/<hash>` by default.
`$_SERVER['FRANKENPHP_HOT_RELOAD']` holds `/.well-known/mercure?match=<topic>`
for the client library, and `opcache.revalidate_freq` defaults to `0`.

## Configuration reload

`POST /load` on the admin endpoint (`Content-Type: application/toml`, the
default when the header is absent), `rustfrankenphp reload` and SIGHUP apply
a new configuration without restarting the process:

1. the configuration is parsed and validated (including
   `frankenphp::validate`), the hub and certificate managers are prepared
   and the new addresses are bound; any error answers 400 with
   `{"error": "..."}` and the running configuration keeps serving;
2. PHP is stopped and started with the new configuration
   (`frankenphp::shutdown` then `frankenphp::init`); if `init` fails, for
   example a worker failing at boot, the previous PHP configuration is
   started again and the error is returned;
3. listeners on addresses present in both configurations keep their socket
   and serve the new sites; listeners on removed addresses stop accepting
   and drain their connections within `grace_period`. The admin listener is
   kept unless `[admin]` changes.

Regular requests queued in the PHP runtime survive its restart (core
behavior). Log settings are applied at startup only.

## Automatic HTTPS

`tls = { acme = { ... } }` obtains and renews the site certificate through
ACME with the TLS-ALPN-01 challenge (rustls-acme), so the HTTPS listener must
be reachable on port 443 from the CA. Domains default to the site `hosts`;
the account and certificates are cached in `cache_dir`, by default
`$XDG_DATA_HOME/rustfrankenphp/acme` or `~/.local/share/rustfrankenphp/acme`;
the CA defaults to Let's Encrypt production. Unless `auto_https =
"disable_redirects"` or a site already listens on `http_port`, a listener on
`:http_port` (80) answers requests for these domains with a 308 redirect to
HTTPS.

The admin endpoint serves `POST /load`, `POST /frankenphp/workers/restart`,
`GET /frankenphp/threads` (debug state as JSON) and `GET /metrics`.

## Limitations

- 103 Early Hints: hyper 1.x has no server-side API for informational
  responses. Hints sent by PHP are dropped; the final response is unaffected.
- No HTTP/3, embedded applications or Caddyfile support.
- Automatic HTTPS supports the TLS-ALPN-01 challenge only (no HTTP-01 or
  DNS-01, hence no wildcard certificates), one ACME CA without fallback, no
  internal CA for `localhost` or IP addresses and no on-demand TLS. The
  integration tests serve a certificate from the cache directory; live
  issuance against a CA is not exercised.
- The `/load` endpoint accepts this server's TOML only (no Caddy JSON,
  Caddyfile adapter, `/config` API or persisted autosave).
- One Mercure hub per process, shared by the sites that mount it. Hot reload
  events go to the topics of every site with `hot_reload`, whichever site's
  patterns matched, and carry paths only, not upstream's watcher event
  objects. The default hot reload topic hashes the site name, root and
  patterns, not upstream's encoded module configuration.
- No Caddy placeholders (`{http.request.header.*}`, `{http.vars.*}`) in
  `root` or `env`; `try_files` supports the path placeholders listed above
  and no globs or query strings.
- Path patterns containing `%` are matched against the escaped path with
  simple glob semantics, not Caddy's escape-sequence-aware matcher.
- The `http` crate rejects `<`, `>` and other characters Go accepts in
  request targets: such requests get a 400 response.
- Multiple byte ranges are answered with the whole content (200), not
  `multipart/byteranges`.
- Requests no route handles (file server disabled) get an empty 404.
- TLS uses one certificate (or one ACME certificate manager) per listener;
  there is no SNI-based selection.
- The admin endpoint does not enforce Caddy's `Host`/`Origin` checks: keep it
  on a loopback address.
- Compressed responses are buffered by the encoder: output streamed with
  `flush()` may reach the client later than without compression.
