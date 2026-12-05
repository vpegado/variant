// The Durable Object's logic on node:sqlite, against a fake Variant server.

import { test } from "node:test";
import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import { createHash } from "node:crypto";
import type { VariationConfig } from "../src/engine.ts";
import {
  ServiceStore,
  type AssignmentPage,
  type ClientInfo,
  type JourneyRecord,
  type Origin,
  type OutboxRecord,
  type ServiceConfig,
  type Sql,
  type SqlValue,
} from "../src/store.ts";

const SERVICE = 7;

function hero(overrides: Partial<VariationConfig> = {}): VariationConfig {
  return {
    id: 1,
    key: "hero",
    status: "running",
    trafficPercent: 100,
    targeting: [],
    salt: "hero-salt",
    winnerVariantId: null,
    variants: [
      { id: 10, key: "control", weight: 1, isControl: true, payload: { headline: "A" } },
      { id: 11, key: "bold", weight: 1, isControl: false, payload: { headline: "B" } },
    ],
    overrides: [],
    payloadSchema: [],
    ...overrides,
  };
}

function cta(): VariationConfig {
  return {
    ...hero(),
    id: 2,
    key: "cta",
    salt: "cta-salt",
    variants: [
      { id: 20, key: "blue", weight: 1, isControl: true, payload: { color: "#00f" } },
      { id: 21, key: "green", weight: 1, isControl: false, payload: { color: "#0f0" } },
    ],
  };
}

/** Records what it receives; ingest dedupes by seq the way the server does. */
class FakeOrigin implements Origin {
  configValue: ServiceConfig = {
    serviceId: SERVICE,
    variations: [hero(), cta()],
    contextParams: [{ key: "age", kind: "number" }],
  };
  configCalls = 0;
  down = false;
  /** Record the batch, then fail as if the response was lost. */
  loseNextResponse = false;
  received: OutboxRecord[] = [];
  lastSeq = new Map<string, number>();
  serverAssignments: AssignmentPage["assignments"] = [];
  saltDays: number[] = [];
  journeys: JourneyRecord[] = [];
  journeySources = new Set<string>();

  async config(serviceId: number): Promise<ServiceConfig> {
    assert.equal(serviceId, SERVICE);
    this.configCalls++;
    if (this.down) throw new Error("connection refused");
    return structuredClone(this.configValue);
  }

  async assignments(_serviceId: number, after: number, limit: number): Promise<AssignmentPage> {
    if (this.down) throw new Error("connection refused");
    const page = this.serverAssignments.slice(after, after + limit);
    return { assignments: page, next: after + limit < this.serverAssignments.length ? after + limit : null };
  }

  async ingest(_serviceId: number, source: string, records: OutboxRecord[]): Promise<{ ackedSeq: number }> {
    if (this.down) throw new Error("connection refused");
    const last = this.lastSeq.get(source) ?? 0;
    let acked = last;
    for (const r of records) {
      if (r.seq > last) this.received.push(r);
      acked = Math.max(acked, r.seq);
    }
    this.lastSeq.set(source, acked);
    if (this.loseNextResponse) {
      this.loseNextResponse = false;
      throw new Error("timed out");
    }
    return { ackedSeq: acked };
  }

  async journeySalt(day: number): Promise<string | null> {
    if (this.down) throw new Error("connection refused");
    this.saltDays.push(day);
    return `salt-of-day-${day}`;
  }

  async ingestJourneys(_serviceId: number, source: string, records: JourneyRecord[]): Promise<{ ackedSeq: number }> {
    if (this.down) throw new Error("connection refused");
    this.journeySources.add(source);
    const last = this.lastSeq.get(source) ?? 0;
    let acked = last;
    for (const r of records) {
      if (r.seq > last) this.journeys.push(r);
      acked = Math.max(acked, r.seq);
    }
    this.lastSeq.set(source, acked);
    if (this.loseNextResponse) {
      this.loseNextResponse = false;
      throw new Error("timed out");
    }
    return { ackedSeq: acked };
  }
}

