# Variant landing page (Rust example)

A marketing page for Variant that **A/B tests itself**. It is built with axum,
maud, [htmx 4.0.2](../../server/assets/htmx-4.0.2.min.js) (the same build the
dashboard uses) and the [Rust client](../../clients/rust).

- **Pages:** besides the home page, a product tour with a page per capability
  (`/features/…`) and technical manuals for the Rust and TypeScript clients
  and the HTTP API (`/docs/…`), with a sidebar, breadcrumbs, "On this page"
  and previous/next links. The list of pages is in
  [`src/routes.rs`](src/routes.rs); the content is in `src/features.rs` and
  `src/docs.rs`.
- **Hero:** the headline, subline, button label and accent color come from the
  `landing-hero` variation. It has two variants: a feature-led `control` and an
  outcome-led `outcome`.
- **Experiment card:** tells each visitor which variant they got and why
  (bucketed, sticky, not running…). "Be someone else" gives them a new visitor
  id, so they can see bucketing at work.
- **Signup form:** submitting it over htmx records a `signup` conversion, which
  is the experiment's primary goal. The email itself is not stored.
- **Fallback:** if Variant is unreachable, visitors get the control payload
  compiled into the page.
- **Journeys:** each visit records every page view with the hero it saw, the code
  samples opened (`code_tab`, `lang` = `rust` or `ts`) and the signup outcome
  (`success`, or `error` with the code `invalid_email`). They are keyed by a
  per-visit session cookie, sent to Variant only as an HMAC, never the
  year-long unit id. `setup` declares every page as a route, and two funnels,
  *Signup* (`/` → signup) and *Docs to signup* (`/docs` → signup); split them
  by `landing-hero` on the service's Journeys page. "Be someone else" also
  starts a new journey session.

## Run it

```sh
# 1. A Variant server with the demo data (repository root)
cd server && cargo run -- seed-demo && cargo run

# 2. A personal access token: dashboard → Access tokens (scope: write; add launch to use --start)
export VARIANT_ACCESS_TOKEN=vpat_…

# 3. Create the service and the experiment, and write .env
cd examples/rust-landing
cargo run --bin setup              # acme/web/landing with landing-hero as a draft
cargo run --bin setup -- --start   # …and start it

# 4. The page
cargo run                          # http://localhost:3001
```

`setup` uses the [management API](../../README.md#rest-management-api), the
same operations an agent gets over MCP. It does these things:

- creates the `acme/web/landing` service (`VARIANT_TEAM` picks another team)
  and an API key for the page;
- declares the `device` context parameter;
- brings `landing-hero` to the definition in `src/bin/setup.rs`;
- declares the journey catalog (every page in `src/routes.rs`, `code_tab` and
  `signup`) and the two funnels (the token's user needs the maintainer role);
- writes `VARIANT_URL` and `VARIANT_API_KEY` to `.env`.

It is safe to run again: an unchanged definition is reported as unchanged, and
the key in `.env` is kept.

Until the experiment is started, every visitor sees the control and the card
says so. Start it with `--start` or the dashboard's Start button. Then press
"Be someone else" a few times to land in both variants, sign up, and watch the
result move in the dashboard.

| Variable | Default | |
|---|---|---|
| `VARIANT_URL` | `http://localhost:8080` | Variant server (from `.env`) |
| `VARIANT_API_KEY` | – | Service API key (from `.env`) |
| `LANDING_BIND` | `0.0.0.0:3001` | Where the page listens |
| `DASHBOARD_URL` | `VARIANT_URL` | Where the footer's dashboard link goes; set it when `VARIANT_URL` is the [edge](../../edge) |

To run it in Docker, build from the repository root:
`docker build -f examples/rust-landing/Dockerfile -t variant-landing .`
