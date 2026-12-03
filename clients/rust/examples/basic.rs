//! Resolve the demo's hero headline and report a purchase.
//!
//! ```sh
//! VARIANT_URL=http://localhost:8080 VARIANT_API_KEY=vk_demo_storefront_key cargo run --example basic
//! ```

use serde::Deserialize;
use variant_client::{Context, Conversion, Fallback, VariantClient, random_unit_id};

/// The payload fields of the `hero-headline` variation.
#[derive(Debug, Deserialize)]
struct Hero {
    headline: String,
    sub: String,
    badge: Option<String>,
}

#[tokio::main]
async fn main() -> Result<(), variant_client::Error> {
    let variant = VariantClient::new(
        std::env::var("VARIANT_URL").unwrap_or_else(|_| "http://localhost:8080".into()),
        std::env::var("VARIANT_API_KEY").unwrap_or_else(|_| "vk_demo_storefront_key".into()),
    )?;

    let unit_id = random_unit_id();
    let ctx = Context::new(&unit_id)
        .attr("device", "desktop")
        .attr("country", "SE");
    let fallback = Fallback::new(
        "control",
        Hero {
            headline: "Handmade ceramic mugs".into(),
            sub: "Thrown, glazed and fired in our studio.".into(),
            badge: None,
        },
    );
    let hero = variant.get_variant("hero-headline", &ctx, fallback).await;
    println!("unit {unit_id} got {:?} ({:?})", hero.variant, hero.reason);
    if let Some(badge) = &hero.payload.badge {
        println!("[{badge}]");
    }
    println!("{}\n{}", hero.payload.headline, hero.payload.sub);

    variant.track(Conversion::new(&unit_id, "purchase").value(49.0));
    variant.flush().await;
    Ok(())
}
