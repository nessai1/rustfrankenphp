#!/usr/bin/env bash
# Builds PHP (ZTS, embed, max execution timers) and runs the workspace test suite
# in a Linux container. The PHP build and the cargo target directory are kept
# in Docker volumes between runs.
#
# Usage: scripts/test-linux.sh [cargo test arguments]
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
IMAGE="${RUST_IMAGE:-rust:1.92-slim}"

docker run --rm \
	-v "$ROOT":/src:ro \
	-v rustfrankenphp-linux-php:/php \
	-v rustfrankenphp-linux-target:/target \
	-v rustfrankenphp-linux-cargo:/usr/local/cargo/registry \
	-e CARGO_TARGET_DIR=/target \
	-e FRANKENPHP_PHP_CONFIG=/php/current/bin/php-config \
	"$IMAGE" bash -euo pipefail -c '
		apt-get update -qq >/dev/null
		apt-get install -y -qq --no-install-recommends build-essential pkg-config curl ca-certificates procps >/dev/null

		if [ ! -x /php/current/bin/php-config ]; then
			VERSION=8.5.13
			mkdir -p /php/src && cd /php/src
			curl -sSfL -o php.tar.gz "https://www.php.net/distributions/php-$VERSION.tar.gz"
			tar xzf php.tar.gz && cd "php-$VERSION"
			./configure --prefix=/php/$VERSION-zts-debug \
				--disable-all --enable-debug --enable-zts --enable-embed --disable-zend-signals \
				--enable-zend-max-execution-timers --disable-cgi --enable-cli --without-pear --without-iconv \
				--enable-session --enable-pcntl --enable-posix --enable-ctype --enable-filter \
				--enable-tokenizer --enable-mbstring --disable-mbregex >/dev/null
			make -j"$(nproc)" >/dev/null 2>&1
			make install >/dev/null
			ln -sfn /php/$VERSION-zts-debug /php/current
		fi

		# The source is read-only: work on a copy without the macOS build artifacts.
		mkdir -p /work && cd /src
		tar --exclude=./target --exclude=./target-* --exclude=./.php -cf - . | tar -xf - -C /work
		cd /work
		cargo test --workspace --no-fail-fast '"$*"' 2>&1
	'
