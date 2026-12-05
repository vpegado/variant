# Capacity benchmarks

Tools for measuring how much traffic a Variant server handles and how its
database grows ([issue #8](https://github.com/vpegado/variant/issues/8)).

Everything in one command, from `bench/`:

```sh
cargo build --release --manifest-path ../server/Cargo.toml
cargo run --release -- run --label laptop
```

It generates the datasets (once; later runs reuse them), starts a release
server on a copy of each, runs every scenario and writes
`results/<label>-<time>.md` and `.json`, with the machine they ran on. A full
run takes about 8 minutes; `--quick` (2 s steps, 1 and 8 clients) checks
that everything works in about a minute.

The server and the load generator run on the same machine, so they compete
for its CPU. Treat the numbers as a floor, and compare runs on one machine.

## Data generator

`variant-bench generate` creates a new database filled with data shaped like
real traffic:

- organization `bench`, team `load`;
- `--services` services, each with an API key and the context parameters
  `country` and `plan`;
- `--variations` running experiments per service, each with `--variants`
  variants, control included;
- per experiment, `--events` events spread over `--days` days. Impressions
  come from the experiment's exposed units, about three per unit, and each
  exposed unit has a sticky assignment. Conversions are `purchase` (with a
  value) and `signup`. Treatments convert a little better than control, so
  results look real.

It uses the server's own migrations, so the database is exactly what
`variant serve` makes. The same `--seed` gives the same data.

```sh
cd bench
cargo build --release
./target/release/variant-bench generate --db data/1m.db --events 1M --variations 1
```

| Option | Default | Meaning |
|---|---|---|
| `--db` | – | Database file to create; refuses to replace one without `--force` |
| `--services` | 1 | Services |
| `--variations` | 10 | Running experiments per service |
| `--variants` | 3 | Variants per experiment, control included |
| `--events` | 100k | Events per experiment: `10k`, `1M`, `50M`… |
| `--units` | 100k | Distinct units per service; an experiment exposes up to this many |
| `--conversion-rate` | 0.08 | Share of exposed units that convert |
| `--days` | 30 | Days the events span, ending now |
| `--seed` | 1 | Random seed |

Next to the database it writes `<db>.manifest.json`, which the load scripts
read:

- each service's id, path and API key, and its experiments' ids, keys and
  sizes;
- the dashboard login (`bench@example.com` and a generated password);
- `returningUnitsPerService`: units `u<service>-0` up to that number are in
  every experiment of their service, so use them as returning units. Any
  other unit id is a new unit;
- totals: events, assignments, bytes on disk, and how long generating took.

The API keys and password only open the generated database. `data/` is git-ignored.

To look at the data, serve it on a spare port:

```sh
VARIANT_DATABASE_URL=sqlite://$PWD/data/1m.db VARIANT_BIND=127.0.0.1:8181 \
  ../server/target/release/variant
```

## Load scenarios

`variant-bench load` runs scenarios against a server that is already running
on a generated database:

```sh
./target/release/variant-bench load --manifest data/1m.db.manifest.json \
  --url http://127.0.0.1:8181 --scenario mix,events-50 --concurrency 1,4,16,64
```

| Scenario | Requests |
|---|---|
| `resolve-all-returning` | resolve every variation for a returning unit (sticky assignments) |
| `resolve-all-new` | resolve every variation for a new unit (writes assignments) |
| `resolve-one-returning` | resolve one variation for a returning unit |
| `resolve-one-new` | resolve one variation for a new unit |
| `events-1`, `events-50`, `events-500` | `POST /events` with that many events: impressions and conversions of returning units |
| `mix` | 1 resolve of every variation (80% returning units) to 0.3 event batches of 5 |

Resolves record impressions, as apps do by default. Each step runs a number
of clients for `--duration` seconds after a warm-up; every client sends its
next request as soon as the previous one answers. Throughput grows with the
clients until the server saturates; after that only latency grows. The table
marks each scenario's peak. `--out` also writes the results as JSON.

`run` uses three datasets: one service with 10 experiments for every
scenario, and with 2 and 50 experiments for the mix.

## Dashboard as data grows

`variant-bench dashboard` measures what happens to the dashboard, and to the
app API next to it, as an experiment collects data:

```sh
./target/release/variant-bench dashboard --label laptop
```

For each size in `--sizes` (default `10k,1M,10M,50M` events per experiment)
it generates a service with one experiment, about three impressions per unit,
starts a release server on a copy and signs in as the dashboard user. Then:

- **Page and refresh time:** the variation page, its results refresh (what an
  open page requests every 10 s), and the refresh with one goal chosen,
  `--runs` times each.
- **The app API next to the dashboard:** `resolve-all-returning` and
  `events-1` with `--clients` clients for `--duration` seconds, first with the
  dashboard idle and then while a viewer refreshes every 10 s (back to back
  when a refresh takes longer). Both share the SQLite file.
- **Size:** bytes per million events and per million assignments, tables and
  indexes, from SQLite's `dbstat`.

The 50M dataset takes about 5.4 GB, plus as much again for the copy.
Results go to `results/<label>-dashboard-<time>.md` and `.json`.

### How long generating takes

On a laptop (NVMe SSD, release build), one experiment:

| Events | Time | Of which indexes | Size on disk |
|---|---|---|---|
| 10k | 0.1 s | – | 3 MB |
| 1M | 2.2 s | 1.2 s | 85 MB |
| 10M | 26 s | 17 s | 877 MB |

Rows are bulk-inserted with the event indexes dropped, then the indexes are
rebuilt. About 88 MB per million events, indexes included.

## User journeys as data grows

`variant-bench journeys` measures [user journeys](../README.md#user-journeys)
([issue #9](https://github.com/vpegado/variant/issues/9)):

```sh
./target/release/variant-bench journeys --label laptop
```

For each size in `--sizes` (default `10k,100k,1M` sessions) it generates a
service with one running experiment and a journey catalog. It then fills that
many sessions over the last 28 days, shaped like a shop: the home page, the
about page, products, buy clicks, the cart, checkout, purchases and some
payment errors, about 4.5 events each. Every session is exposed to a variant,
and a 3-step funnel (home → buy click → purchase) is defined. The daily
rollups are made as the server's hourly job makes them, and timed. Then, on
a release server on a copy:

- **Dashboard:** the journeys overview, the funnel, the funnel split by
  variant, and the paths 3 steps on from the home page, all over 30 days,
  `--runs` times each.
- **Ingest:** `POST /api/v1/journeys` with each of `--clients` (default
  `1,8,32`) for `--duration` seconds. Every request is a new visit with
  5 events, so it also creates a session and a page.
- **Size:** the journey tables and their indexes, per million events.

Results go to `results/<label>-journeys-<time>.md` and `.json`.
