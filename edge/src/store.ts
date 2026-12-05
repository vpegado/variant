// What one service's Durable Object does: resolve variants and record events
// in its own SQLite database, deliver what it recorded to the Variant server,
// and keep a cached copy of the service's configuration.
//
// It mirrors server/src/api.rs request for request. It sees storage and the
// server only through the `Sql` and `Origin` interfaces, so the tests run it
// on node:sqlite with a fake server.

import { createHash } from "node:crypto";
import { compareCodePoints, decide, type Attributes, type Json, type Reason, type VariationConfig } from "./engine.ts";

export type SqlValue = string | number | null;

export interface Sql {
  all<T extends object = Record<string, SqlValue>>(query: string, ...bindings: SqlValue[]): T[];
  run(query: string, ...bindings: SqlValue[]): void;
}

export interface ContextParam {
  key: string;
  kind: string;
}

/** A service's configuration, as the server's edge endpoint serves it. */
export interface ServiceConfig {
  serviceId: number;
  variations: VariationConfig[];
  contextParams: ContextParam[];
  /** Absent from servers older than journeys. */
  journeys?: { sampleRate: number };
}

/** One journey batch as delivered: the client's request, with what the edge adds. */
export interface JourneyRecord {
  seq: number;
  at: number;
  request: Json;
  /** The session hash the edge derived, when the client sent no session id. */
  derived?: string;
  country?: string;
}

/** What the Worker knows about the client; the address and user agent never leave the edge. */
export interface ClientInfo {
  ip: string | null;
  userAgent: string;
  country: string | null;
}

export interface OutboxRecord {
  seq: number;
  kind: "assign" | "impression" | "conversion";
  variationId: number;
  variantId: number;
  unitId: string;
  at: number;
  goal?: string;
  value?: number | null;
}

export interface AssignmentPage {
  assignments: { variationId: number; unitId: string; variantId: number }[];
  next: number | null;
}

/** The Variant server, as the edge uses it. */
export interface Origin {
  config(serviceId: number): Promise<ServiceConfig>;
  assignments(serviceId: number, after: number, limit: number): Promise<AssignmentPage>;
  ingest(serviceId: number, source: string, records: OutboxRecord[]): Promise<{ ackedSeq: number }>;
  /** Today's salt for deriving journey sessions; null if the server won't give it (another day). */
  journeySalt(day: number): Promise<string | null>;
  ingestJourneys(serviceId: number, source: string, records: JourneyRecord[]): Promise<{ ackedSeq: number }>;
}

export interface Reply {
  status: number;
  body: Json;
}

export interface StoreOptions {
  /** Ask to run `alarm()` at this time (or earlier, if one is already due sooner). */
  scheduleAlarm(atMs: number): void | Promise<void>;
  now?: () => number;
  /** Configuration younger than this is used as is. */
  configTtlMs?: number;
  /** Older than ttl but younger than this: used while a refresh runs in the background. Older: wait for the refresh. */
  configMaxStaleMs?: number;
  log?: (message: string, detail?: unknown) => void;
}

const MAX_UNIT_ID_BYTES = 256;
const MAX_EVENTS = 500;
const DELIVERY_BATCH = 1000;
const BACKFILL_PAGE = 1000;
/** How soon recorded events are delivered: a short wait gathers them into batches. */
const DELIVERY_DELAY_MS = 2_000;
const MAX_RETRY_DELAY_MS = 5 * 60_000;
const WEEK_MS = 7 * 24 * 3600 * 1000;
const DAY_MS = 24 * 3600 * 1000;
/** Journey batches carry up to 500 events each: deliver fewer at a time. */
const JOURNEY_DELIVERY_BATCH = 100;
const MAX_JOURNEY_EVENTS = 500;

