//! Port of upstream `internal/testext` TestRegisterExtension.

use frankenphp::{Config, Server};
use http_body_util::BodyExt;

async fn get(server: &Server, url: &str) -> (http::StatusCode, String) {
	let request = http::Request::get(url).body(http_body_util::Empty::<bytes::Bytes>::new()).unwrap();
	let response = server.handle(request, Default::default()).await.unwrap();
	let status = response.status();
	let body = response.into_body().collect().await.unwrap().to_bytes();
	(status, String::from_utf8_lossy(&body).into_owned())
}

async fn assert_extensions_loaded(server: &Server, minit_calls: usize) {
	let (_, body) = get(server, "http://example.com/index.php").await;
	assert_eq!(
		body,
		format!("ext1: loaded\next2: loaded\next2_answer: 42\nEXT2_MINIT_CALLS: {minit_calls}\n")
	);
}

#[test]
fn register_extension() {
	// SAFETY: the module entries are static C data.
	unsafe {
		frankenphp::register_extension(frankenphp_testext::module1());
		frankenphp::register_extension(frankenphp_testext::module2());
	}

	let server = Server::new(concat!(env!("CARGO_MANIFEST_DIR"), "/testdata")).unwrap();
	// One thread: the request following a failed startup runs on the same thread.
	let config = || Config {
		num_threads: Some(1),
		..Default::default()
	};

	frankenphp::init(config()).unwrap();
	let rt = tokio::runtime::Runtime::new().unwrap();

	// MINIT handlers of extensions coexist with the host's signal handlers (SA_ONSTACK added).
	// SAFETY: plain C function.
	assert_eq!(unsafe { frankenphp_testext::test_signal_handler() }, 0);

	rt.block_on(async {
		assert_extensions_loaded(&server, 1).await;

		if frankenphp::php_version().version_id < 80600 {
			// ext2 fails the request startup; its output handler calls putenv() during the shutdown.
			let (status, _) = get(&server, "http://example.com/index.php?fail_startup").await;
			assert_eq!(status, http::StatusCode::INTERNAL_SERVER_ERROR);
			let (_, body) = get(&server, "http://example.com/getenv.php").await;
			assert_eq!(body, "bool(false)\n");
		}
	});

	// Rebooting the main thread starts the PHP modules again.
	assert!(frankenphp::restart_workers());
	rt.block_on(assert_extensions_loaded(&server, 2));

	// So does a new init.
	frankenphp::shutdown();
	frankenphp::init(config()).unwrap();
	rt.block_on(assert_extensions_loaded(&server, 3));
	frankenphp::shutdown();
}
