//! `mercure_publish()` support: updates are validated like the Mercure
//! protocol requires, then handed to a hub implemented by the host.

use std::sync::Arc;

/// An update published by `mercure_publish()`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MercureUpdate {
	pub topics: Vec<String>,
	pub data: String,
	pub private: bool,
	/// Event ID; generated (`urn:uuid:...`) when the script passes none.
	pub id: String,
	pub event_type: String,
	pub retry: u64,
}

/// Error returned by a hub.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MercureError {
	/// The update violates the protocol; the argument position (1-based) of
	/// `mercure_publish()` at fault and the message.
	InvalidUpdate { argument: u32, message: String },
	/// The hub could not dispatch the update.
	PublishFailed(String),
}

/// A Mercure hub receiving the updates of `mercure_publish()`.
pub trait MercureHub: Send + Sync {
	fn publish(&self, update: &MercureUpdate) -> Result<(), MercureError>;
}

/// Shared hub handle, settable per runtime, worker or request.
pub type SharedMercureHub = Arc<dyn MercureHub>;

const RESERVED_NAMESPACE: &str = "/.well-known/mercure";

/// Validates an update like the reference hub does before dispatching it.
pub(crate) fn validate(update: &MercureUpdate) -> Result<(), MercureError> {
	let invalid = |argument, message: String| Err(MercureError::InvalidUpdate { argument, message });

	if update.topics.is_empty() {
		return invalid(1, "missing topic".into());
	}

	for topic in &update.topics {
		if topic.is_empty() || topic.contains(['\n', '\r']) {
			return invalid(1, format!("{topic:?}: invalid topic"));
		}
		if topic == "*" {
			return invalid(1, format!("{topic:?}: the wildcard topic is reserved for subscriptions"));
		}

		let path = match topic.find("://") {
			Some(scheme_end) => {
				let rest = &topic[scheme_end + 3..];
				rest.find('/').map_or("", |i| &rest[i..])
			}
			None => topic.as_str(),
		};
		if path == RESERVED_NAMESPACE || path.starts_with(&format!("{RESERVED_NAMESPACE}/")) {
			return invalid(
				1,
				format!("{topic:?}: topic value resolves into the reserved {RESERVED_NAMESPACE:?} namespace"),
			);
		}
	}

	if update.data.contains('\0') {
		return invalid(2, "\"data\" field must not contain NUL bytes".into());
	}

	if update.id.contains(['\n', '\r']) || update.id.starts_with('#') || update.id == "earliest" {
		return invalid(
			4,
			"\"id\" field must not contain line breaks, start with \"#\" or be \"earliest\"".into(),
		);
	}

	if update.event_type.contains(['\n', '\r']) {
		return invalid(5, "\"type\" field must not contain line breaks".into());
	}

	Ok(())
}

/// A random version 4 UUID URN, used as the default event ID.
pub(crate) fn generate_id() -> String {
	let mut bytes = [0u8; 16];
	// SAFETY: fills the buffer with random bytes.
	if unsafe { libc::getentropy(bytes.as_mut_ptr().cast(), bytes.len()) } != 0 {
		let nanos = std::time::SystemTime::now()
			.duration_since(std::time::UNIX_EPOCH)
			.map(|d| d.as_nanos())
			.unwrap_or_default();
		bytes = nanos.to_le_bytes();
	}
	bytes[6] = (bytes[6] & 0x0f) | 0x40;
	bytes[8] = (bytes[8] & 0x3f) | 0x80;

	let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
	format!(
		"urn:uuid:{}-{}-{}-{}-{}",
		&hex[0..8],
		&hex[8..12],
		&hex[12..16],
		&hex[16..20],
		&hex[20..32]
	)
}

#[cfg(test)]
mod tests {
	use super::*;

	fn update(topics: &[&str]) -> MercureUpdate {
		MercureUpdate {
			topics: topics.iter().map(|t| (*t).to_owned()).collect(),
			data: String::new(),
			private: false,
			id: String::new(),
			event_type: String::new(),
			retry: 0,
		}
	}

	#[test]
	fn reserved_namespace() {
		assert!(validate(&update(&["/.well-known/mercure/subscriptions"])).is_err());
		assert!(validate(&update(&["https://example.com/.well-known/mercure"])).is_err());
		assert!(validate(&update(&["/.well-known/mercurex"])).is_ok());
		assert!(validate(&update(&["foo", "bar"])).is_ok());
	}

	#[test]
	fn id_rules() {
		let mut u = update(&["foo"]);
		u.id = "earliest".into();
		assert!(matches!(validate(&u), Err(MercureError::InvalidUpdate { argument: 4, .. })));
	}

	#[test]
	fn generated_ids_are_uuid_urns() {
		let id = generate_id();
		assert!(id.starts_with("urn:uuid:") && id.len() == 45, "{id}");
		assert_ne!(id, generate_id());
	}
}