const SCHEMA = [
  `CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)`,
  // Which variant each unit got: sticky assignments, and conversion attribution.
  `CREATE TABLE IF NOT EXISTS assignments (
     variation_id INTEGER NOT NULL,
     unit_id      TEXT    NOT NULL,
     variant_id   INTEGER NOT NULL,
     PRIMARY KEY (variation_id, unit_id)
   )`,
  `CREATE INDEX IF NOT EXISTS assignments_unit ON assignments (unit_id)`,
  // Recorded but not yet delivered to the server. seq comes from meta.next_seq
  // and is never reused, so the server can tell a resent batch apart.
  `CREATE TABLE IF NOT EXISTS outbox (
     seq          INTEGER PRIMARY KEY,
     kind         TEXT    NOT NULL,
     variation_id INTEGER NOT NULL,
     variant_id   INTEGER NOT NULL,
     unit_id      TEXT    NOT NULL,
     goal         TEXT,
     value        REAL,
     at           INTEGER NOT NULL
   )`,
  // Journey batches not yet delivered, with their own sequence numbers.
  `CREATE TABLE IF NOT EXISTS journey_outbox (
     seq  INTEGER PRIMARY KEY,
     body TEXT    NOT NULL
   )`,
];

class BadRequest extends Error {}

export class ServiceStore {
  private readonly sql: Sql;
  private readonly origin: Origin;
  private readonly options: StoreOptions;
  private readonly now: () => number;
  private readonly ttl: number;
  private readonly maxStale: number;
  private readonly log: (message: string, detail?: unknown) => void;
  private readonly source: string;
  private config: { value: ServiceConfig; at: number } | null = null;
  /** Today's journey salt: in memory only, never stored. */
  private salt: { day: number; salt: string } | null = null;
  private saltRetryAt = 0;
  private refreshing: Promise<ServiceConfig> | null = null;

  constructor(sql: Sql, origin: Origin, options: StoreOptions) {
    this.sql = sql;
    this.origin = origin;
    this.options = options;
    this.now = options.now ?? Date.now;
    this.ttl = options.configTtlMs ?? 10_000;
    this.maxStale = Math.max(options.configMaxStaleMs ?? 60_000, this.ttl);
    this.log = options.log ?? ((message, detail) => console.warn(message, detail ?? ""));
    for (const statement of SCHEMA) sql.run(statement);
    let source = this.meta("source");
    if (!source) {
      source = crypto.randomUUID();
      this.setMeta("source", source);
    }
    this.source = source;
  }

  // -------------------------------------------------------------------------
  // Requests

  async resolve(serviceId: number, raw: string): Promise<Reply> {
    let req: { unitId: string; attributes: Attributes; variations: string[] | null; trackImpressions: boolean };
    try {
      const body = parseObject(raw);
      try {
        req = {
          unitId: requiredString(body, "unitId"),
          attributes: optionalObject(body, "attributes") ?? {},
          variations: optionalStrings(body, "variations"),
          trackImpressions: optionalBoolean(body, "trackImpressions") ?? true,
        };
      } catch (e) {
        throw e instanceof BadRequest ? new BadRequest(`invalid JSON body: ${e.message}`) : e;
      }
      const problem = unitIdProblem(req.unitId);
      if (problem) throw new BadRequest(problem);
    } catch (e) {
      if (e instanceof BadRequest) return error(400, e.message);
      throw e;
    }
    const config = await this.serviceConfig(serviceId);
    if (!config) return unreachable();

    const warnings: string[] = [];
    const selected =
      req.variations === null
        ? config.variations
        : req.variations.flatMap((k) => {
            const found = config.variations.find((c) => c.key === k);
            if (!found) warnings.push(`unknown variation "${k}"`);
            return found ? [found] : [];
          });

    // Type-check attributes against the declared context parameters.
    for (const p of config.contextParams) {
      if (!Object.hasOwn(req.attributes, p.key)) continue;
      const v = req.attributes[p.key];
      if (v === undefined || v === null) continue;
      const ok = p.kind === "number" ? typeof v === "number" : p.kind === "boolean" ? typeof v === "boolean" : typeof v === "string";
      if (!ok) warnings.push(`attribute "${p.key}" should be a ${p.kind}`);
    }

    const sticky = new Map(
      this.sql
        .all<{ variation_id: number; variant_id: number }>(
          "SELECT variation_id, variant_id FROM assignments WHERE unit_id = ?",
          req.unitId,
        )
        .map((a) => [a.variation_id, a.variant_id]),
    );
    const now = this.now();
    const out: [string, { variant: string | null; payload: Json; inExperiment: boolean; reason: Reason }][] = [];
    let recorded = false;
    for (const variation of selected) {
      const d = decide(variation, req.unitId, req.attributes, sticky.get(variation.id) ?? null);
      if (d.inExperiment && d.variant) {
        if (d.reason === "bucketed") {
          this.sql.run(
            "INSERT OR IGNORE INTO assignments (variation_id, unit_id, variant_id) VALUES (?, ?, ?)",
            variation.id,
            req.unitId,
            d.variant.id,
          );
          this.record({ kind: "assign", variationId: variation.id, variantId: d.variant.id, unitId: req.unitId, at: now });
          recorded = true;
        }
        if (req.trackImpressions) {
          this.record({ kind: "impression", variationId: variation.id, variantId: d.variant.id, unitId: req.unitId, at: now });
          recorded = true;
        }
      }
      out.push([
        variation.key,
        { variant: d.variant?.key ?? null, payload: d.variant?.payload ?? null, inExperiment: d.inExperiment, reason: d.reason },
      ]);
    }
    if (recorded) await this.options.scheduleAlarm(now + DELIVERY_DELAY_MS);
    // The server answers with a BTreeMap: keys in byte order. The last answer for a key wins.
    out.sort(([a], [b]) => compareCodePoints(a, b));
    return { status: 200, body: { unitId: req.unitId, assignments: Object.fromEntries(out), warnings } };
  }

