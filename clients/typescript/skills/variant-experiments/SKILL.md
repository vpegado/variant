---
name: variant-experiments
description: Design, create, launch and read A/B tests in Variant through its MCP tools (list_services, upsert_variation, set_variation_status, get_results…) or its REST management API. Use when the user asks to set up, plan, create, change, start, stop or evaluate an experiment, A/B test or variation in Variant, to create a Variant service, or to say which variant won.
---

# Running experiments in Variant

Variant is a self-hosted A/B testing service. Hierarchy: **organization →
team → service → variation**. A *variation* is one A/B test. It has:

- **variants:** the control (the current experience) and one or more treatments, each with a weight;
- **payload fields:** typed values the app renders, such as a headline or a color;
- **targeting:** conditions on context parameters the app sends;
- a **primary goal:** the conversion it should move.

This skill covers the experiment side: designing, creating, launching and
reading results. For the code side, see the `variant-ab-testing` skill:
rendering variants and tracking conversions with `@vpegado/variant-client`.

## Connect

The tools come from Variant's MCP server at `$VARIANT_URL/mcp`, which
authenticates with a personal access token (`vpat_…`). The user creates the
token under **Access tokens** in the dashboard, where it gets these scopes:

- `read`
- `write` (create and edit)
- `launch` (start, pause and complete experiments)

If no `variant` tools are available, ask the user to connect, for example:

```sh
claude mcp add --transport http variant "$VARIANT_URL/mcp" \
  --header "Authorization: Bearer $VARIANT_ACCESS_TOKEN"
```

`VARIANT_URL` is the server's base URL, the same one the app uses. If it isn't
set, ask the user for it; don't guess.

Without MCP, the same operations are in the REST API under `/api/v1/manage`
(OpenAPI spec at `/api/v1/manage/openapi.json`), with the same token as
`Authorization: Bearer …`.

## 1. Look before you create

Call `list_services` first, then `get_service` for the service you'll work in.

- Reuse the existing organization, team and service. Create new ones only
  when the user asks for them or none fits.
- Note the **context parameters** (such as `country` or `device`), and target
  only on those. If you need a new one, add it with `add_context_parameter`,
  and make sure the app sends it.
- Check that the variation key you plan to use is free, and don't duplicate
  an experiment that is already running.

## 2. Design the test with the user

Before creating anything, agree on these points. Propose sensible defaults
rather than asking about every detail.

- **Hypothesis**, which goes in `description`: what changes, for whom, and why
  it should move the goal. For example: "A benefit-led headline makes more
  visitors buy, because it answers 'why should I care'."
- **Primary goal**, which goes in `primaryGoal`. Use one conversion goal,
  spelled exactly as the app tracks it (`purchase`, `signup`). If the app
  doesn't track it yet, that is part of the work.
- **Variants:**
  - `control` is the current experience, unchanged.
  - Add one treatment, or two at most; every extra variant needs more traffic.
  - Make each treatment differ in one idea, so a result can be explained.
- **Payload fields:** put everything that differs between variants in fields
  (`headline`, `ctaColor`, `discountPercent`), so the app renders from the
  payload instead of branching on variant keys.
  - Field names are code identifiers (`buttonLabel`).
  - Use the right type: `string`, `number`, `boolean`, `color` (`#rrggbb`) or `json`.
  - Mark fields `required`, or give them a `default`.
  - Fill in each field's `description`; it shows in the dashboard and in the generated types.
- **Audience:** use `targeting` and `trafficPercent` only when there's a
  reason, such as a desktop-only change. The default is everyone.
- **Size:** at the expected traffic, the test should be able to detect the
  difference you care about. `get_results` reports the sample size a
  difference needs. Say up front roughly how long the test should run.

## 3. Create it as a draft

Call `upsert_variation` with the service, the key and the full design:

```json
{
  "service": "acme/web/storefront",
  "key": "hero-headline",
  "name": "Hero headline",
  "description": "A benefit-led headline makes more visitors buy.",
  "primaryGoal": "purchase",
  "fields": [
    { "key": "headline", "type": "string", "required": true, "description": "Main heading" },
    { "key": "sub", "type": "string", "description": "Line under the heading" }
  ],
  "variants": [
    { "key": "control", "control": true, "payload": { "headline": "Handmade ceramic mugs" } },
    { "key": "benefit-led", "payload": { "headline": "Your morning coffee, upgraded" } }
  ]
}
```

- A new variation is a **draft**: apps get the control and nothing is recorded.
- The tool is idempotent and declarative:
  - Send the same arguments again to retry safely.
  - Any argument you leave out keeps its current value.
  - `fields`, `variants` and `targeting` replace the current lists.
- Read the response:
  - `readyToStart` and `problems` say whether it can start (for example, a required value is missing).
  - `warnings` flag things like a targeting attribute that isn't a context parameter.
  - `next` is the suggested next step.
  - `dashboardUrl` is a link to give the user for review.
- Errors explain how to fix the input. Fix it and call again; don't work around the error.

## 4. Wire up the app

- Update the app's generated types with `generate_types`, and write the output
  to the app's types file (often `src/variant-types.ts`). If the app has the
  CLI, `npx variant-types --out …` gives the same result.
- Then follow the `variant-ab-testing` skill: show the variant, pass the
  control as the fallback, and track the primary goal.
- If the app has no API key for the service yet:
  - `create_service` returns one when it creates a service.
  - Otherwise use `create_api_key`.
  - Keys are shown once. Put the key in the app's secrets as `VARIANT_API_KEY`, never in code.

## 5. Launch only when the user says so

Starting exposes real users to the test, so starting, pausing and completing
need the `launch` scope.

- Call `set_variation_status` with `running` only after the user has explicitly
  approved the launch in this conversation, and only once the app code is
  deployed. Otherwise give them the `dashboardUrl` and let them press Start.
- If the token lacks `launch`, say so and point them to the dashboard. Don't ask
  for broader scopes on your own initiative.
- **While it runs:**
  - Payload fields, payloads and the set of variants are locked, so results never mix two versions.
  - Names, weights, details and targeting can still change.
  - To change content, ask before pausing (`paused`, which serves everyone the control), then edit and resume.
- Completing needs a `winner`, which is then served to everyone. Do this only
  when the user decides. After that, the app can drop the experiment code and
  ship the winner.

## 6. Read results honestly

Call `get_results`; it uses the primary goal unless you pass `goal`. Report
the `verdict` it returns in plain words, with the numbers:

- each variant's conversion rate;
- the uplift against control;
- the p-value;
- the units it has, against the sample size still needed.

Rules:

- **Not significant:** a non-significant difference is "no evidence yet", not
  "no effect" and not "the treatment is winning". Say how much more traffic is
  needed.
- **Planned size:** recommend deciding at the sample size planned up front.
  Stopping the moment p < 0.05 inflates false positives.
- **Several treatments:** with more than one treatment, a single p < 0.05 is
  weaker evidence. Mention it.
- **Data problems:** if a variant has no exposures, the app is probably not
  resolving the variation, or targeting excludes everyone. Check before
  drawing conclusions.

## Don'ts

- Don't create organizations, teams or services nobody asked for.
- Don't put secrets or personal data in payloads, descriptions or names.
- Don't remove variants that have collected data. Variant refuses this; set
  the weight to 0 instead, or let the user delete it in the dashboard.
- Don't start, pause or complete an experiment, or pick a winner, without the
  user's explicit go-ahead.

`list_activity` shows what agents and scripts changed, and the dashboard shows
the same history under **Agent activity**.
