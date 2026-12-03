# Variant

A self-hosted A/B testing service. Apps send a context, Variant decides which
variant to show and records the impression. Apps then report conversions, and
the dashboard shows impressions, conversions, conversion rates and significance
per variant.

```
Organization ─┬─ Team ─┬─ Service ─┬─ API keys
              │        │           ├─ Context parameters (country, device, plan…)
              │        │           └─ Variation (one A/B test) ─┬─ Payload schema (fields every variant's payload has)
              │        │                                         ├─ Variants (weight + payload matching the schema)
              │        │                                         ├─ Targeting (traffic %, conditions)
              │        │                                         └─ Overrides (force a variant, e.g. for QA)
```

| Path                     | What                                                         |
|--------------------------|--------------------------------------------------------------|
| `server/`                | Rust service: HTTP API and dashboard (axum, SQLite, htmx 4.0.2) |
| `clients/typescript/`    | `@variant/client`, the TypeScript client (no runtime dependencies) |
| `examples/nextjs-shop/`  | Next.js 16 reference shop that uses the client and service      |

## Quick start

```sh
# 1. Run the service (creates variant.db and the first dashboard user)
cd server
VARIANT_ADMIN_EMAIL=admin@example.com VARIANT_ADMIN_PASSWORD=changeme123 cargo run

# 2. Seed demo data for the reference app (separate terminal)
cargo run -- seed-demo --api-key vk_demo_storefront_key

# 3. Run the reference shop (build the client first so its variant-types command is linked)
cd ../clients/typescript && npm install
cd ../../examples/nextjs-shop
npm install && cp .env.example .env.local
npm run types                     # regenerate lib/variant-types.ts from the dashboard
npm run dev                       # http://localhost:3000
npm run simulate -- 4000 7        # optional: 4000 simulated visitors over 7 days
```

Open the dashboard at <http://localhost:8080> and go to
**Acme Inc → Web → Storefront → Hero headline**.

### Docker

```sh
VARIANT_ADMIN_PASSWORD=changeme123 docker compose up -d
docker compose exec variant variant seed-demo --api-key vk_demo_storefront_key   # optional
```

Data lives in the `variant-data` volume (`/data/variant.db`). Back it up like
any SQLite file (`sqlite3 variant.db ".backup backup.db"`).

## Configuration

| Variable                 | Default                 | Meaning |
|--------------------------|-------------------------|---------|
| `VARIANT_DATABASE_URL`   | `sqlite://variant.db`   | SQLite database (created if missing, migrated on start) |
| `VARIANT_BIND`           | `0.0.0.0:8080`          | Listen address |
| `VARIANT_PUBLIC_URL`     | `http://localhost:8080` | Base URL shown in integration snippets |
| `VARIANT_ADMIN_EMAIL` / `VARIANT_ADMIN_PASSWORD` | – | Creates the first user when no users exist |
| `VARIANT_SECURE_COOKIES` | `false`                 | Set `true` behind HTTPS |
| `RUST_LOG`               | `info`                  | Log filter |

CLI: `variant serve` (default), `variant create-user --email … --password …`
(also resets a password), `variant seed-demo [--api-key …]`.

## How variants are resolved

For each variation, in order:

1. **Override**: if an override matches (`unitId = qa-anna` → `treatment`), that
   variant is served. The unit is *not* counted.
2. **Status**: `draft`/`paused` serve the control variant, and `completed`
   serves the winner. The unit is not counted.
3. **Targeting**: every condition must match the context attributes (`=`, `≠`,
   `in`, `not in`, `contains`, `starts with`, `>`, `≥`, `<`, `≤`, `is set`,
   `is not set`). Otherwise the unit gets control and is not counted.
4. **Sticky assignment**: a unit that was assigned before keeps its variant,
   even if weights change.
5. **Traffic allocation**: `sha256(salt:traffic:unitId)` decides whether the
   unit falls inside the traffic percentage.
6. **Bucketing**: `sha256(salt:variant:unitId)` picks a variant by weight.
   This is deterministic, so the same unit always lands in the same bucket.

Only units with `inExperiment: true` produce impressions, and conversions are
attributed only to variants a unit was assigned to while the variation was
running or paused.

## Payload schemas

Each variation can define a **payload schema**: the fields every variant's
payload has. Each field has a name, a type (`string`, `number`, `boolean`,
`color` or `json`), whether it is required, an optional default, and a
description. A `color` is a `#rrggbb` string, edited with a color picker.

- **Dashboard:** variants are edited as one table. Rows are variants; columns
  are Name, Weight and one column per payload field. Each column heading shows
  the field's name, type, whether it is required and its default; its ✎ icon
  opens a dialog to change them and × removes the field. The **+** after the
  last heading and the **+ Variant** button below the table open dialogs to
  add a field or a variant. A row saves when you leave a changed cell. Renaming a field
  moves its values; changing its type converts the values that can be
  converted. Cells that are missing a required value or have the wrong type are
  highlighted, and the experiment cannot start until every row is valid. Values
  that cannot be parsed are not saved.
- **Resolve:** payloads come back with every field in schema order, and
  defaults are filled in. A field that is required or has a default is always
  present.