function nodeSql(db: DatabaseSync): Sql {
  return {
    all: <T extends object>(query: string, ...bindings: SqlValue[]) => db.prepare(query).all(...bindings) as T[],
    run: (query: string, ...bindings: SqlValue[]) => {
      db.prepare(query).run(...bindings);
    },
  };
}

function setup(opts: { db?: DatabaseSync; origin?: FakeOrigin } = {}) {
  const db = opts.db ?? new DatabaseSync(":memory:");
  const origin = opts.origin ?? new FakeOrigin();
  const clock = { now: 1_800_000_000_000 };
  const alarms: number[] = [];
  const logs: string[] = [];
  const store = new ServiceStore(nodeSql(db), origin, {
    now: () => clock.now,
    configTtlMs: 10_000,
    configMaxStaleMs: 60_000,
    scheduleAlarm: (at) => {
      alarms.push(at);
    },
    log: (m) => logs.push(m),
  });
  return { db, origin, clock, alarms, logs, store };
}

const resolve = (store: ServiceStore, body: unknown) => store.resolve(SERVICE, JSON.stringify(body));
const events = (store: ServiceStore, list: unknown[]) => store.events(SERVICE, JSON.stringify({ events: list }));

test("resolves, sticks, and records assignments and impressions", async () => {
  const { store } = setup();
  const first = await resolve(store, { unitId: "u1", attributes: { age: "40" }, variations: ["hero", "nope"] });
  assert.equal(first.status, 200);
  const body = first.body as any;
  assert.equal(body.unitId, "u1");
  assert.equal(body.assignments.hero.reason, "bucketed");
  assert.equal(body.assignments.hero.inExperiment, true);
  assert.deepEqual(body.warnings, ['unknown variation "nope"', 'attribute "age" should be a number']);
  assert.equal(store.pending(), 2, "an assignment and an impression");

  const again = (await resolve(store, { unitId: "u1" })).body as any;
  assert.deepEqual(Object.keys(again.assignments), ["cta", "hero"], "sorted like the server's BTreeMap");
  assert.equal(again.assignments.hero.reason, "sticky");
  assert.equal(again.assignments.hero.variant, body.assignments.hero.variant);
  assert.equal(again.assignments.cta.reason, "bucketed");

  await resolve(store, { unitId: "u2", trackImpressions: false });
  assert.equal(store.pending(), 2 + 3 + 2, "u2: two assignments, no impressions");
});

test("rejects bad resolve requests like the server", async () => {
  const { store, origin } = setup();
  const broken = await store.resolve(SERVICE, "{");
  assert.equal(broken.status, 400);
  assert.match((broken.body as any).error, /^invalid JSON body: /);
  assert.deepEqual((await resolve(store, {})).body, { error: "invalid JSON body: missing field `unitId`" });
  assert.deepEqual((await resolve(store, { unitId: " " })).body, { error: "unitId is required" });
  assert.equal((await resolve(store, { unitId: "é".repeat(129) })).status, 400, "256 bytes, not characters");
  assert.equal((await resolve(store, { unitId: "u", variations: "hero" })).status, 400);
  assert.equal(origin.configCalls, 0, "validated before any work");
});

