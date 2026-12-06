---
name: variant-ab-testing
description: Add A/B tests and user journeys to an app with Variant, a self-hosted A/B testing service, using the @vpegado/variant-client TypeScript library. Use when the user asks to A/B test, experiment with or split-test a feature, copy, layout or price; to show a variant from Variant; to report a conversion or goal; to track user journeys, funnels, navigation, interactions or errors anonymously; to generate or update variant-types; or when the code imports @vpegado/variant-client.
---

# A/B testing with Variant

Variant decides which variant a user sees, records the **impression**, and
compares **conversions** per variant in its dashboard. The app does three
things: identify the unit, ask for its variant, and report conversions.

Experiments (called *variations*) are created and started **in Variant**, not
in code: in the dashboard, or by an agent through Variant's MCP tools (see the
`variant-experiments` skill). Each variation has a key (e.g. `hero-headline`),
variants (e.g. `control`, `treatment`), and a typed **payload** per variant: the
values the app renders (headline text, a color, a number…). Prefer rendering
from the payload over branching on the variant key, so new variants can be
added in the dashboard without a deploy.

## 1. Set up

```sh
npm install @vpegado/variant-client
```

Configuration comes from the environment. Never hard-code the key:

| Variable          | Meaning |
|-------------------|---------|
| `VARIANT_URL`     | Base URL of the Variant server, e.g. `http://localhost:8080` |
| `VARIANT_API_KEY` | A service API key (`vk_…`), created on the service page in the dashboard |

Generate types from the dashboard, and commit the generated file:

```sh
npx variant-types --out src/variant-types.ts          # reads VARIANT_URL / VARIANT_API_KEY
npx variant-types --out src/variant-types.ts --check  # in CI: fails if out of date
```

Add it as a script (`"types": "variant-types --out src/variant-types.ts"`) and
rerun it whenever a variation, variant or payload field changes in the
dashboard. Without a key, `variant-types` prints usage and exits. Ask the user
for the URL and key rather than guessing. When Variant's MCP tools are
connected, `generate_types` returns the same file without needing the key.

Create **one client per process** and share it:

```ts
// src/variant.ts
import { VariantClient, type Fallback } from "@vpegado/variant-client";
import { payloadSchemas, type Variations } from "./variant-types";

export const variant = new VariantClient<Variations>({
  baseUrl: process.env.VARIANT_URL!,
  apiKey: process.env.VARIANT_API_KEY!,
  schemas: payloadSchemas, // payloads that drifted from the generated schema fall back safely
  timeoutMs: 800,          // default 1500; keep it short on the render path
});

/** What users see when Variant is unreachable: the control experience. */
export const FALLBACK: { [K in keyof Variations]: Fallback<Variations[K]> } = {
  "hero-headline": { variant: "control", payload: { headline: "Handmade ceramic mugs", sub: "…" } },
};
```

In dev servers with hot reload (Next.js and similar), keep the client on
`globalThis` so reloads do not create a new client each time.

## 2. Identify the unit

Every call takes a `unitId`: the stable id of whoever is being tested. The
same unit always gets the same variant.

- **Logged-in users:** the user id.
- **Anonymous visitors:** a random id in a long-lived cookie, set once (e.g.
  in middleware) and reused on every request. In the browser,
  `browserUnitId()` returns one stored in `localStorage`.
- Use the **same id** for `getVariant` and `track`. A conversion under a
  different id is not attributed to the experiment.
- Never use something that changes per request (a request id, a timestamp).

Targeting **attributes** (`country`, `device`, `plan`…) go in `attributes`.
Use the context parameters declared on the service in the dashboard, with the
declared types. Unknown attributes or wrong types come back as warnings
(reported through `onError`).

## 3. Show a variant

```ts
const hero = await variant.getVariant(
  "hero-headline",
  { unitId, attributes: { country: "SE", device: "mobile" } },
  { fallback: FALLBACK["hero-headline"] },
);
render(<Hero headline={hero.payload.headline} sub={hero.payload.sub} />);
```

- **Always pass a `fallback`** with the control's variant and payload.
  `getVariant` and `resolve` never throw: on timeout, network error, an unknown
  key or a payload that no longer matches the schema, they return the fallback
  with `reason: "error"`, so the page still renders.
- With generated types, variation keys, variant keys and payload fields are
  type-checked. A typo is a compile error, not a silent control.
- Several variations on one page: call `variant.resolve(ctx, { variations: [...] })`
  once instead of several `getVariant` calls, then read `result.assignments[key]`
  and fall back per key when an entry is missing.
- **Resolve where it renders.** Server-side rendering is best: the API key stays
  on the server and there is no flicker. In a client component, resolve on the
  server and pass the payload down as props.
- **Impressions:** by default resolving records an impression, which means "this
  unit saw this variant". If you resolve ahead of time and the variant may not
  be shown (prefetching, a below-the-fold component, a modal that may never
  open), pass `trackImpressions: false` and call
  `variant.trackImpression(unitId, "hero-headline")` when it is actually shown.
- `inExperiment: false` is normal: the variation is a draft, paused or
  completed, the unit did not match the targeting, it fell outside the traffic
  percentage, or an override applied. Render the returned payload anyway.

## 4. Report conversions

```ts
variant.track({ unitId, goal: "purchase", value: order.total });
await variant.flush(); // serverless handlers and server actions: before returning
```

