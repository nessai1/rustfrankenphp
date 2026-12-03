//! Port of upstream `mercure_test.go`. The hub is the host's: the tests use
//! an in-memory hub and a failing one.

mod common;

use std::sync::Arc;

use common::{TestOptions, run_test};
use frankenphp::{MercureError, MercureHub, MercureHubHandle, MercureUpdate};
use parking_lot::Mutex;

#[derive(Default)]
struct MemoryHub {
    updates: Mutex<Vec<MercureUpdate>>,
}

impl MercureHub for MemoryHub {
    fn publish(&self, update: &MercureUpdate) -> Result<(), MercureError> {
        self.updates.lock().push(update.clone());
        Ok(())
    }
}

struct FailingHub;

impl MercureHub for FailingHub {
    fn publish(&self, _: &MercureUpdate) -> Result<(), MercureError> {
        Err(MercureError::PublishFailed("dispatch failed".into()))
    }
}

fn with_hub(opts: TestOptions, hub: Arc<dyn MercureHub>) -> TestOptions {
    opts.configure(move |c| c.mercure_hub = Some(hub.clone()))
}

fn mercure_publish(opts: TestOptions) {
    let hub = Arc::new(MemoryHub::default());
    run_test(with_hub(opts, hub.clone()), |h, i| async move {
        let body = h.get(&format!("https://example.com/mercure-publish.php?i={i}")).await.body;
        for expected in [
            "update 1: myid".to_owned(),
            "update 2: urn:uuid:".to_owned(),
            "update 3: urn:uuid:".to_owned(),
            r#"error 1: mercure_publish(): Argument #1 ($topics) "/.well-known/mercure/subscriptions": topic value resolves into the reserved "/.well-known/mercure" namespace"#.to_owned(),
            "error 2: mercure_publish(): Argument #6 ($retry) must be greater than or equal to 0".to_owned(),
            "error 3: mercure_publish(): Argument #1 ($topics) must only contain strings, int given".to_owned(),
            r#"error 4: mercure_publish(): Argument #4 ($id) "id" field"#.to_owned(),
        ] {
            assert!(body.contains(&expected), "missing {expected}\n{body}");
        }
    });

    let updates = hub.updates.lock();
    let first = updates.iter().find(|u| u.id == "myid").expect("update 1 published");
    assert_eq!(first.topics, vec!["foo".to_owned()]);
    assert_eq!(first.data, "bar");
    assert!(first.private);
    assert_eq!(first.event_type, "mytype");
    assert_eq!(first.retry, 10);
    assert!(updates.iter().any(|u| u.topics == vec!["baz".to_owned(), "qux".to_owned()]));
}

#[test]
fn mercure_publish_module() {
    mercure_publish(TestOptions::default());
}

#[test]
fn mercure_publish_worker() {
    mercure_publish(TestOptions::worker("index.php"));
}

#[test]
fn mercure_publish_per_request_hub() {
    let hub: Arc<dyn MercureHub> = Arc::new(MemoryHub::default());
    run_test(TestOptions::default().parallel(1), move |h, _| {
        let hub = hub.clone();
        async move {
            let mut req = common::TestRequest::get("https://example.com/mercure-publish-error.php");
            req.options.mercure_hub = Some(MercureHubHandle(hub));
            let body = h.send(req).await.body;
            assert!(!body.contains("error"), "{body}");
        }
    });
}

#[test]
fn mercure_publish_without_hub() {
    run_test(TestOptions::default(), |h, _| async move {
        let body = h.get("https://example.com/mercure-publish-error.php").await.body;
        assert!(body.contains("error: No Mercure hub configured"), "{body}");
    });
}

#[test]
fn mercure_publish_failed() {
    run_test(with_hub(TestOptions::default(), Arc::new(FailingHub)), |h, _| async move {
        let body = h.get("https://example.com/mercure-publish-error.php").await.body;
        assert!(body.contains("error: Publish failed: dispatch failed"), "{body}");
    });
}
