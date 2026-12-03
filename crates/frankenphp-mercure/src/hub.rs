//! The hub: dispatch of updates to subscribers and event history.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};

use bytes::Bytes;
use frankenphp::{MercureError, MercureHub, MercureUpdate};
use parking_lot::Mutex;
use tokio::sync::mpsc;
use url::Url;

use crate::auth::Verifier;
use crate::config::{Config, ConfigError, HUB_PATH};
use crate::sse::format_event;
use crate::topic::{self, Matcher};

/// Reserved `Last-Event-ID` value asking for the whole history.
pub(crate) const EARLIEST: &str = "earliest";

/// Handle to a Mercure hub. Cloning is cheap: clones share the same hub.
#[derive(Clone)]
pub struct Hub {
    pub(crate) shared: Arc<Shared>,
}

pub(crate) struct Shared {
    pub(crate) config: Config,
    pub(crate) publisher: Option<Verifier>,
    pub(crate) subscriber: Option<Verifier>,
    /// Hub URL used when no request is at hand (in-process publication).
    pub(crate) default_hub_url: Url,
    state: Mutex<State>,
    next_subscriber: AtomicU64,
}

#[derive(Default)]
struct State {
    history: VecDeque<Arc<Event>>,
    subscribers: HashMap<u64, Subscriber>,
}

struct Event {
    id: String,
    topics: Vec<String>,
    private: bool,
    sse: Bytes,
}

/// A connected subscriber.
pub(crate) struct Subscriber {
    pub(crate) matchers: Vec<Matcher>,
    /// Topics the token allows reading private updates of; `None` when anonymous.
    pub(crate) grants: Option<Arc<Vec<Matcher>>>,
    pub(crate) hub_url: Url,
    pub(crate) sender: Option<mpsc::Sender<Bytes>>,
}

impl Subscriber {
    fn can_receive(&self, event: &Event) -> bool {
        if !topic::any_match(&self.matchers, &event.topics, &self.hub_url) {
            return false;
        }
        if !event.private {
            return true;
        }
        self.grants
            .as_ref()
            .is_some_and(|grants| topic::any_match(grants, &event.topics, &self.hub_url))
    }
}

/// Result of a subscription: replayed events and the live channel.
pub(crate) struct Subscription {
    pub(crate) replay: VecDeque<Bytes>,
    pub(crate) last_event_id: Option<String>,
    pub(crate) receiver: mpsc::Receiver<Bytes>,
    pub(crate) guard: SubscriberGuard,
}

/// Unregisters the subscriber when dropped.
pub(crate) struct SubscriberGuard {
    shared: Weak<Shared>,
    id: u64,
}

impl Drop for SubscriberGuard {
    fn drop(&mut self) {
        if let Some(shared) = self.shared.upgrade() {
            shared.state.lock().subscribers.remove(&self.id);
        }
    }
}

/// An update validated by the hub.
pub(crate) struct NewUpdate<'a> {
    pub(crate) topics: Vec<String>,
    pub(crate) data: &'a str,
    pub(crate) private: bool,
    pub(crate) id: Option<String>,
    pub(crate) event_type: &'a str,
    pub(crate) retry: u64,
}

impl Hub {
    /// Creates a hub; fails when a JWT key cannot be parsed.
    pub fn new(config: Config) -> Result<Self, ConfigError> {
        let publisher = config
            .publisher_jwt
            .as_ref()
            .map(|c| Verifier::new(c, "publisher"))
            .transpose()?;
        let subscriber = config
            .subscriber_jwt
            .as_ref()
            .map(|c| Verifier::new(c, "subscriber"))
            .transpose()?;
        let default_hub_url = match &config.resource_identifier {
            Some(id) => Url::parse(id).map_err(|e| ConfigError::InvalidValue {
                name: "MERCURE_RESOURCE_IDENTIFIER",
                value: id.clone(),
                message: e.to_string(),
            })?,
            None => Url::parse(&format!("https://localhost{HUB_PATH}")).expect("valid URL"),
        };
        Ok(Self {
            shared: Arc::new(Shared {
                config,
                publisher,
                subscriber,
                default_hub_url,
                state: Mutex::new(State::default()),
                next_subscriber: AtomicU64::new(1),
            }),
        })
    }