- **Locked while running:** while the experiment runs, payloads and the schema
  are read-only, so results never mix two versions of a variant. Pause to edit.
- **Existing variations:** "Infer from current payloads" builds a schema from
  free-form payloads. A variation without a schema keeps free-form JSON, as
  before.

### Generated TypeScript types

```sh
npx variant-types --out src/variant-types.ts            # uses VARIANT_URL / VARIANT_API_KEY
npx variant-types --out src/variant-types.ts --check    # in CI: fail if out of date
```

This writes a `Variations` interface (variation keys → variant keys and payload
type) and `payloadSchemas`. Pass both to the client:

```ts
import { VariantClient } from "@variant/client";
import { payloadSchemas, type Variations } from "./variant-types";

const variant = new VariantClient<Variations>({ baseUrl, apiKey, schemas: payloadSchemas });

const hero = await variant.getVariant("hero-headline", { unitId }, {
  fallback: { variant: "control", payload: { headline: "Handmade ceramic mugs", sub: "…" } },
});
hero.payload.headline;  // string. Typos in variation keys, variant keys or fields fail to compile.
```

With a payload `fallback`, `payload` is always present and typed. Without
one, it is `T | null`. At runtime the client checks each payload against
`payloadSchemas`. If a payload no longer matches (the schema changed after the
types were generated), the client reports it through `onError` and serves the
fallback instead of a payload of the wrong shape.

## HTTP API

Authenticate with a service API key: `Authorization: Bearer vk_…` (or
`X-Variant-Key`, or `?apiKey=` for `navigator.sendBeacon`). Bodies are JSON;
`Content-Type` is not required. CORS is open, so browser apps can call the API
directly.

### `POST /api/v1/resolve`

```json
{
  "unitId": "user-123",
  "attributes": { "country": "SE", "device": "desktop" },
  "variations": ["hero-headline"],
  "trackImpressions": true
}
```

`variations` is optional (default: all of the service's variations).
`trackImpressions: false` resolves without recording the impression; send an
`impression` event when the variant is actually shown.

```json
{
  "unitId": "user-123",
  "assignments": {
    "hero-headline": {
      "variant": "treatment",
      "payload": { "headline": "Your morning coffee, upgraded" },
      "inExperiment": true,
      "reason": "bucketed"
    }
  },
  "warnings": []
}
```

`reason` is one of `override`, `not_running`, `completed`,
`targeting_mismatch`, `traffic_excluded`, `sticky`, `bucketed`, `no_variants`.
`warnings` reports unknown variation keys and attributes whose type does not
match the declared context parameter.

### `POST /api/v1/events`

```json
{
  "events": [
    { "type": "conversion", "unitId": "user-123", "goal": "purchase", "value": 49.0 },
    { "type": "conversion", "unitId": "user-123", "goal": "signup", "variations": ["hero-headline"] },
    { "type": "impression", "unitId": "user-123", "variation": "hero-headline" }
  ]
}
```

Up to 500 events per request. `timestamp` (ms since epoch, within the last 7
days) is optional. The response is
`{ "accepted": n, "recorded": n, "rejected": [{ "index": i, "error": "…" }] }`:
one conversion is *recorded* once for each variation the unit is in.

### `GET /api/v1/variations`

Lists the service's variations with their status, `payloadSchema` and variants
(payloads with defaults applied). `variant-types` reads this endpoint.

## TypeScript client

```ts
import { VariantClient, browserUnitId } from "@variant/client";

const variant = new VariantClient({ baseUrl: "http://localhost:8080", apiKey: process.env.VARIANT_API_KEY! });

// Pass generated types for typed keys and payloads: see "Payload schemas" above.
const hero = await variant.getVariant(
  "hero-headline",
  { unitId: user.id, attributes: { country: "SE" } },
  { fallback: "control" },
);

variant.track({ unitId: user.id, goal: "purchase", value: 49 });
await variant.flush(); // in serverless handlers, before returning
```

- `resolve()` and `getVariant()` never throw. On timeout (default 1.5 s) or
  error they return the fallback with `reason: "error"`, so your page still
  renders.
- `listVariations()` returns the service's variations and payload schemas.
- Events are batched (every 1 s or 50 events), retried once on network
  errors, and sent with `sendBeacon` when a browser tab is hidden or closed.
- `browserUnitId()` returns a stable anonymous id stored in `localStorage`.

## Statistics

Per variant the dashboard shows impressions, exposed units (distinct units
with an impression), conversions, converted units, conversion rate (converted
÷ exposed), uplift against control, and a two-sided two-proportion z-test
(significant at p < 0.05). It also shows value per unit when conversions carry
a value, a per-goal filter, and a cumulative conversion-rate chart. The page
refreshes every 10 seconds.

## Development

```sh
cd server && cargo test && cargo clippy --all-targets
cd clients/typescript && npm install && npm test
cd examples/nextjs-shop && npm run build
```

### Security notes

- API keys are shown once and stored as SHA-256 hashes; they can be revoked
  per key.
- Dashboard passwords use Argon2id. Sessions are HttpOnly cookies, and the
  dashboard refuses state-changing requests without htmx's `HX-Request`
  header, which acts as a CSRF guard.
- Every dashboard user can manage every organization. Per-organization roles
  are not implemented yet.
