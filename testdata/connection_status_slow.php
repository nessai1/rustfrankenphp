<?php

// Variant of connection_status.php for the Rust port: the client disconnects
// after the first chunk, so the script waits until the disconnect is visible.
ignore_user_abort(true);

require_once __DIR__.'/_executor.php';

return function () {
	if($_GET['finish'] ?? false) {
		frankenphp_finish_request();
	}

	echo 'hi';
	flush();
	for ($n = 0; $n < 100 && connection_status() === 0; $n++) {
		usleep(20000);
		echo '.';
		flush();
	}
	$status = (string) connection_status();
	error_log("request {$_GET['i']}: " . $status);
};
