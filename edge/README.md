# Variant edge (Cloudflare Workers + Durable Objects)

The three endpoints apps call, served from Cloudflare's network:

- `POST /api/v1/resolve`
- `POST /api/v1/events`
- `POST /api/v1/journeys`
- `GET /api/v1/variations`

They take the same requests and give the same answers as the server, so the
[TypeScript](../clients/typescript) and [Rust](../clients/rust) clients only
need a different base URL. The dashboard, management API, MCP server and
statistics stay on the Variant server.

```
 apps ──► Worker ──► Durable Object for the service (its own SQLite)
                         │  config, keys ▲          │ assignments and events,
                         │               │          ▼ delivered in batches
                         └──────── Variant server (dashboard, statistics)
```

## How it works

- **One Durable Object per service.** Each holds its sticky assignments and an
  outbox of events not yet delivered, in its own SQLite database. Requests for
  a service are handled one at a time, the same single-writer model the server
  has.
- **Same decisions as the server.** [`src/engine.ts`](src/engine.ts) is a port
  of `server/src/engine.rs`. Both are checked against
  [`test/fixtures/engine.json`](test/fixtures/engine.json): 336 cases whose
  expected values come from the Rust engine. They cover:
  - bucket hashes;
  - every targeting operator;
  - number formatting;
  - full decisions.

  A unit gets the same variant whichever of the two answers.
- **Configuration is cached.** A Durable Object uses a service's variations
  for `CONFIG_TTL_SECONDS` (10 by default), then fetches them from the server
  again:
  - up to a minute old, it answers right away and refreshes in the
    background;
  - older than that, it waits for the refresh.

  So a change in the dashboard (start, pause, weights) reaches apps within
  about 10 seconds. If the server is down, the last configuration keeps being
  used.
- **API keys** are looked up on the server by their SHA-256 hash and cached
  per Worker instance:
  - a valid key for 60 seconds, so a revoked key works for up to a minute;
  - an unknown key for 10 seconds.
- **Delivery.** Assignments and events go to the server about 2 seconds after
  they are recorded, in batches of up to 1000:
  - Every record has a sequence number, and the server remembers the last one
    it stored from each Durable Object. A batch sent again after a lost
    response is therefore recorded once.
  - While the server is unreachable, records wait in the outbox and delivery
    is retried with backoff, up to every 5 minutes.
- **Earlier assignments.** The first time a Durable Object serves a service,
  it imports the assignments the server already made. Visitors keep their
  variant when you move a running experiment to the edge, even if the weights
  have changed since. This happens in the background; a visitor who returns
  within the first moments gets the variant the hash gives them now.

- **Journeys.** `/api/v1/journeys` batches are checked for shape at the
  edge and delivered through their own outbox, with sequence numbers, like
  events. The edge adds what only it knows, and sends nothing else about the
  client:
  - the country, from `cf-ipcountry`;
  - for clients that send no session id, a session hash. It is computed from
    the client's address and user agent with the server's salt for the day.
    The salt is fetched once a day and kept in memory only. Neither the
    address nor the user agent leaves the edge.

  The service's sample rate is applied at the edge, so unsampled sessions
  cost nothing downstream. The server checks the batch against the catalog
  and the personal-data guard when it arrives. The edge's reply therefore
  never lists rejected or dropped values; the dashboard counts them.

### Limits

- **Pick one per service.** Send all of a service's app traffic either to the
  edge or to the server. The import runs once, so an assignment the server
  makes afterwards is not seen by the edge.
- **Location.** A Durable Object lives in one place, near where it was first
  used. The edge saves the round trip to your server, not the distance to
  that place.
- **Throughput.** One Durable Object handles one service's traffic. Cloudflare
  documents a soft limit of roughly a thousand requests a second per object.
  The clients batch events, so that is the resolve rate.
- **Numbers in targeting.** Rust and JSON parsing in JavaScript disagree in
  one case: a whole number written with a decimal point (`5.0`). It only
  matters when such a value is compared as text, for example in an override
  or a `contains`. Values like `"5"` and `5` work as on the server.

## Set up

**1. Enable the edge on the server.** Set a shared secret of at least 32
characters on the server and restart it:

```sh
export VARIANT_EDGE_SECRET=$(openssl rand -hex 32)
```

The server then exposes `/api/v1/edge/*`, which accepts only that secret.

**2. Deploy the Worker.**

```sh
cd edge
npm install
# Set ORIGIN_URL in wrangler.jsonc to your server's public https:// URL, then:
npx wrangler secret put EDGE_SECRET   # the same value
npm run deploy
```

**3. Point apps at the Worker's URL.** Use it in place of the server's URL,
for example `VARIANT_URL=https://variant-edge.<you>.workers.dev`. Keep using
the same API keys.

| Setting | Where | |
|---|---|---|
| `ORIGIN_URL` | `wrangler.jsonc` vars | The Variant server |
| `EDGE_SECRET` | `wrangler secret put` (`.dev.vars` locally) | Same as the server's `VARIANT_EDGE_SECRET` |
| `CONFIG_TTL_SECONDS` | `wrangler.jsonc` vars | How long configuration is used before fetching it again (default 10) |

## Develop

```sh
npm test       # type-check, then the engine fixture and the Durable Object logic on node:sqlite
npm run dev    # workerd locally, with real SQLite Durable Objects (needs .dev.vars, see .dev.vars.example)
npm run build  # the deployable bundle, in dist/
```

The Durable Object's logic is in [`src/store.ts`](src/store.ts). It reaches
storage and the server only through two small interfaces. In production those
are the object's SQLite and [`src/origin.ts`](src/origin.ts); in the tests
they are Node's built-in SQLite and a fake server.

After a deliberate change to the Rust engine, regenerate the fixture:

```sh
cd server && UPDATE_EDGE_FIXTURE=1 cargo test engine
```

Then make `src/engine.ts` pass `npm test` again.
