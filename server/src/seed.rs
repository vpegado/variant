//! Demo data used by the Next.js reference app.

use crate::db::{self, Db};
use crate::engine::{Condition, Op, Status};
use crate::schema::{Field, FieldType};
use serde_json::{Value, json};

pub struct Seeded {
    pub service_id: i64,
    /// The plaintext key, if one was registered by this call.
    pub api_key: Option<String>,
}

/// Idempotently create `Acme > Web > Storefront` with two variations:
/// `hero-headline` (3 variants, payload carries the copy) and
/// `cta-color` (targeted at desktop users).
pub async fn seed_demo(pool: &Db, api_key: Option<&str>) -> anyhow::Result<Seeded> {
    let org = match sqlx::query_scalar::<_, i64>("SELECT id FROM organizations WHERE slug = 'acme'")
        .fetch_optional(pool)
        .await?
    {
        Some(id) => id,
        None => db::create_org(pool, "Acme Inc", "acme").await?,
    };
    let team = match sqlx::query_scalar::<_, i64>(
        "SELECT id FROM teams WHERE organization_id = ?1 AND slug = 'web'",
    )
    .bind(org)
    .fetch_optional(pool)
    .await?
    {
        Some(id) => id,
        None => db::create_team(pool, org, "Web", "web").await?,
    };
    let service = match sqlx::query_scalar::<_, i64>(
        "SELECT id FROM services WHERE team_id = ?1 AND slug = 'storefront'",
    )
    .bind(team)
    .fetch_optional(pool)
    .await?
    {
        Some(id) => id,
        None => {
            db::create_service(
                pool,
                team,
                "Storefront",
                "storefront",
                "The Next.js reference shop",
            )
            .await?
        }
    };

    for (key, kind, description) in [
        ("device", "string", "desktop or mobile"),
        ("country", "string", "ISO country code"),
        ("returning", "boolean", "has visited before"),
    ] {
        let _ = db::create_context_param(pool, service, key, kind, description).await;
    }

    let existing = db::list_variation_summaries(pool, service).await?;
    if !existing.iter().any(|v| v.key == "hero-headline") {
        let id = db::create_variation(
            pool,
            service,
            "hero-headline",
            "Hero headline",
            "A benefit-led headline sells more than a product-led one.",
        )
        .await?;
        let variants = db::list_variants(pool, id).await?;
        let (control, treatment) = (&variants[0], &variants[1]);
        db::update_variant(pool, id, control.id, "Product-led", 1,
            r#"{"headline":"Handmade ceramic mugs","sub":"Thrown, glazed and fired in our studio."}"#).await?;
        db::update_variant(pool, id, treatment.id, "Benefit-led", 1,
            r#"{"headline":"Your morning coffee, upgraded","sub":"Mugs that keep it warm and feel great in hand."}"#).await?;
        db::create_variant(pool, id, "urgency", "Urgency", 1,
            r#"{"headline":"Only 40 mugs left this batch","sub":"Small-batch stoneware, shipped in 2 days.","badge":"Small batch"}"#).await?;
        db::set_variation_status(pool, id, Status::Running, None).await?;
    }
    if !existing.iter().any(|v| v.key == "cta-color") {
        let id = db::create_variation(
            pool,
            service,
            "cta-color",
            "Buy button color",
            "A high-contrast button gets more clicks.",
        )
        .await?;
        let variants = db::list_variants(pool, id).await?;
        db::update_variant(
            pool,
            id,
            variants[0].id,
            "Neutral",
            1,
            r##"{"color":"#1f2937"}"##,
        )
        .await?;
        db::update_variant(
            pool,
            id,
            variants[1].id,
            "Orange",
            1,
            r##"{"color":"#ea580c"}"##,
        )
        .await?;
        db::set_targeting(
            pool,
            id,
            100,
            &[Condition {
                attribute: "device".into(),
                op: Op::Eq,
                value: "desktop".into(),
            }],
        )
        .await?;
        db::set_variation_status(pool, id, Status::Running, None).await?;
    }

    // Payload schemas (also added to demo databases created before schemas existed).
    for v in db::list_variation_summaries(pool, service).await? {
        let Some(full) = db::get_variation(pool, v.id).await? else {
            continue;
        };
        if !full.schema().is_empty() {
            continue;
        }
        let fields = match v.key.as_str() {
            "hero-headline" => vec![
                field(
                    "headline",
                    FieldType::String,
                    true,
                    Value::Null,
                    "Main heading",
                ),
                field(
                    "sub",
                    FieldType::String,
                    true,
                    Value::Null,
                    "Line under the heading",
                ),
                field(
                    "badge",
                    FieldType::String,
                    false,
                    Value::Null,
                    "Optional label above the heading",
                ),
            ],
            "cta-color" => vec![
                field(
                    "color",
                    FieldType::Color,
                    true,
                    json!("#1f2937"),
                    "Button background",
                ),
                field(
                    "label",
                    FieldType::String,
                    false,
                    json!("Buy"),
                    "Button text before the price",
                ),
            ],
            _ => continue,
        };
        db::set_payload_schema(pool, v.id, &fields).await?;
    }

    // Journey catalog for the shop: the page, the buy button, and the outcomes
    // of buying and signing up.
    let declared = crate::journeys::list_catalog(pool, service).await?;
    if !declared.iter().any(|e| e.declared) {
        let entries: Vec<crate::journeys::EntrySpec> = serde_json::from_value(json!([
            { "kind": "route", "name": "/", "description": "The shop's front page" },
            { "kind": "interaction", "name": "buy_click", "description": "Clicked a Buy button",
              "properties": { "product": { "type": "enum", "values": ["ember", "fjord", "oat"] } } },
            { "kind": "outcome", "name": "purchase", "description": "A purchase went through, or why not",
              "properties": { "product": { "type": "enum", "values": ["ember", "fjord", "oat"] } },
              "codes": ["out_of_stock", "payment_declined"] },
            { "kind": "outcome", "name": "signup", "description": "Joined the newsletter",
              "codes": ["invalid_email"] }
        ]))?;
        for e in &entries {
            crate::journeys::declare(pool, service, e).await?;
        }
    }

    let api_key = match api_key {
        Some(k) if db::authenticate_api_key(pool, k).await?.is_some() => None,
        Some(k) => Some(db::create_api_key(pool, service, "demo", Some(k)).await?),
        None => Some(db::create_api_key(pool, service, "demo", None).await?),
    };
    Ok(Seeded {
        service_id: service,
        api_key,
    })
}

fn field(key: &str, kind: FieldType, required: bool, default: Value, description: &str) -> Field {
    Field {
        key: key.into(),
        kind,
        required,
        default,
        description: description.into(),
    }
}
