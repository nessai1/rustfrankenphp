# frankenphp-mercure

In-process [Mercure](https://mercure.rocks) hub for the Rust port of FrankenPHP.

- `Hub` implements `frankenphp::MercureHub`, so `mercure_publish()` dispatches
  updates to the hub without blocking the PHP thread.
- `Hub::handle` serves `/.well-known/mercure`: `GET` subscribes (Server-Sent
  Events), `POST` publishes, `OPTIONS` answers CORS preflight requests.
- `Hub::publish_json` publishes a JSON document, for example hot reload events.

## Usage

```rust
let hub = frankenphp_mercure::Hub::new(frankenphp_mercure::Config::from_env()?)?;

// Give the hub to the PHP runtime (request or worker options).
let shared: frankenphp::SharedMercureHub = std::sync::Arc::new(hub.clone());

// In the HTTP service, before PHP routing:
if frankenphp_mercure::Hub::is_hub_path(req.uri().path()) {
    return Ok(hub.handle(req).await);
}
```

When the hub is served over plain HTTP and `MERCURE_RESOURCE_IDENTIFIER` is
unset, insert `RequestScheme::Http` in the request extensions so that the
expected `aud` claim is built with the right scheme.

## Configuration

`Config::from_env()` reads the variables of `frankenphp php-server --mercure`:

| Variable | Default |
| --- | --- |
| `MERCURE_PUBLISHER_JWT_KEY`, `MERCURE_SUBSCRIBER_JWT_KEY` | required |
| `MERCURE_PUBLISHER_JWT_ALG`, `MERCURE_SUBSCRIBER_JWT_ALG` | `HS256` |
| `MERCURE_TRUSTED_ISSUERS` | `https://localhost` |
| `MERCURE_RESOURCE_IDENTIFIER` | URL of the hub the client contacted |

Variables specific to this port, mirroring directives of the reference hub:
`MERCURE_ANONYMOUS`, `MERCURE_CORS_ORIGINS`, `MERCURE_PUBLISH_ORIGINS`,
`MERCURE_HEARTBEAT` (default `40s`), `MERCURE_WRITE_TIMEOUT` (default `600s`),
`MERCURE_HISTORY_SIZE` (default `0`, history disabled) and
`MERCURE_PROTOCOL_VERSION_COMPATIBILITY` (`8` accepts the 0.x drafts).

`HS*` keys are shared secrets; `RS*`, `PS*`, `ES*` and `EdDSA` keys are PEM
encoded public keys.

## Protocol

The hub implements the current specification (no version identifier), as
upstream FrankenPHP does:

- subscriptions with `match`, `match_exact` and `match_urlpattern` (URL
  patterns with regexp groups are rejected), the `*` wildcard, and
  `last_event_id` or the `Last-Event-ID` header, answered with
  `Mercure-Last-Event-ID`;
- access tokens of type `at+jwt` with `iss`, `aud` and `exp` checks and
  `authorization_details` grants, presented in the `Authorization` header or
  in the `__Secure-mercure_access_token` cookie.

With `protocol_version_compatibility` set to 8, the 0.x drafts are accepted
too: the `topic` subscription parameter with URI template selectors, tokens
with the `mercure` claim, the `mercureAuthorization` cookie and the
`lastEventID` parameter.

Not implemented: active subscriptions (subscription events and API),
discovery metadata, the `QUERY` subscription method and update encryption.
