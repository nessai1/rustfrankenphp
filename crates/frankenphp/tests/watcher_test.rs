//! Port of upstream `watcher_test.go`.

mod common;

use std::path::PathBuf;
use std::time::Duration;

use common::{Handler, TestOptions, run_test, testdata, testdata_dir};
use parking_lot::Mutex;

/// Time to wait for the watcher debounce to take effect.
const POLLING_TIME: Duration = Duration::from_millis(250);

/// In tests checking for no reload: poll 3x250ms = 0.75s.
const MIN_TIMES_TO_POLL_FOR_CHANGES: usize = 3;

/// In tests checking for a reload: poll at most 60x250ms = 15s.
const MAX_TIMES_TO_POLL_FOR_CHANGES: usize = 60;

/// Both tests write the same file.
static TEST_FILE_LOCK: Mutex<()> = Mutex::new(());

/// Restores the test file to its state before the test.
struct TestFileGuard {
    path: PathBuf,
    original: Option<Vec<u8>>,
}

impl TestFileGuard {
    fn new() -> Self {
        let path = testdata_dir().join("files").join("test.txt");
        let original = std::fs::read(&path).ok();
        Self { path, original }
    }
}

impl Drop for TestFileGuard {
    fn drop(&mut self) {
        match &self.original {
            Some(content) => {
                let _ = std::fs::write(&self.path, content);
            }
            None => {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }
}

fn watched_worker(pattern: &str) -> TestOptions {
    let pattern = format!("{}/{pattern}", testdata_dir().display());
    TestOptions::worker("worker-with-counter.php")
        .nb_workers(1)
        .parallel(1)
        .configure(move |c| c.workers[0].watch = vec![pattern.clone()])
}

#[test]
fn workers_should_reload_on_matching_pattern() {
    let _lock = TEST_FILE_LOCK.lock();
    let _guard = TestFileGuard::new();

    run_test(watched_worker("**/*.txt"), |h, _| async move {
        let request_body_has_reset = poll_for_worker_reset(&h, MAX_TIMES_TO_POLL_FOR_CHANGES).await;
        assert!(request_body_has_reset);
    });
}

#[test]
fn workers_should_not_reload_on_excluding_pattern() {
    let _lock = TEST_FILE_LOCK.lock();
    let _guard = TestFileGuard::new();

    run_test(watched_worker("**/*.php"), |h, _| async move {
        let request_body_has_reset = poll_for_worker_reset(&h, MIN_TIMES_TO_POLL_FOR_CHANGES).await;
        assert!(!request_body_has_reset);
    });
}

async fn poll_for_worker_reset(h: &Handler, limit: usize) -> bool {
    // First an initial request to start the request counter.
    let body = h
        .get("http://example.com/worker-with-counter.php")
        .await
        .body;
    assert_eq!(body, "requests:1");

    // Then spam file updates and check whether the request counter resets.
    for _ in 0..limit {
        update_test_file(&testdata("files/test.txt"), "updated");
        tokio::time::sleep(POLLING_TIME).await;
        let body = h
            .get("http://example.com/worker-with-counter.php")
            .await
            .body;
        if body == "requests:1" {
            return true;
        }
    }

    false
}

fn update_test_file(file_name: &str, content: &str) {
    let path = PathBuf::from(file_name);
    std::fs::create_dir_all(path.parent().expect("parent directory")).expect("create directory");
    std::fs::write(&path, content).expect("write test file");
}
