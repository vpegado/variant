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
| `server/`                | Rust service: HTTP API and dashboard (axum, SQLite, htmx 4.0.2); the dashboard is under `/dash` |
| `clients/typescript/`    | `@variant/client`, the TypeScript client (no runtime dependencies) |
| `clients/rust/`          | `variant-client`, the Rust client (async, Tokio + reqwest)     |
| `edge/`                  | The app-facing API on Cloudflare Workers, one SQLite Durable Object per service |
| `bench/`                 | Capacity benchmarks: a generator for large test databases (load scripts to follow) |
| `examples/nextjs-shop/`  | Next.js 16 reference shop that uses the client and service      |
| `examples/rust-landing/` | Variant's marketing page in Rust and htmx, A/B testing itself with the Rust client |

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

Open the dashboard at <http://localhost:8080/dash> and go to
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
| `VARIANT_EDGE_SECRET`    | –                       | Shared secret for the [Cloudflare edge](#cloudflare-edge), at least 32 characters; enables `/api/v1/edge/*` |
| `VARIANT_CF_ACCESS_TEAM` / `VARIANT_CF_ACCESS_AUD` | – | Sign dashboard users in with [Cloudflare Access](#signing-in-with-cloudflare-access): team name and the application's AUD tag |
| `VARIANT_CF_ACCESS_CREATE_USERS` | `false`         | Create a dashboard user the first time someone Access lets in arrives |
| `VARIANT_PASSWORD_LOGIN` | `true`                  | Allow email and password sign-in; `false` leaves only Cloudflare Access |
| `VARIANT_IMPRESSION_FLUSH_MS` | `100`            | Write impressions from resolve in batches at this interval; `0` writes them in each request. A crash loses at most this window; a normal shutdown writes them first |
| `RUST_LOG`               | `info`                  | Log filter |

CLI: `variant serve` (default), `variant create-user --email … --password …
[--admin]` (also resets a password; `--admin` makes an instance admin),
`variant seed-demo [--api-key …]`.

## Members and roles

Everyone works inside organizations and teams they are a member of, and sees
nothing else.

| Action | viewer | editor | maintainer | org admin | org owner |
|---|:-:|:-:|:-:|:-:|:-:|
| See services, variations and results | ✓ | ✓ | ✓ | ✓ | ✓ |
| Create and edit draft variations | | ✓ | ✓ | ✓ | ✓ |
| Start, pause, complete and reopen experiments; edit ones that have run | | | ✓ | ✓ | ✓ |
| Services, context parameters, API keys | | | ✓ | ✓ | ✓ |
| Teams, team members, organization members | | | | ✓ | ✓ |
| Owners, deleting the organization | | | | | ✓ |

- **Organization roles** are owner, admin and member. Owners and admins can
  do everything in every team of the organization. Members get access per
  team, and see only their own teams.
- **Team roles** are maintainer, editor and viewer.
- **Instance admins** run the server: they create organizations and have an
  owner's rights in all of them. The first user is one; `variant create-user
  --admin` makes more. Whoever creates an organization owns it.
- An organization always has an owner: the last one cannot be removed or
  demoted. Only owners make, change or remove owners.

**Adding people.** Owners and admins add members by email on the organization
or team page. Someone who already has a user gets the role at once. Anyone
else gets an invite, applied the first time they sign in with that email,
with a password or through Cloudflare Access. With password sign-in on, the
invite also has a link (shown once) where they choose a password. Invites
expire after 7 days and can be revoked. A user created without an invite (by
`create-user`, or by Cloudflare Access) has no memberships until someone adds
them.

Membership changes are in the audit log, shown on the organization page.
Upgrading keeps existing installations as they were: every existing user
becomes owner of every existing organization, and the first user becomes
instance admin.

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
  the field's name, whether it is required and its default; its ✎ icon opens
  a dialog to change them (and the type) and × removes the field. The **+** after the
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

### Agent skills

The package ships two [Agent Skills](https://agentskills.io) for coding
agents (Claude Code and others):

| Skill | Teaches the agent to |
|-------|----------------------|
| `skills/variant-ab-testing` | add Variant to an app: setup and generated types, stable unit ids, fallbacks, impressions, conversions and `flush()` |
| `skills/variant-experiments` | design, create, launch and read experiments with the [MCP tools](#agents-mcp-and-the-management-api): hypothesis and primary goal, drafts first, launching only on the user's go-ahead, honest reading of results |

Install them into a project by copying the folders to the agent's skills directory:

```sh
mkdir -p .claude/skills
cp -r node_modules/@variant/client/skills/* .claude/skills/
```

## Rust client

`clients/rust` is the `variant-client` crate. Payloads decode into your own
serde types, and anything that fails falls back to your control:

```rust
#[derive(serde::Deserialize)]
struct Hero { headline: String, sub: Option<String> }

let variant = VariantClient::new(std::env::var("VARIANT_URL")?, std::env::var("VARIANT_API_KEY")?)?;
let ctx = Context::new(&user.id).attr("country", "SE");
let hero = variant
    .get_variant("hero-headline", &ctx, Fallback::new("control", Hero { headline: "Handmade ceramic mugs".into(), sub: None }))
    .await;
variant.track(Conversion::new(&user.id, "purchase").value(49.0));
variant.flush().await; // before a short-lived process exits
```

It behaves like the TypeScript client:

- it never fails on the render path;
- it uses deferred impressions when a variant may not be shown;
- it sends events in batches from a background task, retrying once on network errors.

See [`clients/rust/README.md`](clients/rust/README.md). For a full app, see
[`examples/rust-landing`](examples/rust-landing): Variant's own marketing page
in axum and htmx, which A/B tests its hero and records signups as conversions.

## Agents, MCP and the management API

Agents and scripts can create organizations, teams, services and variations,
start and stop experiments, and read results. They do this as a dashboard
user, with a **personal access token** (`vpat_…`) created under **Access
tokens** in the dashboard. Service API keys (`vk_…`) can't change anything,
because they may end up in browsers.

A token can never do more than its user: it can do what both its scopes and
its user's [roles](#members-and-roles) allow, and it sees only what its user
sees. A refusal names the missing scope or role.

A token has scopes. `read` is always included:

| Scope    | Allows |
|----------|--------|
| `read`   | listing services, variations, results, activity, and generating types |
| `write`  | creating organizations, teams, services, context parameters, API keys and draft variations, and editing variations |
| `launch` | starting, pausing, completing and reopening experiments, which affects real users |

Leave `launch` off and an agent can prepare an experiment as a draft, while a
person presses Start. Every change made with a token is written to an audit
log. The dashboard shows it under **Agent activity** on the service and
variation pages, and on the Access tokens page. Variations created with a
token carry a "created by …" badge.

### MCP server

`/mcp` is an [MCP](https://modelcontextprotocol.io) server. It uses the
Streamable HTTP transport, keeps no sessions and answers in JSON.

```sh
claude mcp add --transport http variant http://localhost:8080/mcp \
  --header "Authorization: Bearer vpat_…"
```

To share it with a team, commit a `.mcp.json` and let each person set
`VARIANT_ACCESS_TOKEN` (see `examples/nextjs-shop/.mcp.json`):

```json
{
  "mcpServers": {
    "variant": {
      "type": "http",
      "url": "http://localhost:8080/mcp",
      "headers": { "Authorization": "Bearer ${VARIANT_ACCESS_TOKEN}" }
    }
  }
}
```

| Tool | What it does |
|------|--------------|
| `list_services`, `get_service` | the hierarchy, a service's context parameters, variations and API keys |
| `create_organization`, `create_team`, `create_service` | create the hierarchy; `create_service` also returns an API key for the app (shown once) |
| `add_context_parameter`, `create_api_key` | declare an attribute apps send, and make another app key |
| `get_variation` | fields, variants, targeting, status, and whether it can start |
| `upsert_variation` | create a variation as a draft, or bring it to a given state (described below) |
| `set_variation_status` | start, pause, complete with a winner, or reopen (`launch` scope) |
| `get_results` | per-variant rates, uplift and p-value against control, and a verdict with the sample size still needed |
| `generate_types` | the same TypeScript `variant-types` writes |
| `list_activity` | recent changes made with tokens |

`upsert_variation` is declarative and idempotent. Every argument besides the
service and key is optional, and anything left out keeps its value.
`fields`, `variants` and `targeting` replace the current lists. Problems come
back as tool errors that say how to fix them, for example: "“colour” is not a
field (fields: label, color)". It also enforces these rules:

- **While running:** payloads, fields and the set of variants are locked, as in
  the dashboard.
- **Collected data:** variants that have data are never removed.
- **Starting:** fails until every payload is valid.

### REST management API

The same operations live under `/api/v1/manage` and use the same token. The
OpenAPI spec is at `/api/v1/manage/openapi.json`. A service is addressed by its
id or by its URL-encoded path:

```sh
curl -X PUT http://localhost:8080/api/v1/manage/services/acme%2Fweb%2Fstorefront/variations/free-shipping \
  -H "Authorization: Bearer $VARIANT_ACCESS_TOKEN" \
  -d '{"primaryGoal":"purchase","fields":[{"key":"banner","type":"string"}],
       "variants":[{"key":"control"},{"key":"banner","payload":{"banner":"Free shipping over 500 kr"}}]}'
```

| Method and path | Scope |
|-----------------|-------|
| `GET /services`, `GET /services/{service}` | read |
| `POST /organizations`, `POST /teams`, `POST /services` | write |
| `POST /services/{service}/context-parameters`, `POST /services/{service}/api-keys` | write |
| `GET /services/{service}/types` (TypeScript), `GET /activity`, `GET /services/{service}/activity` | read |
| `GET`/`PUT /services/{service}/variations/{key}` | read / write |
| `POST /services/{service}/variations/{key}/status` | launch |
| `GET /services/{service}/variations/{key}/results?goal=` | read |

## Cloudflare edge

[`edge/`](edge) serves `resolve`, `events` and `variations` from Cloudflare
Workers, with one SQLite Durable Object per service. Apps point their client
at the Worker instead of the server and keep their API keys. The server stays
the source of truth for configuration and statistics:

- The edge fetches each service's configuration from the server and caches it
  for 10 seconds.
- On first use, it imports the assignments the server already made.
- It delivers what it records back to the server, exactly once.

The dashboard therefore works as before. Its engine is a TypeScript port of
the Rust engine, checked against a shared fixture so both put a visitor in the
same variant. See [`edge/README.md`](edge/README.md) for setup and limits.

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
cd clients/rust && cargo test && cargo clippy --all-targets
cd examples/rust-landing && cargo clippy --all-targets
cd edge && npm install && npm test
cd examples/nextjs-shop && npm run build
```

### Signing in with Cloudflare Access

The dashboard can let [Cloudflare Access](https://developers.cloudflare.com/cloudflare-one/applications/)
sign people in (Google, GitHub, one-time email codes, your identity provider)
instead of, or as well as, its own passwords.

1. In Cloudflare Zero Trust, add a self-hosted Access application for
   `variant.example.com/dash` with a policy saying who may in. Protect only
   `/dash`: apps, the edge and agents call `/api` and `/mcp` with their own
   keys and tokens.
2. Copy the application's **Application Audience (AUD) tag** and your team
   name (`<team>.cloudflareaccess.com`), and set `VARIANT_CF_ACCESS_TEAM` and
   `VARIANT_CF_ACCESS_AUD`.

Access adds a signed token to each request it lets through
(`Cf-Access-Jwt-Assertion`). Variant checks its signature against the team's
public keys, its audience, issuer and expiry, and signs in the dashboard user
with the token's email. Someone Access lets in without a Variant user sees who
they are signed in as and how to get an account, unless
`VARIANT_CF_ACCESS_CREATE_USERS=true`, which creates the user (without a
password). Signing out of the dashboard also signs out of Access.

With `VARIANT_PASSWORD_LOGIN=false` the password form is gone and existing
password sessions stop working, so Access is the only way in. Keep passwords
on if the server can also be reached without going through Cloudflare.

### Security notes

- API keys are shown once and stored as SHA-256 hashes; they can be revoked
  per key.
- Dashboard passwords use Argon2id. Sessions are HttpOnly cookies, and the
  dashboard refuses state-changing requests without htmx's `HX-Request`
  header, which acts as a CSRF guard.
- Access tokens for the management API and MCP are also stored as SHA-256
  hashes, belong to a user, carry scopes, and can be revoked. `/mcp` refuses
  browser requests from other origins.
- The edge authenticates to the server with `VARIANT_EDGE_SECRET`, which lets
  it read any service's configuration and record events for it. Keep it as
  secret as a database password. Without it set, the edge endpoints do not
  exist. The edge sends only SHA-256 hashes of API keys.
- Cloudflare Access tokens are verified, not trusted: a request that bypasses
  Cloudflare cannot forge one. Only RS256 tokens for the configured audience
  and team are accepted; the team's keys are cached for an hour and refetched
  early (at most every 30 seconds) for an unknown key id.
- Every dashboard route, management API operation and MCP tool checks the
  user's [role](#members-and-roles). The dashboard has one table of what each
  route needs, and refuses routes missing from it. Things a user cannot see
  are answered as not found, so their existence does not leak.
- Invite links are shown once and stored as SHA-256 hashes. An invite is
  applied to whoever signs in with its email, so it is only as safe as the
  sign-in: with Cloudflare Access, emails are verified; with passwords, users
  are made by admins or through the link.