    pub fn config(&self) -> &Config {
        &self.shared.config
    }

    /// Whether `path` is the path served by [`Hub::handle`].
    pub fn is_hub_path(path: &str) -> bool {
        path == HUB_PATH
    }

    /// Number of connected subscribers.
    pub fn subscriber_count(&self) -> usize {
        self.shared.state.lock().subscribers.len()
    }

    /// Publishes `value` serialized as JSON to `topic` (public update) and
    /// returns the event ID. Used, for instance, by hot reloading to notify
    /// browsers of file changes.
    pub fn publish_json<T: serde::Serialize + ?Sized>(
        &self,
        topic: &str,
        value: &T,
    ) -> Result<String, MercureError> {
        let data = serde_json::to_string(value)
            .map_err(|e| MercureError::PublishFailed(format!("cannot serialize update: {e}")))?;
        self.publish_validated(
            NewUpdate {
                topics: vec![topic.to_owned()],
                data: &data,
                private: false,
                id: None,
                event_type: "",
                retry: 0,
            },
            &self.shared.default_hub_url,
        )
    }

    /// Validates and dispatches an update, returning its ID. Never blocks:
    /// subscribers whose buffer is full are disconnected.
    pub(crate) fn publish_validated(
        &self,
        update: NewUpdate<'_>,
        hub_url: &Url,
    ) -> Result<String, MercureError> {
        let invalid = |argument, message| Err(MercureError::InvalidUpdate { argument, message });
        if update.topics.is_empty() {
            return invalid(1, "missing topic".into());
        }
        for t in &update.topics {
            if let Err(message) = topic::validate_topic(t, hub_url) {
                return invalid(1, message);
            }
        }
        if let Err(message) = topic::check_data(update.data) {
            return invalid(2, message);
        }
        let id = match update.id.filter(|id| !id.is_empty()) {
            Some(id) => {
                if let Err(message) = topic::validate_id(&id) {
                    return invalid(4, message);
                }
                id
            }
            None => generate_id(),
        };
        if let Err(message) = topic::validate_type(update.event_type) {
            return invalid(5, message);
        }

        let sse = format_event(&id, update.event_type, update.retry, update.data);
        let event = Arc::new(Event {
            id: id.clone(),
            topics: update.topics,
            private: update.private,
            sse: Bytes::from(sse),
        });
        self.dispatch(event);
        Ok(id)
    }

    fn dispatch(&self, event: Arc<Event>) {
        let history_size = self.shared.config.history_size;
        let mut state = self.shared.state.lock();
        if history_size > 0 {
            if state.history.len() >= history_size {
                state.history.pop_front();
            }
            state.history.push_back(event.clone());
        }
        // The lock is held while sending so that every subscriber receives
        // the events in the order they are recorded in the history.
        for subscriber in state.subscribers.values_mut() {
            if !subscriber.can_receive(&event) {
                continue;
            }
            let Some(sender) = &subscriber.sender else {
                continue;
            };
            if sender.try_send(event.sse.clone()).is_err() {
                // Dropping the sender ends the stream of a slow or gone subscriber.
                tracing::debug!("disconnecting a Mercure subscriber that doesn't keep up");
                subscriber.sender = None;
            }
        }
        state.subscribers.retain(|_, s| s.sender.is_some());
    }

    /// Registers a subscriber and collects the events to replay.
    pub(crate) fn subscribe(
        &self,
        mut subscriber: Subscriber,
        last_event_id: Option<&str>,
    ) -> Subscription {
        let (sender, receiver) = mpsc::channel(self.shared.config.subscriber_buffer.max(1));
        subscriber.sender = Some(sender);
        let id = self.shared.next_subscriber.fetch_add(1, Ordering::Relaxed);

        let mut state = self.shared.state.lock();
        let mut replay = VecDeque::new();
        let response_id = last_event_id.map(|requested| {
            let start = if requested == EARLIEST {
                Some(0)
            } else {
                state
                    .history
                    .iter()
                    .position(|e| e.id == requested)
                    .map(|i| i + 1)
            };
            match start {
                Some(start) => {
                    replay.extend(
                        state
                            .history
                            .iter()
                            .skip(start)
                            .filter(|e| subscriber.can_receive(e))
                            .map(|e| e.sse.clone()),
                    );
                    if requested == EARLIEST {
                        EARLIEST.to_owned()
                    } else {
                        requested.to_owned()
                    }
                }
                None => EARLIEST.to_owned(),
            }
        });
        state.subscribers.insert(id, subscriber);

        Subscription {
            replay,
            last_event_id: response_id,
            receiver,
            guard: SubscriberGuard {
                shared: Arc::downgrade(&self.shared),
                id,
            },
        }
    }
}

