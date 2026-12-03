# Changes to the upstream C sources

The files in this directory are copied from FrankenPHP at the revision in
`UPSTREAM_REVISION`. They are used unmodified, except for the changes below.

## `frankenphp_execute_script_cli_inline`

Added to `frankenphp.c` and declared in `frankenphp.h`.

Upstream runs CLI scripts on a dedicated thread to keep PHP signal handlers
away from the Go runtime. On macOS, a process-directed signal that every
thread blocks is still delivered to the main thread. A script that installs
`pcntl_signal()` handlers then crashes, since the handler runs on a thread
without PHP state.

The Rust host has no runtime that needs isolating from PHP signals, so
`frankenphp::execute_script_cli` runs the script on the calling thread through
this function. In a CLI process that thread is the main thread, which then
holds the PHP state the handlers need.
