# rustfrankenphp

Port of [FrankenPHP](https://github.com/php/frankenphp) to Rust: PHP embedded in a Rust host.

The PHP side (SAPI, request lifecycle, worker mode, environment handling) is the
upstream FrankenPHP C layer, used with one small addition (see
`crates/frankenphp-sys/csrc/PATCHES.md`). The Rust crates replace the Go host:
thread orchestration, request dispatch, autoscaling, the CGI layer, the HTTP server
and the CLI.

Design notes: [`../docs/frankenphp-rust-port.md`](../docs/frankenphp-rust-port.md).

## Layout

| Path | Content |
|---|---|
| `crates/frankenphp-sys` | Builds the upstream C sources (`csrc/`) against libphp; raw FFI declarations |
| `crates/frankenphp-sys/csrc/frankenphp_host.h` | The host callbacks the C layer calls (implemented in Rust) |
| `crates/frankenphp-sys/csrc/glue.c` | Accessors for PHP structs, so Rust never depends on their layout |
| `crates/frankenphp` | The library: runtime, threads, workers, CGI layer, `Server::handle` |
| `crates/frankenphp-server` | HTTP server and `rustfrankenphp` binary (`run`, `reload`, `php-server`, `php-cli`) |
| `crates/frankenphp-mercure` | In-process Mercure hub (protocol 1.0, 0.x compatibility mode) |
| `crates/frankenphp-testext` | Upstream test PHP extensions, for the extension registration test |
| `testdata` | PHP fixtures copied from upstream, plus `connection_status_slow.php` |

Upstream revision of the C sources: `crates/frankenphp-sys/csrc/UPSTREAM_REVISION`.

## Requirements

PHP 8.2+ built thread-safe (ZTS) with the embed SAPI and without Zend signals.
On Linux and FreeBSD, also `--enable-zend-max-execution-timers` (timeouts are
disabled otherwise). `scripts/build-php.sh` builds one into `.php/`:

```sh
scripts/build-php.sh          # PHP 8.5.13 by default
cargo test --workspace
scripts/test-linux.sh         # the workspace test suite in a Linux container
docker build -t rustfrankenphp .
docker run -p 8080:8080 -v "$PWD/public:/app/public" rustfrankenphp
```

To use another PHP installation, set `FRANKENPHP_PHP_CONFIG` to its `php-config`.

## Library features

| Feature | API |
|---|---|
| Runtime lifecycle, repeatable init/shutdown, config validation | `init`, `shutdown`, `validate`, `Config` |
| Thread budget (`num_threads`, `max_threads`, `auto`), autoscaling, idle downscaling | `Config::num_threads`, `max_threads`, `max_idle_time` |
| Queueing with `max_wait_time` (503), cancellation when the client leaves | `Config::max_wait_time` |
| Thread restart after `max_requests` | `Config::max_requests` |
| Classic mode and worker mode (`frankenphp_handle_request()`) | `WorkerConfig` |
| Workers by path, by name, by request matcher, scoped to a server | `WorkerConfig::matcher`, `server`, `RequestOptions::worker_name` |
| Worker boot failure policy, restart and crash handling | `WorkerConfig::max_consecutive_failures` |
| Full restart of PHP (`opcache_reset()`, admin restart, file watcher) | `restart_workers` |
| File watching and hot reload (one group per site) | `WorkerConfig::watch`, `Config::hot_reload` |
| Extension workers: messages and requests sent by the host | `WorkerConfig::extension`, `WorkersHandle` |
| CGI variables, `split_path`, path security checks, request env overrides | `Server`, `RequestOptions` |
| Request body streaming, size limit (413), idle timeout | `RequestOptions::max_body_size`, `body_timeout` |
| Response streaming, `fastcgi_finish_request()`, client abort detection | |
| 103 Early Hints | `RequestOptions::on_informational` |
| `mercure_publish()` through a host-provided hub | `MercureHub`, `Config::mercure_hub` |
| `frankenphp_log()` with attributes, PHP logs | `tracing` |
| Prometheus metrics (upstream names and labels) | `PrometheusMetrics`, `Metrics` |
| Thread state for debugging (upstream JSON shape) | `debug_state` |
| `phpinfo()` rows | `add_phpinfo_entry` |
| CLI mode (`php script.php`, `php -r`) | `execute_script_cli`, `execute_code_cli` |
| PHP extensions compiled into the binary | `register_extension` |
| Embedded application archive | `extract_embedded_app`, `embedded_app_path` |

## Server

`crates/frankenphp-server` provides the `rustfrankenphp` binary, the counterpart of the
FrankenPHP Caddy module: `php_server` routing (`try_files`, `split`, index redirects,
static files, worker `match`), HTTP/1.1 and HTTP/2 (TLS with ALPN, optional h2c),
compression, automatic HTTPS with ACME (TLS-ALPN-01), Mercure and hot reload, the admin
API (`/frankenphp/workers/restart`, `/frankenphp/threads`, `/metrics`, `/load`),
configuration reload without restart (`reload`, `SIGHUP`), graceful shutdown and the
`php-server`/`php-cli` commands. The configuration is TOML; see its README.

Not available compared to Caddy: HTTP/3, 103 Early Hints over HTTP (hyper has no
server-side API for informational responses), Caddyfile placeholders, ACME challenges
other than TLS-ALPN-01.

## Tests

The upstream Go test suite is ported to Rust (`crates/*/tests`). Tests that depend
on Go internals (goroutines, channels, the cgo pinner) are replaced by black-box
equivalents that check the same behavior through the public API.

### Differences from upstream tests

| Test | Difference | Reason |
|---|---|---|
| `ServerVariable` | No `#hash` fragment in the request URL | The `http` crate does not accept fragments in request URIs; clients never send them |
| `ResponseHeaders` | Status 101–199 set by the script is expected as 200 | Upstream asserts what `httptest.ResponseRecorder` records; over HTTP the final status is 200 |
| `MalformedCookie` | No NUL byte in the `Cookie` header | The `http` crate rejects NUL in header values |
| `OutOfMemory` | No 3 MiB query string step | The `http` crate limits request URIs to 64 KiB |
| `ConnectionAbort` | The client disconnects after the first chunk (`connection_status_slow.php`) | A request whose client is gone before a thread takes it is skipped instead of executed |
| `EarlyHints` | Checked through `RequestOptions::on_informational` | Informational responses are delivered to a host callback |
| `ExecuteCLICodePHPInfoAsText` | Expects a `Rust` row instead of `Go` | Host-specific phpinfo rows |
| Mercure tests | The hub is a test double implementing `MercureHub` | The Mercure hub is provided by the host |

## Differences from upstream behavior

- **CLI execution** runs PHP on the calling thread instead of a dedicated thread
  (see `PATCHES.md`): on macOS, signals blocked by every thread are delivered to the
  main thread, which crashes `pcntl_signal()` handlers otherwise.
- **The request queue is FIFO.** Upstream hands requests over through Go channels,
  whose receivers are picked at random.
- **`max_threads = auto`** reads the cgroup memory limit directly; upstream gets it
  through the Go memory limit.

## License

MIT. The C sources in `crates/frankenphp-sys/csrc`, the test extension in
`crates/frankenphp-testext/csrc` and the fixtures in `testdata` come from FrankenPHP
(MIT, see `crates/frankenphp-sys/csrc/LICENSE.frankenphp`).