test("events are attributed to the unit's assignments", async () => {
  const { store, clock } = setup();
  await resolve(store, { unitId: "buyer", trackImpressions: false });
  const before = store.pending();
  const reply = await events(store, [
    { type: "impression", unitId: "buyer", variation: "hero" },
    { type: "conversion", unitId: "buyer", goal: " purchase ", value: 49, timestamp: clock.now - 1000 },
    { type: "conversion", unitId: "buyer", goal: "signup", variations: ["cta"] },
    { type: "impression", unitId: "stranger", variation: "hero" },
    { type: "click", unitId: "buyer" },
    { type: "conversion", unitId: "buyer", goal: "" },
    { type: "conversion", unitId: "", goal: "x" },
    "nonsense",
  ]);
  assert.deepEqual(reply.body, {
    accepted: 3,
    recorded: 1 + 2 + 1,
    rejected: [
      { index: 3, error: 'unit is not in an active experiment for "hero"; resolve it first' },
      { index: 4, error: "unknown variant `click`, expected `impression` or `conversion`" },
      { index: 5, error: "goal is required (max 100 characters)" },
      { index: 6, error: "unitId is required" },
      { index: 7, error: "an event must be an object with a type" },
    ],
  });
  assert.equal(store.pending(), before + 4);

  const tooMany = await events(store, Array.from({ length: 501 }, () => ({})));
  assert.deepEqual(tooMany, { status: 400, body: { error: "at most 500 events per request" } });
});

test("paused experiments count conversions but not impressions", async () => {
  const { store, origin, clock } = setup();
  await resolve(store, { unitId: "u", trackImpressions: false });
  origin.configValue.variations[0] = hero({ status: "paused" });
  clock.now += 61_000; // past max staleness: the next request waits for the new configuration
  const reply = await events(store, [
    { type: "impression", unitId: "u", variation: "hero" },
    { type: "conversion", unitId: "u", goal: "g" },
  ]);
  assert.equal((reply.body as any).accepted, 1);
  assert.equal((reply.body as any).recorded, 2, "hero (paused) and cta (running)");
});

test("delivers recorded rows exactly once, through failures and lost responses", async () => {
  const { store, origin, alarms, clock } = setup();
  await resolve(store, { unitId: "u1" });
  await events(store, [{ type: "conversion", unitId: "u1", goal: "purchase", value: 10 }]);
  assert.ok(alarms.length > 0, "delivery is scheduled");
  const pending = store.pending();

  origin.down = true;
  await store.alarm();
  assert.equal(store.pending(), pending, "kept while the server is down");
  assert.ok(alarms.at(-1)! > clock.now, "retried later");

  origin.down = false;
  origin.loseNextResponse = true;
  await store.alarm();
  assert.equal(store.pending(), pending, "not acknowledged, so kept");
  await store.alarm();
  assert.equal(store.pending(), 0);
  assert.equal(origin.received.length, pending, "the resent batch was not counted twice");
  const conversion = origin.received.find((r) => r.kind === "conversion")!;
  assert.equal(conversion.goal, "purchase");
  assert.equal(conversion.value, 10);

  // Sequence numbers continue after delivered rows are deleted.
  await resolve(store, { unitId: "u2" });
  await store.alarm();
  const seqs = origin.received.map((r) => r.seq);
  assert.deepEqual(seqs, [...new Set(seqs)].sort((a, b) => a - b));
  assert.equal(origin.received.length, pending + 4);
});

test("imports the server's earlier assignments, which then stick", async () => {
  const origin = new FakeOrigin();
  // Find a unit the hash would put in "control", and say the server had it in "bold".
  const probe = setup();
  let unit = "";
  for (let i = 0; ; i++) {
    const r = (await resolve(probe.store, { unitId: `p${i}`, variations: ["hero"] })).body as any;
    if (r.assignments.hero.variant === "control") {
      unit = `p${i}`;
      break;
    }
  }
  origin.serverAssignments = [
    ...Array.from({ length: 1500 }, (_, i) => ({ variationId: 2, unitId: `old${i}`, variantId: 21 })),
    { variationId: 1, unitId: unit, variantId: 11 },
  ];
  const { store, alarms, clock } = setup({ origin });
  await resolve(store, { unitId: "someone-else" });
  assert.equal(alarms[0], clock.now, "the import starts right away");
  await store.alarm();
  await store.alarm();
  const r = (await resolve(store, { unitId: unit, variations: ["hero"] })).body as any;
  assert.deepEqual([r.assignments.hero.variant, r.assignments.hero.reason], ["bold", "sticky"]);
  await store.alarm(); // nothing left to import: no further pages are requested
});

