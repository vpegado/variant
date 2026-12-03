# variant-client

Rust client for [Variant](../../README.md), the self-hosted A/B testing service.
It is async (Tokio and reqwest with rustls). It resolves variants, decodes their
payloads into your own types, and sends conversions in batches.

```toml
[dependencies]
variant-client = { git = "https://github.com/vpegado/variant" }
serde = { version = "1", features = ["derive"] }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

```rust
use serde::Deserialize;
use variant_client::{Context, Conversion, Fallback, VariantClient};

/// The payload fields of the variation, as defined in the dashboard.
#[derive(Deserialize)]
struct Hero {
    headline: String,
    sub: Option<String>,
}

let variant = VariantClient::new(std::env::var("VARIANT_URL")?, std::env::var("VARIANT_API_KEY")?)?;

let ctx = Context::new(&user.id).attr("country", "SE").attr("device", "mobile");
let hero = variant
    .get_variant("hero-headline", &ctx, Fallback::new("control", Hero { headline: "Handmade ceramic mugs".into(), sub: None }))
    .await;
render(&hero.payload.headline);

variant.track(Conversion::new(&user.id, "purchase").value(49.0));
```

- **Never fails on the render path.** `get_variant` and `resolve` return the
  fallback, usually your control experience, with `reason: Reason::Error` in
  these cases:
  - the server is unreachable or slow (1.5 s timeout by default);
  - the variation is unknown;
  - the payload no longer fits your type, for example after a field was renamed
    in the dashboard.

  Problems go to `on_error`, which by default prints them to stderr.
- **Typed payloads.** `get_variant::<P>` deserializes the payload with serde.
  Use `Option<T>` for fields that are neither required nor defaulted. Use
  `serde_json::Value` if you don't want a type.
- **Several variations at once.** Call
  `variant.resolve(&ctx, ResolveOptions::only(["a", "b"]))`, then
  `result.get("a", fallback)` for each one.
- **Impressions.** Resolving records an impression. If the variant may not be
  shown, use `get_variant_deferred` and call
  `track_impression(unit_id, variation)` once it is.
- **Events.** `track` and `track_impression` queue events, and a background
  task on the current Tokio runtime sends them every second or every 50 events.
  A network or server error is retried once.
  - Call `variant.flush().await` before a short-lived process or serverless
    handler returns.
  - Events still queued when the last client is dropped are lost.
- **Sharing.** The client is cheap to clone, so keep one per process.
  `Builder` sets the timeout, flush interval, batch size, error hook and your
  own `reqwest::Client`.

Run the example against a local server that has the demo seed:

```sh
cargo run --example basic
```

The tests start a real Variant server in-process (`cargo test`).