  async events(serviceId: number, raw: string): Promise<Reply> {
    let list: unknown[];
    try {
      const body = parseObject(raw);
      if (!Array.isArray(body.events)) throw new BadRequest("invalid JSON body: events must be an array");
      list = body.events;
    } catch (e) {
      if (e instanceof BadRequest) return error(400, e.message);
      throw e;
    }
    if (list.length > MAX_EVENTS) return error(400, `at most ${MAX_EVENTS} events per request`);

    const rejected: { index: number; error: string }[] = [];
    const parsed: [number, EventIn][] = [];
    list.forEach((raw, index) => {
      try {
        parsed.push([index, parseEvent(raw)]);
      } catch (e) {
        if (!(e instanceof BadRequest)) throw e;
        rejected.push({ index, error: e.message });
      }
    });
    if (parsed.length === 0) {
      return { status: 200, body: { accepted: 0, recorded: 0, rejected } };
    }

    const config = await this.serviceConfig(serviceId);
    if (!config) return unreachable();
    const byId = new Map(config.variations.map((v) => [v.id, v]));
    const assignmentsOf = new Map<string, { variationId: number; key: string; status: string; variantId: number }[]>();
    for (const [, e] of parsed) {
      if (assignmentsOf.has(e.unitId)) continue;
      const rows = this.sql.all<{ variation_id: number; variant_id: number }>(
        "SELECT variation_id, variant_id FROM assignments WHERE unit_id = ? ORDER BY variation_id",
        e.unitId,
      );
      assignmentsOf.set(
        e.unitId,
        rows.flatMap((a) => {
          const v = byId.get(a.variation_id);
          // As on the server: variations that collect data, and variants that still exist.
          if (!v || (v.status !== "running" && v.status !== "paused") || !v.variants.some((x) => x.id === a.variant_id)) return [];
          return [{ variationId: v.id, key: v.key, status: v.status, variantId: a.variant_id }];
        }),
      );
    }

    const now = this.now();
    let accepted = 0;
    let recorded = 0;
    for (const [index, e] of parsed) {
      const assignments = assignmentsOf.get(e.unitId) ?? [];
      if (e.type === "impression") {
        const a = assignments.find((x) => x.key === e.variation && x.status === "running");
        if (!a) {
          rejected.push({ index, error: `unit is not in an active experiment for "${e.variation}"; resolve it first` });
          continue;
        }
        accepted += 1;
        recorded += 1;
        this.record({ kind: "impression", variationId: a.variationId, variantId: a.variantId, unitId: e.unitId, at: eventTime(e.timestamp, now) });
      } else {
        accepted += 1;
        for (const a of assignments) {
          if (e.variations && !e.variations.includes(a.key)) continue;
          recorded += 1;
          this.record({
            kind: "conversion",
            variationId: a.variationId,
            variantId: a.variantId,
            unitId: e.unitId,
            at: eventTime(e.timestamp, now),
            goal: e.goal.trim(),
            value: e.value,
          });
        }
      }
    }
    if (recorded > 0) await this.options.scheduleAlarm(now + DELIVERY_DELAY_MS);
    rejected.sort((a, b) => a.index - b.index);
    return { status: 200, body: { accepted, recorded, rejected } };
  }

