//! Runs PHP scripts like the `php` CLI, used by the CLI integration tests
//! (port of upstream `internal/testcli`).
//!
//! Usage: testcli script.php [args...] | testcli -r 'code' [args...]

use std::fmt;

use tracing::field::{Field, Visit};
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields};
use tracing_subscriber::registry::LookupSpan;

/// Formats events as `LEVEL message attrs`, like Go's default slog output.
struct PlainFormat;

struct Fields {
	message: String,
	attrs: String,
}

impl Visit for Fields {
	fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
		match field.name() {
			"message" => self.message = format!("{value:?}"),
			"attrs" => self.attrs = format!("{value:?}"),
			name => self.attrs.push_str(&format!(" {name}={value:?}")),
		}
	}
}

impl<S, N> FormatEvent<S, N> for PlainFormat
where
	S: tracing::Subscriber + for<'a> LookupSpan<'a>,
	N: for<'a> FormatFields<'a> + 'static,
{
	fn format_event(&self, _: &FmtContext<'_, S, N>, mut writer: Writer<'_>, event: &tracing::Event<'_>) -> fmt::Result {
		let mut fields = Fields {
			message: String::new(),
			attrs: String::new(),
		};
		event.record(&mut fields);
		writeln!(writer, "{} {}{}", event.metadata().level(), fields.message, fields.attrs)
	}
}

fn main() {
	tracing_subscriber::fmt()
		.event_format(PlainFormat)
		.with_writer(std::io::stderr)
		.init();

	let args: Vec<String> = std::env::args().collect();
	if args.len() <= 1 {
		eprintln!("Usage: testcli script.php");
		std::process::exit(1);
	}

	std::process::exit(frankenphp::execute_script_cli(&args[0], &args));
}