- `goal` is a free-form name (`purchase`, `signup`, `add_to_cart`). Use the
  same spelling everywhere, because the dashboard filters by goal. Ask the user
  which goal an experiment is meant to move if it isn't clear.
- `value` is optional (revenue, quantity). The dashboard then shows value per unit.
- A conversion is attributed to **every** variation the unit was assigned to.
  Pass `variations: ["hero-headline"]` to limit it.
- Events are batched (every 1 s or 50 events). In long-running servers that is
  enough. In serverless functions, edge handlers, server actions and CLI scripts,
  `await variant.flush()` before returning, or the events are lost. Call
  `await variant.close()` on shutdown. In browsers, queued events are sent with
  `sendBeacon` when the tab is hidden or closed.
- Track **after** the action succeeded (order placed, signup stored), on the
  server when possible.

## 5. User journeys (optional)

Journeys record what people do on the way to a conversion: screens reached,
interactions, and outcomes that succeed or fail. They are for **aggregate**
funnels and must never carry anything about a person.

1. **Declare the catalog first**, with the `declare_journey_events` MCP tool
   (if connected) or by asking the user: route **templates** (`/products/:id`),
   interaction names (`add_to_cart`) and outcomes (`checkout`) with their error
   codes (`card_declined`). Properties are enums, booleans or bucketed numbers.
   Then rerun `variant-types` and pass `Journeys` to the client:
   `new VariantClient<Variations, Journeys>(…)`.
2. **Record events.** In browsers: `const journey = variant.journey()` once per
   page, `journey.autoNavigate({ routes })` in single-page apps. On servers: one
   journey per request, with the app's own **per-visit** session id as
   `sessionKey` and `journeyContext({ url, referrer, userAgent, acceptLanguage })`
   as context, passed to `resolve`/`getVariant` as `journey`, then
   `await variant.flush()` (or `after(() => variant.flush())` in Next.js pages).

```ts
journey.navigate("/checkout");                        // a template, not location.href
journey.interact("add_to_cart", { position: "hero" });
journey.outcome("checkout", "error", { code: "card_declined" });
journey.outcome("checkout", "success");
```

Rules, which the server also enforces:

- **Never** send ids, emails, names, search terms, free text, error messages or
  stack traces: not in names, routes or properties. Map errors to a declared
  code.
- Navigate with templates; never pass `location.href` or a query string.
- `sessionKey` is a per-visit session id, **never** a user id or unit id: that
  would link visits.
- Don't add cookies or storage for journeys: the client needs none.
- Turn on `utmTermAndContent` or send `context.attributes` only when the user
  asks; a maintainer must also allow them in the service's journey settings.

To read journeys, define a funnel with the `upsert_funnel` MCP tool (steps are
catalog entries) and read it with `get_funnel_results`. To see how an
experiment changes behavior, split it with `by: "variation:<key>"`. To see
what people do after (or before) a step, use `get_journey_paths`. Counts
below the service's minimum group size come back `null`: report them as
hidden, never estimate them. If the service samples sessions, say that the
numbers are from a sample. For the experiment's verdict, use `get_results`.

## Browser-only apps

The API is CORS-open, so a single-page app can use the client directly, but the
API key is then public: anyone can read the service's variations and send
events with it. Prefer resolving on a backend. If the user chooses the browser,
use a key created only for that app, and `browserUnitId()` for anonymous
users.

## Other languages (HTTP API)

**Rust:** use the `variant-client` crate (`clients/rust` in the Variant
repository). Its rules match the TypeScript ones:

- `get_variant` takes a `Fallback` and decodes the payload into your serde type.
- Use `get_variant_deferred` with `track_impression` when a variant may not be shown.
- `track` queues events; call `flush().await` before a short-lived process ends.

For any other language, authenticate with `Authorization: Bearer $VARIANT_API_KEY`.

- `POST /api/v1/resolve` with
  `{"unitId":"u1","attributes":{"country":"SE"},"variations":["hero-headline"],"trackImpressions":true}`
  returns `{"assignments":{"hero-headline":{"variant":"treatment","payload":{…},"inExperiment":true,"reason":"bucketed"}},"warnings":[]}`.
- `POST /api/v1/events` with
  `{"events":[{"type":"conversion","unitId":"u1","goal":"purchase","value":49}]}` or
  `{"type":"impression","unitId":"u1","variation":"hero-headline"}`, up to 500
  per request.
- `GET /api/v1/variations` lists variations, their status, payload schema and
  variants.

Apply the same rules: a short timeout, the control as fallback, and the same
unit id for resolve and events.

## Checklist

- [ ] The key and URL come from `VARIANT_API_KEY` / `VARIANT_URL`, and `.env.example` documents them.
- [ ] `variant-types` has been run, and the generated file is committed and passed to the client (`<Variations>`, `schemas`).
- [ ] One shared client instance.
- [ ] The unit id is stable, and the same for resolving and tracking.
- [ ] Every `getVariant` has a `fallback` equal to the control experience.
- [ ] Rendering reads the payload, not hard-coded per-variant branches, where possible.
- [ ] An impression is recorded only when the variant is actually shown.
- [ ] Conversions are tracked after success, with `await variant.flush()` in serverless code.
- [ ] Journeys (if used): every name is declared in the catalog, routes are templates, and nothing sent identifies a person.
- [ ] If the code needs a payload field or variant that does not exist yet, add it with the `upsert_variation` MCP tool (if connected) or ask the user to add it in the dashboard. A running variation must be paused first, with the user's OK. Then regenerate the types.