impl std::fmt::Debug for Hub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hub")
            .field("subscribers", &self.subscriber_count())
            .finish_non_exhaustive()
    }
}

impl MercureHub for Hub {
    fn publish(&self, update: &MercureUpdate) -> Result<(), MercureError> {
        self.publish_validated(
            NewUpdate {
                topics: update.topics.clone(),
                data: &update.data,
                private: update.private,
                id: Some(update.id.clone()),
                event_type: &update.event_type,
                retry: update.retry,
            },
            &self.shared.default_hub_url,
        )
        .map(|_| ())
    }
}

/// A random version 4 UUID URN.
pub(crate) fn generate_id() -> String {
    uuid::Uuid::new_v4().urn().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::topic::MatcherType;

    fn hub(history_size: usize, buffer: usize) -> Hub {
        Hub::new(Config {
            history_size,
            subscriber_buffer: buffer,
            ..Config::default()
        })
        .unwrap()
    }

    fn subscriber(hub: &Hub, topics: &[&str], grants: Option<&[&str]>) -> Subscriber {
        let url = hub.shared.default_hub_url.clone();
        let compile = |list: &[&str]| -> Vec<Matcher> {
            list.iter()
                .map(|t| Matcher::new(MatcherType::Exact, t, &url).unwrap())
                .collect()
        };
        Subscriber {
            matchers: compile(topics),
            grants: grants.map(|g| Arc::new(compile(g))),
            hub_url: url.clone(),
            sender: None,
        }
    }

    fn update(topic: &str, data: &'static str, private: bool) -> MercureUpdate {
        MercureUpdate {
            topics: vec![topic.to_owned()],
            data: data.to_owned(),
            private,
            id: String::new(),
            event_type: String::new(),
            retry: 0,
        }
    }

    fn drain(rx: &mut mpsc::Receiver<Bytes>) -> Vec<String> {
        let mut out = Vec::new();
        while let Ok(b) = rx.try_recv() {
            out.push(String::from_utf8(b.to_vec()).unwrap());
        }
        out
    }

    #[test]
    fn private_updates_are_filtered() {
        let hub = hub(0, 16);
        let mut anonymous = hub.subscribe(subscriber(&hub, &["*"], None), None);
        let mut allowed = hub.subscribe(subscriber(&hub, &["*"], Some(&["a"])), None);
        let mut other = hub.subscribe(subscriber(&hub, &["*"], Some(&["b"])), None);

        hub.publish(&update("a", "secret", true)).unwrap();
        hub.publish(&update("a", "public", false)).unwrap();

        let anonymous = drain(&mut anonymous.receiver);
        assert_eq!(anonymous.len(), 1);
        assert!(anonymous[0].contains("data: public"));
        assert_eq!(drain(&mut allowed.receiver).len(), 2);
        assert_eq!(drain(&mut other.receiver).len(), 1);
    }

    #[test]
    fn alternate_topics_grant_private_access() {
        let hub = hub(0, 16);
        let mut s = hub.subscribe(subscriber(&hub, &["books/1"], Some(&["users/42"])), None);
        let mut u = update("books/1", "x", true);
        u.topics.push("users/42".into());
        hub.publish(&u).unwrap();
        hub.publish(&update("books/1", "y", true)).unwrap();
        assert_eq!(drain(&mut s.receiver).len(), 1);
    }

    #[test]
    fn routing_matchers_select_topics() {
        let hub = hub(0, 16);
        let mut s = hub.subscribe(subscriber(&hub, &["a"], None), None);
        hub.publish(&update("b", "x", false)).unwrap();
        hub.publish(&update("a", "y", false)).unwrap();
        let events = drain(&mut s.receiver);
        assert_eq!(events.len(), 1);
        assert!(events[0].contains("data: y"));
    }

    #[test]
    fn slow_subscribers_are_dropped_without_blocking() {
        let hub = hub(0, 2);
        let mut slow = hub.subscribe(subscriber(&hub, &["*"], None), None);
        for _ in 0..5 {
            hub.publish(&update("a", "x", false)).unwrap();
        }
        assert_eq!(hub.subscriber_count(), 0);
        assert_eq!(drain(&mut slow.receiver).len(), 2);
        // The channel is closed: the stream ends.
        assert!(slow.receiver.try_recv().is_err());
    }

    #[test]
    fn dropping_the_subscription_unregisters() {
        let hub = hub(0, 2);
        let s = hub.subscribe(subscriber(&hub, &["*"], None), None);
        assert_eq!(hub.subscriber_count(), 1);
        drop(s);
        assert_eq!(hub.subscriber_count(), 0);
    }

    #[test]
    fn history_and_last_event_id() {
        let hub = hub(3, 16);
        let mut ids = Vec::new();
        for i in 0..4 {
            let mut u = update("a", "x", false);
            u.id = format!("id-{i}");
            hub.publish(&u).unwrap();
            ids.push(u.id);
        }
        // id-0 was evicted (history size 3).
        let s = hub.subscribe(subscriber(&hub, &["a"], None), Some("id-1"));
        assert_eq!(s.last_event_id.as_deref(), Some("id-1"));
        assert_eq!(s.replay.len(), 2);
        assert!(String::from_utf8_lossy(&s.replay[0]).contains("id: id-2"));

        let s = hub.subscribe(subscriber(&hub, &["a"], None), Some("id-0"));
        assert_eq!(s.last_event_id.as_deref(), Some(EARLIEST));
        assert!(s.replay.is_empty());

        let s = hub.subscribe(subscriber(&hub, &["a"], None), Some(EARLIEST));
        assert_eq!(s.last_event_id.as_deref(), Some(EARLIEST));
        assert_eq!(s.replay.len(), 3);

        let s = hub.subscribe(subscriber(&hub, &["a"], None), None);
        assert_eq!(s.last_event_id, None);
        assert!(s.replay.is_empty());
    }

    #[test]
    fn replay_respects_private_updates() {
        let hub = hub(10, 16);
        hub.publish(&update("a", "secret", true)).unwrap();
        hub.publish(&update("a", "public", false)).unwrap();
        let s = hub.subscribe(subscriber(&hub, &["a"], None), Some(EARLIEST));
        assert_eq!(s.replay.len(), 1);
    }

    #[test]
    fn rejects_invalid_updates() {
        let hub = hub(0, 16);
        let err = hub
            .publish(&update("/.well-known/mercure/x", "", false))
            .unwrap_err();
        assert!(matches!(
            err,
            MercureError::InvalidUpdate { argument: 1, .. }
        ));
        let mut u = update("a", "", false);
        u.event_type = "mercure".into();
        assert!(matches!(
            hub.publish(&u).unwrap_err(),
            MercureError::InvalidUpdate { argument: 5, .. }
        ));
        let mut u = update("a", "", false);
        u.id = "#1".into();
        assert!(matches!(
            hub.publish(&u).unwrap_err(),
            MercureError::InvalidUpdate { argument: 4, .. }
        ));
    }

    #[test]
    fn publish_json_and_generated_ids() {
        let hub = hub(10, 16);
        let id = hub
            .publish_json(
                "https://frankenphp.dev/hot-reload/x",
                &serde_json::json!({"a": 1}),
            )
            .unwrap();
        assert!(id.starts_with("urn:uuid:") && id.len() == 45, "{id}");
        let s = hub.subscribe(
            subscriber(&hub, &["https://frankenphp.dev/hot-reload/x"], None),
            Some(EARLIEST),
        );
        assert_eq!(
            String::from_utf8_lossy(&s.replay[0]),
            format!("data: {{\"a\":1}}\nid: {id}\n\n")
        );
    }
}