  /**
   * `POST /api/v1/journeys`. The batch is checked for shape here and recorded
   * for delivery; the server checks it against the catalog and the personal
   * data guard when it arrives, as it does its own requests. So per-event
   * rejections and dropped fields are not reported back through the edge:
   * the dashboard counts them.
   */
  async journeys(serviceId: number, raw: string, client: ClientInfo): Promise<Reply> {
    let body: Record<string, Json>;
    let sessionId: string | null = null;
    let page: string;
    let events: Json[];
    try {
      body = parseObject(raw) as Record<string, Json>;
      const p = body.page;
      if (typeof p !== "string" || !validClientId(p, "p_")) {
        throw new BadRequest("page must be p_ and 8–64 random letters, digits, _ or -, made once per page load");
      }
      page = p;
      if (!Array.isArray(body.events)) throw new BadRequest("invalid JSON body: events must be an array");
      events = body.events;
      if (events.length > MAX_JOURNEY_EVENTS) throw new BadRequest(`at most ${MAX_JOURNEY_EVENTS} events per request`);
      const session = body.session;
      if (session !== undefined && session !== null) {
        const id = typeof session === "object" && !Array.isArray(session) ? session.id : undefined;
        if (id !== undefined && id !== null) {
          if (typeof id !== "string" || !(validClientId(id, "k_") || validClientId(id, "s_"))) {
            throw new BadRequest(
              "session.id must be k_ (a keyed hash of the app's session id) or s_ (a random in-memory id), then 8–64 letters, digits, _ or -",
            );
          }
          sessionId = id;
        }
      }
    } catch (e) {
      if (e instanceof BadRequest) return error(400, e.message);
      throw e;
    }
    const config = await this.serviceConfig(serviceId);
    if (!config) return unreachable();

    const now = this.now();
    const sid = String(serviceId);
    let derived: string | undefined;
    let keyHash: string;
    if (sessionId) {
      keyHash = sha256Hex(sessionId.startsWith("k_") ? "app" : "page", sid, sessionId);
    } else {
      const salt = client.ip ? await this.journeySalt(now) : null;
      if (client.ip && salt) {
        derived = sha256Hex(salt, sid, client.ip, client.userAgent);
        keyHash = derived;
      } else {
        // No address, or no salt from the server: the page is its own session.
        keyHash = sha256Hex("page", sid, page);
      }
    }
    const sampled = inSample(keyHash, config.journeys?.sampleRate ?? 1);
    if (sampled && events.length > 0) {
      const record: Omit<JourneyRecord, "seq"> = { at: now, request: body };
      if (derived) record.derived = derived;
      if (client.country) record.country = client.country;
      const seq = Number(this.meta("journey_next_seq") ?? 1);
      this.setMeta("journey_next_seq", String(seq + 1));
      this.sql.run("INSERT INTO journey_outbox (seq, body) VALUES (?, ?)", seq, JSON.stringify(record));
      await this.options.scheduleAlarm(now + DELIVERY_DELAY_MS);
    }
    return { status: 200, body: { accepted: events.length, rejected: [], dropped: [], sampled } };
  }

  /** Today's salt, fetched once a day and kept in memory. */
  private async journeySalt(now: number): Promise<string | null> {
    const day = Math.floor(now / DAY_MS);
    if (this.salt?.day === day) return this.salt.salt;
    // After a failure, don't make every request wait for the server.
    if (now < this.saltRetryAt) return null;
    try {
      const salt = await this.origin.journeySalt(day);
      this.salt = salt ? { day, salt } : null;
      if (!salt) this.saltRetryAt = now + 60_000;
      return salt;
    } catch (e) {
      this.saltRetryAt = now + 60_000;
      this.log("fetching the journey salt failed", errorText(e));
      return null;
    }
  }

