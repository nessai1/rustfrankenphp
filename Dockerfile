# syntax=docker/dockerfile:1
#
# Image of the rustfrankenphp server: PHP (ZTS, embed SAPI, max execution
# timers) plus the server binary.
#
#   docker build -t rustfrankenphp .
#   docker run -p 8080:8080 -v "$PWD/public:/app/public" rustfrankenphp

ARG PHP_VERSION=8.5.13
ARG RUST_VERSION=1.92

FROM rust:${RUST_VERSION}-slim-trixie AS builder

ARG PHP_VERSION

RUN apt-get update \
	&& apt-get install -y --no-install-recommends \
		autoconf bison build-essential ca-certificates curl pkg-config re2c \
		libcurl4-openssl-dev libicu-dev libonig-dev libsodium-dev libsqlite3-dev \
		libssl-dev libxml2-dev libzip-dev zlib1g-dev libpng-dev libjpeg-dev libwebp-dev libfreetype-dev \
	&& rm -rf /var/lib/apt/lists/*

WORKDIR /php
RUN curl -sSfL -o php.tar.gz "https://www.php.net/distributions/php-${PHP_VERSION}.tar.gz" \
	&& tar xzf php.tar.gz \
	&& cd "php-${PHP_VERSION}" \
	&& ./configure --prefix=/usr/local \
		--enable-zts --enable-embed --disable-zend-signals --enable-zend-max-execution-timers \
		--disable-cgi --with-config-file-path=/usr/local/etc/php --with-config-file-scan-dir=/usr/local/etc/php/conf.d \
		--with-openssl --with-curl --with-zlib --with-zip --enable-mbstring --enable-intl \
		--enable-bcmath --enable-calendar --enable-exif --enable-pcntl --enable-sockets \
		--with-sodium --with-mysqli --with-pdo-mysql --with-pdo-sqlite --with-sqlite3 \
		--enable-gd --with-jpeg --with-webp --with-freetype \
	&& make -j"$(nproc)" \
	&& make install \
	&& mkdir -p /usr/local/etc/php/conf.d

WORKDIR /src
COPY . .
ENV FRANKENPHP_PHP_CONFIG=/usr/local/bin/php-config
RUN cargo build --release -p frankenphp-server --bin rustfrankenphp \
	&& cp target/release/rustfrankenphp /usr/local/bin/rustfrankenphp

FROM debian:trixie-slim

RUN apt-get update \
	&& apt-get install -y --no-install-recommends \
		ca-certificates libcurl4t64 libicu76 libonig5 libsodium23 libsqlite3-0 libssl3t64 \
		libxml2 libzip5 zlib1g libpng16-16t64 libjpeg62-turbo libwebp7 libfreetype6 \
	&& rm -rf /var/lib/apt/lists/*

COPY --from=builder /usr/local/lib/libphp.so /usr/local/lib/libphp.so
COPY --from=builder /usr/local/etc/php /usr/local/etc/php
COPY --from=builder /usr/local/lib/php /usr/local/lib/php
COPY --from=builder /usr/local/bin/rustfrankenphp /usr/local/bin/rustfrankenphp
RUN ldconfig

WORKDIR /app
RUN mkdir -p public && printf '<?php\nphpinfo();\n' > public/index.php

EXPOSE 8080
STOPSIGNAL SIGTERM
CMD ["rustfrankenphp", "php-server", "--root", "/app/public", "--listen", "0.0.0.0:8080"]
