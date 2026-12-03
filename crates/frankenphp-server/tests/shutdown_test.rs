//! Port of upstream `tests/shutdown_test.sh`: graceful shutdown of the
//! `rustfrankenphp` binary on SIGTERM.
//!
//! Deviation: upstream also probes a `/health` route answering 503 while
//! `{http.shutting_down}` is set; this server has no such placeholder, so the
//! test only checks that PHP requests keep succeeding during `shutdown_delay`.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn tempdir() -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "rustfrankenphp-shutdown-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

struct Server {
    child: Child,
    log: PathBuf,
}

impl Server {
    fn start(dir: &Path, config: &str) -> Self {
        let config_path = dir.join("frankenphp.toml");
        std::fs::write(&config_path, config).unwrap();
        let log = dir.join("server.log");
        let child = Command::new(env!("CARGO_BIN_EXE_rustfrankenphp"))
            .arg("run")
            .arg("--config")
            .arg(&config_path)
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log).unwrap())
            .spawn()
            .expect("spawn rustfrankenphp");
        Self { child, log }
    }

    fn is_running(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
    }

    fn terminate(&self) {
        // SAFETY: plain kill(2) on our child process.
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
    }

    fn logs(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if self.is_running() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[derive(Debug, PartialEq)]
enum Outcome {
    Ok(u16, String),
    /// Connection refused: the listener is closed.
    Closed,
    /// The connection was dropped while the server was closing.
    Closing,
}

async fn request(port: u16, path: &str) -> Outcome {
    // A fresh client per request: pooled connections hide the listener state.
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(1))
        .pool_max_idle_per_host(0)
        .no_proxy()
        .build()
        .unwrap();
    match client
        .get(format!("http://127.0.0.1:{port}{path}"))
        .send()
        .await
    {
        Ok(resp) => {
            let status = resp.status().as_u16();
            match resp.text().await {
                Ok(body) => Outcome::Ok(status, body),
                Err(_) => Outcome::Closing,
            }
        }
        Err(e) if e.is_connect() => Outcome::Closed,
        Err(_) => Outcome::Closing,
    }
}

async fn wait_ready(server: &mut Server, port: u16, expected: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if request(port, "/").await == Outcome::Ok(200, expected.to_owned()) {
            return;
        }
        assert!(
            server.is_running(),
            "server exited before becoming ready:\n{}",
            server.logs()
        );
        assert!(
            Instant::now() < deadline,
            "PHP did not become ready:\n{}",
            server.logs()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

const SLOW_INDEX: &str = r#"<?php
set_time_limit(20);
if (isset($_GET['slow'])) {
	$deadline = hrtime(true) + 10_000_000_000;
	file_put_contents(__DIR__ . '/started', '1');
	while (!is_file(__DIR__ . '/release')) {
		if (hrtime(true) >= $deadline) {
			http_response_code(504);
			exit("Request was not released after HTTP draining\n");
		}
		usleep(10_000);
		clearstatcache();
	}
}
echo "ok\n";
"#;

#[tokio::test(flavor = "multi_thread")]
async fn test_graceful_shutdown_drains_in_flight_requests() {
    for attempt in 1..=3 {
        let dir = tempdir();
        let port = free_port();
        std::fs::write(dir.join("index.php"), SLOW_INDEX).unwrap();
        let mut server = Server::start(
            &dir,
            &format!(
                r#"
                shutdown_delay = "500ms"
                grace_period = "10s"
                [admin]
                disabled = true
                [log]
                format = "json"
                level = "debug"
                [frankenphp]
                num_threads = 2
                [[site]]
                listen = ["127.0.0.1:{port}"]
                root = "{}"
                "#,
                dir.display()
            ),
        );
        wait_ready(&mut server, port, "ok\n").await;

        let slow = tokio::spawn(async move {
            reqwest::Client::builder()
                .timeout(Duration::from_secs(15))
                .no_proxy()
                .build()
                .unwrap()
                .get(format!("http://127.0.0.1:{port}/?slow=1"))
                .send()
                .await
                .expect("in-flight request failed")
                .text()
                .await
                .expect("in-flight response was incomplete")
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        while !dir.join("started").exists() {
            assert!(Instant::now() < deadline, "slow PHP request did not start");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!slow.is_finished(), "slow request finished before SIGTERM");
        server.terminate();

        let mut served_during_delay = false;
        let mut drained_in_flight = false;
        let deadline = Instant::now() + Duration::from_secs(20);
        while server.is_running() {
            assert!(
                Instant::now() < deadline,
                "server did not exit within the shutdown budget"
            );
            match request(port, "/").await {
                Outcome::Ok(status, body) => {
                    assert_eq!(status, 200, "PHP returned HTTP {status} during shutdown");
                    assert_eq!(body, "ok\n", "PHP returned an incomplete response");
                    served_during_delay = true;
                }
                Outcome::Closed if served_during_delay && !slow.is_finished() => {
                    drained_in_flight = true;
                    std::fs::write(dir.join("release"), "").unwrap();
                }
                _ => {}
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let status = server.child.wait().unwrap();
        assert!(
            status.success(),
            "server did not exit successfully:\n{}",
            server.logs()
        );
        assert!(
            server.logs().contains("FrankenPHP shut down"),
            "PHP shutdown did not complete:\n{}",
            server.logs()
        );
        assert_eq!(slow.await.unwrap(), "ok\n");
        assert!(
            served_during_delay,
            "no successful PHP request during shutdown_delay"
        );
        assert!(
            drained_in_flight,
            "in-flight request did not span HTTP draining"
        );
        eprintln!("graceful shutdown: {attempt}/3 passed");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_worker_graceful_shutdown() {
    let dir = tempdir();
    let port = free_port();
    std::fs::write(
        dir.join("index.php"),
        r#"<?php
$handler = static function (): void {
	echo "worker-ok\n";
};
while (frankenphp_handle_request($handler)) {
}
file_put_contents(__DIR__ . '/worker-stopped', 'cleanup-complete');
"#,
    )
    .unwrap();
    let mut server = Server::start(
        &dir,
        &format!(
            r#"
            shutdown_delay = "500ms"
            grace_period = "10s"
            [admin]
            disabled = true
            [frankenphp]
            num_threads = 2
            [[frankenphp.workers]]
            file = "{dir}/index.php"
            num = 1
            [[site]]
            listen = ["127.0.0.1:{port}"]
            root = "{dir}"
            "#,
            dir = dir.display()
        ),
    );
    wait_ready(&mut server, port, "worker-ok\n").await;
    assert!(
        !dir.join("worker-stopped").exists(),
        "worker cleanup ran before SIGTERM"
    );

    server.terminate();
    let deadline = Instant::now() + Duration::from_secs(20);
    while server.is_running() {
        assert!(
            Instant::now() < deadline,
            "worker shutdown exceeded the shutdown budget"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(server.child.wait().unwrap().success(), "{}", server.logs());
    assert_eq!(
        std::fs::read_to_string(dir.join("worker-stopped")).unwrap_or_default(),
        "cleanup-complete",
        "worker cleanup did not complete"
    );
}