  async variations(serviceId: number): Promise<Reply> {
    const config = await this.serviceConfig(serviceId);
    if (!config) return unreachable();
    return {
      status: 200,
      body: {
        variations: config.variations.map((c) => ({
          key: c.key,
          status: c.status,
          payloadSchema: c.payloadSchema,
          variants: c.variants.map((v) => ({ key: v.key, weight: v.weight, isControl: v.isControl, payload: v.payload })),
        })),
      },
    };
  }

  // -------------------------------------------------------------------------
  // Delivery and backfill, run from the Durable Object's alarm

  /** Deliver recorded rows to the server, and import assignments made before the edge. */
  async alarm(): Promise<void> {
    const serviceId = Number(this.meta("service_id"));
    if (!serviceId) return;
    let next: number | null = null;
    const soon = (at: number) => {
      next = next === null ? at : Math.min(next, at);
    };

    const rows = this.sql.all<OutboxRow>(
      "SELECT seq, kind, variation_id, variant_id, unit_id, goal, value, at FROM outbox ORDER BY seq LIMIT ?",
      DELIVERY_BATCH,
    );
    if (rows.length > 0) {
      try {
        const { ackedSeq } = await this.origin.ingest(serviceId, this.source, rows.map(toRecord));
        this.sql.run("DELETE FROM outbox WHERE seq <= ?", ackedSeq);
        this.setMeta("delivery_failures", "0");
        const [left] = this.sql.all<{ n: number }>("SELECT COUNT(*) AS n FROM outbox");
        if (left && left.n > 0) soon(this.now() + 100);
      } catch (e) {
        soon(this.now() + this.retryDelay("delivery_failures"));
        this.log("delivering events to Variant failed; will retry", errorText(e));
      }
    }

    const journeys = this.sql.all<{ seq: number; body: string }>(
      "SELECT seq, body FROM journey_outbox ORDER BY seq LIMIT ?",
      JOURNEY_DELIVERY_BATCH,
    );
    if (journeys.length > 0) {
      try {
        const records = journeys.map((r) => ({ ...(JSON.parse(r.body) as Omit<JourneyRecord, "seq">), seq: r.seq }));
        const { ackedSeq } = await this.origin.ingestJourneys(serviceId, `${this.source}:journeys`, records);
        this.sql.run("DELETE FROM journey_outbox WHERE seq <= ?", ackedSeq);
        this.setMeta("journey_failures", "0");
        const [left] = this.sql.all<{ n: number }>("SELECT COUNT(*) AS n FROM journey_outbox");
        if (left && left.n > 0) soon(this.now() + 100);
      } catch (e) {
        soon(this.now() + this.retryDelay("journey_failures"));
        this.log("delivering journeys to Variant failed; will retry", errorText(e));
      }
    }

    const cursor = this.meta("backfill");
    if (cursor !== "done") {
      try {
        const page = await this.origin.assignments(serviceId, Number(cursor ?? 0), BACKFILL_PAGE);
        for (const a of page.assignments) {
          // Assignments the edge made meanwhile are kept: those units have already seen them.
          this.sql.run(
            "INSERT OR IGNORE INTO assignments (variation_id, unit_id, variant_id) VALUES (?, ?, ?)",
            a.variationId,
            a.unitId,
            a.variantId,
          );
        }
        this.setMeta("backfill", page.next === null ? "done" : String(page.next));
        this.setMeta("backfill_failures", "0");
        if (page.next !== null) soon(this.now() + 100);
      } catch (e) {
        soon(this.now() + this.retryDelay("backfill_failures"));
        this.log("importing assignments from Variant failed; will retry", errorText(e));
      }
    }
    if (next !== null) await this.options.scheduleAlarm(next);
  }

  /** Journey batches recorded but not yet delivered. */
  pendingJourneys(): number {
    return this.sql.all<{ n: number }>("SELECT COUNT(*) AS n FROM journey_outbox")[0]?.n ?? 0;
  }

  /** Rows recorded but not yet delivered (for tests and diagnostics). */
  pending(): number {
    return this.sql.all<{ n: number }>("SELECT COUNT(*) AS n FROM outbox")[0]?.n ?? 0;
  }

  // -------------------------------------------------------------------------
  // Internals

