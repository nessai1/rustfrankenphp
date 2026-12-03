#!/usr/bin/env bash
# Builds a ZTS PHP with the embed SAPI into .php/<version>-zts-debug and points
# .php/current at it. The frankenphp-sys build script uses .php/current by default.
#
# Usage: scripts/build-php.sh [version]   (default: 8.5.13)
set -euo pipefail

VERSION="${1:-8.5.13}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
PREFIX="$ROOT/.php/$VERSION-zts-debug"
SRC="$ROOT/.php/src"

mkdir -p "$SRC"
cd "$SRC"

if [ ! -d "php-$VERSION" ]; then
	curl -sSfL -o "php-$VERSION.tar.gz" "https://www.php.net/distributions/php-$VERSION.tar.gz"
	tar xzf "php-$VERSION.tar.gz"
fi

cd "php-$VERSION"

# --enable-zend-max-execution-timers is only available on Linux and FreeBSD.
EXTRA=()
if [ "$(uname -s)" = "Linux" ]; then
	EXTRA+=(--enable-zend-max-execution-timers)
fi

./configure --prefix="$PREFIX" \
	--disable-all --enable-debug --enable-zts --enable-embed --disable-zend-signals \
	--disable-cgi --enable-cli --without-pear --without-iconv \
	--enable-session --enable-pcntl --enable-posix --enable-ctype --enable-filter \
	--enable-tokenizer --enable-mbstring --disable-mbregex \
	"${EXTRA[@]}"

make -j"$(getconf _NPROCESSORS_ONLN)"
make install

ln -sfn "$(basename "$PREFIX")" "$ROOT/.php/current"
"$PREFIX/bin/php" -r 'echo PHP_VERSION, " ZTS=", var_export(PHP_ZTS, true), PHP_EOL;'