test("configuration: cached, refreshed, and kept when the server is down", async () => {
  const { store, origin, clock } = setup();
  await resolve(store, { unitId: "a" });
  await resolve(store, { unitId: "b" });
  assert.equal(origin.configCalls, 1, "fresh for 10 s");

  origin.configValue.variations[0] = hero({ status: "completed", winnerVariantId: 11 });
  clock.now += 15_000;
  const stale = (await resolve(store, { unitId: "c", variations: ["hero"] })).body as any;
  assert.equal(stale.assignments.hero.reason, "bucketed", "stale-while-revalidate");
  await new Promise((r) => setImmediate(r));
  const fresh = (await resolve(store, { unitId: "c", variations: ["hero"] })).body as any;
  assert.deepEqual([fresh.assignments.hero.variant, fresh.assignments.hero.reason], ["bold", "completed"]);

  origin.down = true;
  clock.now += 3_600_000;
  const old = await resolve(store, { unitId: "d", variations: ["hero"] });
  assert.equal(old.status, 200, "an hour-old configuration beats none");
});

test("a new object answers 503 until it has a configuration", async () => {
  const origin = new FakeOrigin();
  origin.down = true;
  const { store } = setup({ origin });
  const reply = await resolve(store, { unitId: "u" });
  assert.equal(reply.status, 503);
  origin.down = false;
  assert.equal((await resolve(store, { unitId: "u" })).status, 200);
});

test("state survives a restart of the object", async () => {
  const db = new DatabaseSync(":memory:");
  const origin = new FakeOrigin();
  const first = setup({ db, origin });
  const a = ((await resolve(first.store, { unitId: "u" })).body as any).assignments.hero.variant;
  origin.down = true;
  // A new instance on the same storage: stored configuration, assignments and outbox.
  const second = setup({ db, origin });
  const again = (await resolve(second.store, { unitId: "u" })).body as any;
  assert.deepEqual([again.assignments.hero.variant, again.assignments.hero.reason], [a, "sticky"]);
  assert.equal(second.store.pending(), first.store.pending());
});

test("refuses to serve a second service", async () => {
  const { store } = setup();
  await resolve(store, { unitId: "u" });
  await assert.rejects(store.resolve(SERVICE + 1, JSON.stringify({ unitId: "u" })), /service 7/);
});

// ---------------------------------------------------------------------------
// Journeys

const CLIENT: ClientInfo = { ip: "203.0.113.7", userAgent: "Mozilla/5.0 (iPhone) Test", country: "SE" };
const journey = (store: ServiceStore, body: unknown, client: ClientInfo = CLIENT) =>
  store.journeys(SERVICE, JSON.stringify(body), client);
const batch = (page = "p_testpage0001", extra: Record<string, unknown> = {}) => ({
  page,
  context: { device: "mobile" },
  events: [{ type: "navigation", seq: 0, route: "/" }],
  ...extra,
});

/** The server's sha256_hex: each part, then a zero byte. */
function serverHash(...parts: string[]): string {
  const h = createHash("sha256");
  for (const p of parts) {
    h.update(p);
    h.update(new Uint8Array([0]));
  }
  return h.digest("hex");
}