  /** The cached configuration, refreshed as described in StoreOptions. Null if there is none and the server cannot be reached. */
  private async serviceConfig(serviceId: number): Promise<ServiceConfig | null> {
    await this.bind(serviceId);
    if (!this.config) {
      const stored = this.meta("config");
      if (stored) this.config = { value: JSON.parse(stored) as ServiceConfig, at: Number(this.meta("config_at") ?? 0) };
    }
    const age = this.config ? this.now() - this.config.at : Infinity;
    if (this.config && age < this.ttl) return this.config.value;
    if (this.config && age < this.maxStale) {
      this.refresh(serviceId).catch((e) => this.log("refreshing configuration failed", errorText(e)));
      return this.config.value;
    }
    try {
      return await this.refresh(serviceId);
    } catch (e) {
      this.log("fetching configuration failed", errorText(e));
      // Better an old configuration than none: apps keep working while the server is down.
      return this.config?.value ?? null;
    }
  }

  private refresh(serviceId: number): Promise<ServiceConfig> {
    this.refreshing ??= this.origin
      .config(serviceId)
      .then((value) => {
        const at = this.now();
        this.config = { value, at };
        this.setMeta("config", JSON.stringify(value));
        this.setMeta("config_at", String(at));
        return value;
      })
      .finally(() => {
        this.refreshing = null;
      });
    return this.refreshing;
  }

  /** Remember which service this object serves; the first time, start importing its assignments. */
  private async bind(serviceId: number): Promise<void> {
    const known = this.meta("service_id");
    if (known === String(serviceId)) return;
    if (known) throw new Error(`object of service ${known} asked about service ${serviceId}`);
    this.setMeta("service_id", String(serviceId));
    await this.options.scheduleAlarm(this.now());
  }

  private record(r: Omit<OutboxRecord, "seq">): void {
    const seq = Number(this.meta("next_seq") ?? 1);
    this.setMeta("next_seq", String(seq + 1));
    this.sql.run(
      "INSERT INTO outbox (seq, kind, variation_id, variant_id, unit_id, goal, value, at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
      seq,
      r.kind,
      r.variationId,
      r.variantId,
      r.unitId,
      r.goal ?? null,
      r.value ?? null,
      r.at,
    );
  }

  private retryDelay(counter: string): number {
    const failures = Number(this.meta(counter) ?? 0) + 1;
    this.setMeta(counter, String(failures));
    return Math.min(1000 * 2 ** Math.min(failures, 20), MAX_RETRY_DELAY_MS);
  }

  private meta(key: string): string | null {
    return this.sql.all<{ value: string }>("SELECT value FROM meta WHERE key = ?", key)[0]?.value ?? null;
  }

  private setMeta(key: string, value: string): void {
    this.sql.run("INSERT INTO meta (key, value) VALUES (?, ?) ON CONFLICT (key) DO UPDATE SET value = excluded.value", key, value);
  }
}

// ---------------------------------------------------------------------------
// Request parsing, with the server's rules and messages

type EventIn =
  | { type: "impression"; unitId: string; variation: string; timestamp: number | null }
  | { type: "conversion"; unitId: string; goal: string; value: number | null; variations: string[] | null; timestamp: number | null };

function parseEvent(raw: unknown): EventIn {
  if (raw === null || typeof raw !== "object" || Array.isArray(raw)) {
    throw new BadRequest("an event must be an object with a type");
  }
  const e = raw as Record<string, unknown>;
  if (e.type === undefined) throw new BadRequest("missing field `type`");
  let event: EventIn;
  if (e.type === "impression") {
    event = { type: "impression", unitId: requiredString(e, "unitId"), variation: requiredString(e, "variation"), timestamp: optionalNumber(e, "timestamp") };
  } else if (e.type === "conversion") {
    event = {
      type: "conversion",
      unitId: requiredString(e, "unitId"),
      goal: requiredString(e, "goal"),
      value: optionalNumber(e, "value"),
      variations: optionalStrings(e, "variations"),
      timestamp: optionalNumber(e, "timestamp"),
    };
  } else {
    throw new BadRequest(`unknown variant \`${String(e.type)}\`, expected \`impression\` or \`conversion\``);
  }
  const problem = unitIdProblem(event.unitId);
  if (problem) throw new BadRequest(problem);
  if (event.type === "conversion" && (event.goal.trim() === "" || utf8Length(event.goal) > 100)) {
    throw new BadRequest("goal is required (max 100 characters)");
  }
  return event;
}

function parseObject(raw: string): Record<string, unknown> {
  let body: unknown;
  try {
    body = JSON.parse(raw);
  } catch (e) {
    throw new BadRequest(`invalid JSON body: ${errorText(e)}`);
  }
  if (body === null || typeof body !== "object" || Array.isArray(body)) {
    throw new BadRequest("invalid JSON body: expected an object");
  }
  return body as Record<string, unknown>;
}

function requiredString(o: Record<string, unknown>, field: string): string {
  const v = o[field];
  if (v === undefined) throw new BadRequest(`missing field \`${field}\``);
  if (typeof v !== "string") throw new BadRequest(`${field} must be a string`);
  return v;
}

function optionalNumber(o: Record<string, unknown>, field: string): number | null {
  const v = o[field];
  if (v === undefined || v === null) return null;
  if (typeof v !== "number") throw new BadRequest(`${field} must be a number`);
  return v;
}

function optionalBoolean(o: Record<string, unknown>, field: string): boolean | null {
  const v = o[field];
  if (v === undefined) return null;
  if (typeof v !== "boolean") throw new BadRequest(`${field} must be a boolean`);
  return v;
}

function optionalStrings(o: Record<string, unknown>, field: string): string[] | null {
  const v = o[field];
  if (v === undefined || v === null) return null;
  if (!Array.isArray(v) || !v.every((x) => typeof x === "string")) {
    throw new BadRequest(`${field} must be a list of strings`);
  }
  return v as string[];
}

function optionalObject(o: Record<string, unknown>, field: string): Attributes | null {
  const v = o[field];
  if (v === undefined) return null;
  if (v === null || typeof v !== "object" || Array.isArray(v)) {
    throw new BadRequest(`${field} must be an object`);
  }
  return v as Attributes;
}

function unitIdProblem(unitId: string): string | null {
  if (unitId.trim() === "") return "unitId is required";
  if (utf8Length(unitId) > MAX_UNIT_ID_BYTES) return `unitId is longer than ${MAX_UNIT_ID_BYTES} characters`;
  return null;
}

/** As the server's sha256_hex: each part followed by a zero byte. */
function sha256Hex(...parts: string[]): string {
  const h = createHash("sha256");
  for (const p of parts) {
    h.update(p, "utf8");
    h.update(new Uint8Array([0]));
  }
  return h.digest("hex");
}

/** As the server decides it: the same answer for every batch of a session. */
function inSample(keyHash: string, rate: number): boolean {
  if (rate >= 1) return true;
  const bucket = parseInt(keyHash.slice(0, 8), 16);
  return bucket / 0xffffffff < rate;
}

/** A client-made id: a prefix and 8–64 letters, digits, _ or -. */
function validClientId(s: string, prefix: string): boolean {
  if (!s.startsWith(prefix)) return false;
  const rest = s.slice(prefix.length);
  return rest.length >= 8 && rest.length <= 64 && /^[A-Za-z0-9_-]+$/.test(rest);
}

function utf8Length(s: string): number {
  return new TextEncoder().encode(s).length;
}

/** Client timestamps are honoured within a window, otherwise the edge's time is used. */
function eventTime(ts: number | null, now: number): number {
  if (ts === null || !Number.isFinite(ts)) return now;
  const t = Math.trunc(ts);
  return t > now - WEEK_MS && t <= now + 60_000 ? t : now;
}

interface OutboxRow {
  seq: number;
  kind: OutboxRecord["kind"];
  variation_id: number;
  variant_id: number;
  unit_id: string;
  goal: string | null;
  value: number | null;
  at: number;
}

function toRecord(r: OutboxRow): OutboxRecord {
  const record: OutboxRecord = { seq: r.seq, kind: r.kind, variationId: r.variation_id, variantId: r.variant_id, unitId: r.unit_id, at: r.at };
  if (r.kind === "conversion") {
    record.goal = r.goal ?? "";
    record.value = r.value;
  }
  return record;
}

function error(status: number, message: string): Reply {
  return { status, body: { error: message } };
}

function unreachable(): Reply {
  return error(503, "Variant cannot be reached and this edge has no configuration for the service yet");
}

function errorText(e: unknown): string {
  return e instanceof Error ? e.message : String(e);
}