test("journeys: the edge derives the session, and the address never leaves it", async () => {
  const { store, origin, clock, db } = setup();
  const reply = await journey(store, batch());
  assert.deepEqual(reply.body, { accepted: 1, rejected: [], dropped: [], sampled: true });
  await journey(store, batch("p_testpage0002"));
  assert.equal(store.pendingJourneys(), 2);
  assert.equal(origin.saltDays.length, 1, "the salt is fetched once a day");

  await store.alarm();
  assert.equal(store.pendingJourneys(), 0);
  const day = Math.floor(clock.now / 86_400_000);
  const expected = serverHash(`salt-of-day-${day}`, String(SERVICE), CLIENT.ip!, CLIENT.userAgent);
  assert.deepEqual(
    origin.journeys.map((r) => r.derived),
    [expected, expected],
    "both page loads get the server's hash, so they join one session",
  );
  assert.equal(origin.journeys[0]!.country, "SE");
  assert.deepEqual(origin.journeys[0]!.request, batch());
  const delivered = JSON.stringify(origin.journeys);
  assert.ok(!delivered.includes(CLIENT.ip!) && !delivered.includes("iPhone"), "no address or user agent");
  assert.deepEqual([...origin.journeySources], [`${store["source"]}:journeys`]);
  // The salt is kept in memory only.
  const stored = JSON.stringify(db.prepare("SELECT * FROM meta").all());
  assert.ok(!stored.includes("salt-of-day"), stored);

  // A new day, a new salt.
  clock.now += 86_400_000;
  await journey(store, batch("p_testpage0003"));
  assert.equal(origin.saltDays.length, 2);
});

test("journeys: session ids pass through; without a salt the page is its own session", async () => {
  const { store, origin } = setup();
  await journey(store, batch("p_testpage0001", { session: { id: "k_" + "a".repeat(64) } }));
  await journey(store, batch("p_testpage0002"), { ip: null, userAgent: "", country: null });
  await store.alarm();
  assert.equal(origin.journeys[0]!.derived, undefined);
  assert.equal(origin.journeys[1]!.derived, undefined);
  assert.equal(origin.journeys[1]!.country, undefined);
  assert.equal(origin.saltDays.length, 0, "no address: no salt needed");
});

test("journeys: while the server is down, sessions are per page and the salt is asked for once a minute", async () => {
  const { store, origin, clock } = setup();
  await journey(store, batch()); // configuration cached
  origin.saltDays = [];
  store["salt"] = null;
  origin.down = true;
  clock.now += 1000;
  const r = await journey(store, batch("p_testpage0002"));
  assert.equal(r.status, 200);
  await journey(store, batch("p_testpage0003"));
  assert.equal(origin.saltDays.length, 0);
  origin.down = false;
  await journey(store, batch("p_testpage0004"));
  assert.equal(origin.saltDays.length, 0, "still waiting a minute");
  clock.now += 61_000;
  await journey(store, batch("p_testpage0005"));
  assert.equal(origin.saltDays.length, 1);
});

test("journeys: bad requests are refused like the server", async () => {
  const { store } = setup();
  assert.equal((await journey(store, batch("page-1"))).status, 400);
  assert.equal((await journey(store, batch("p_testpage0001", { session: { id: "user-42" } }))).status, 400);
  const many = Array.from({ length: 501 }, (_, seq) => ({ type: "navigation", seq, route: "/" }));
  assert.equal((await journey(store, batch("p_testpage0001", { events: many }))).status, 400);
  assert.equal(store.pendingJourneys(), 0);
});

test("journeys: sessions outside the sample are not recorded", async () => {
  const origin = new FakeOrigin();
  origin.configValue.journeys = { sampleRate: 0.01 };
  const { store } = setup({ origin });
  let sampled = 0;
  for (let i = 0; i < 50; i++) {
    const r = await journey(store, batch(`p_testpage${String(i).padStart(4, "0")}`), { ...CLIENT, ip: `198.51.100.${i}` });
    if ((r.body as { sampled: boolean }).sampled) sampled++;
  }
  assert.ok(sampled < 10, `${sampled} of 50 at 1 %`);
  assert.equal(store.pendingJourneys(), sampled);
});

test("journeys: delivered once through failures and lost responses", async () => {
  const { store, origin } = setup();
  await journey(store, batch());
  origin.down = true;
  await store.alarm();
  assert.equal(store.pendingJourneys(), 1);
  origin.down = false;
  origin.loseNextResponse = true;
  await store.alarm();
  assert.equal(store.pendingJourneys(), 1);
  await store.alarm();
  assert.equal(store.pendingJourneys(), 0);
  assert.equal(origin.journeys.length, 1);
});
