// Variant's app-facing API on Cloudflare: /api/v1/resolve, /api/v1/events,
// /api/v1/journeys and /api/v1/variations, answered by one SQLite Durable
// Object per service. The
// Variant server (ORIGIN_URL) stays the source of truth: the dashboard,
// management API and statistics run there, and receive what the edge records.

import { DurableObject } from "cloudflare:workers";
import { createHash } from "node:crypto";
import { HttpOrigin } from "./origin.ts";
import { ServiceStore, type ClientInfo, type Reply, type Sql, type SqlValue } from "./store.ts";

/** A reply with its body already serialized, as it crosses from the Durable Object to the Worker. */
interface WireReply {
  status: number;
  body: string;
}

function wire(reply: Reply): WireReply {
  return { status: reply.status, body: JSON.stringify(reply.body) };
}

export interface Env {
  SERVICES: DurableObjectNamespace<ServiceObject>;
  /** The Variant server, e.g. https://variant.example.com */
  ORIGIN_URL: string;
  /** Same value as the server's VARIANT_EDGE_SECRET (wrangler secret put EDGE_SECRET). */
  EDGE_SECRET: string;
  /** How long a service's configuration is used before it is fetched again. */
  CONFIG_TTL_SECONDS?: string;
}

const MAX_BODY_BYTES = 256 * 1024;
const KEY_TTL_MS = 60_000;
const UNKNOWN_KEY_TTL_MS = 10_000;

const ROUTES: Record<string, { method: string; op: "resolve" | "events" | "journeys" | "variations" }> = {
  "/api/v1/resolve": { method: "POST", op: "resolve" },
  "/api/v1/events": { method: "POST", op: "events" },
  "/api/v1/journeys": { method: "POST", op: "journeys" },
  "/api/v1/variations": { method: "GET", op: "variations" },
};

const CORS = {
  "access-control-allow-origin": "*",
  "access-control-allow-methods": "GET,POST,OPTIONS",
  "access-control-allow-headers": "authorization,content-type,x-variant-key",
  "access-control-max-age": "3600",
};

export default {
  async fetch(request: Request, env: Env): Promise<Response> {
    const url = new URL(request.url);
    if (url.pathname === "/healthz") return new Response("ok");
    const route = ROUTES[url.pathname];
    if (!route) return json(404, { error: "not found" });
    if (request.method === "OPTIONS") return new Response(null, { status: 204, headers: CORS });
    if (request.method !== route.method) return json(405, { error: `use ${route.method}` });

    const key = apiKey(request, url);
    if (!key) return json(401, { error: "missing or invalid API key" });

    let body = "";
    if (route.method === "POST") {
      if (Number(request.headers.get("content-length") ?? 0) > MAX_BODY_BYTES) {
        return json(413, { error: "request body too large" });
      }
      const bytes = await request.arrayBuffer();
      if (bytes.byteLength > MAX_BODY_BYTES) return json(413, { error: "request body too large" });
      body = new TextDecoder().decode(bytes);
    }

    let serviceId: number | null;
    try {
      serviceId = await serviceFor(key, env);
    } catch (e) {
      console.error("API key lookup failed", e instanceof Error ? e.message : e);
      return json(503, { error: "Variant cannot be reached to check the API key" });
    }
    if (serviceId === null) return json(401, { error: "missing or invalid API key" });

    const service = env.SERVICES.get(env.SERVICES.idFromName(`service:${serviceId}`));
    try {
      const reply: WireReply =
        route.op === "resolve"
          ? await service.resolve(serviceId, body)
          : route.op === "events"
            ? await service.events(serviceId, body)
            : route.op === "journeys"
              ? await service.journeys(serviceId, body, clientInfo(request))
              : await service.variations(serviceId);
      return new Response(reply.body, { status: reply.status, headers: { "content-type": "application/json", ...CORS } });
    } catch (e) {
      console.error(`${route.op} failed`, e instanceof Error ? e.stack : e);
      return json(500, { error: "internal error" });
    }
  },
} satisfies ExportedHandler<Env>;

/** One service: its configuration, assignments, and events not yet delivered. */
export class ServiceObject extends DurableObject<Env> {
  private readonly store: ServiceStore;

  constructor(ctx: DurableObjectState, env: Env) {
    super(ctx, env);
    const storage = ctx.storage;
    const sql: Sql = {
      all: <T extends object>(query: string, ...bindings: SqlValue[]) => storage.sql.exec(query, ...bindings).toArray() as T[],
      run: (query: string, ...bindings: SqlValue[]) => {
        storage.sql.exec(query, ...bindings);
      },
    };
    this.store = new ServiceStore(sql, new HttpOrigin(env.ORIGIN_URL, env.EDGE_SECRET), {
      configTtlMs: Number(env.CONFIG_TTL_SECONDS ?? 10) * 1000,
      scheduleAlarm: async (at) => {
        const current = await storage.getAlarm();
        if (current === null || current > at) await storage.setAlarm(at);
      },
      log: (message, detail) => console.warn(message, detail ?? ""),
    });
  }

  async resolve(serviceId: number, body: string): Promise<WireReply> {
    return wire(await this.store.resolve(serviceId, body));
  }

  async events(serviceId: number, body: string): Promise<WireReply> {
    return wire(await this.store.events(serviceId, body));
  }

  async journeys(serviceId: number, body: string, client: ClientInfo): Promise<WireReply> {
    return wire(await this.store.journeys(serviceId, body, client));
  }

  async variations(serviceId: number): Promise<WireReply> {
    return wire(await this.store.variations(serviceId));
  }

  async alarm(): Promise<void> {
    await this.store.alarm();
  }
}

/** The client's address, user agent and country, as Cloudflare saw them. */
function clientInfo(request: Request): ClientInfo {
  const country = request.headers.get("cf-ipcountry")?.trim().toUpperCase() ?? "";
  return {
    ip: request.headers.get("cf-connecting-ip")?.trim() || null,
    userAgent: request.headers.get("user-agent")?.trim() ?? "",
    // XX and T1 (Tor) are Cloudflare's "unknown".
    country: /^[A-Z]{2}$/.test(country) && country !== "XX" && country !== "T1" ? country : null,
  };
}

// ---------------------------------------------------------------------------
// API keys

/** Sent as `Authorization: Bearer`, `X-Variant-Key`, or (sendBeacon) `?apiKey=`. */
function apiKey(request: Request, url: URL): string | null {
  const bearer = request.headers.get("authorization")?.trim();
  const key = bearer?.startsWith("Bearer ")
    ? bearer.slice(7).trim()
    : (request.headers.get("x-variant-key")?.trim() ?? url.searchParams.get("apiKey"));
  return key || null;
}

// Per isolate: a revoked key keeps working here for up to KEY_TTL_MS.
const keyCache = new Map<string, { serviceId: number | null; until: number }>();

async function serviceFor(key: string, env: Env): Promise<number | null> {
  const hash = createHash("sha256").update(key, "utf8").digest("hex");
  const cached = keyCache.get(hash);
  if (cached && cached.until > Date.now()) return cached.serviceId;
  const serviceId = await new HttpOrigin(env.ORIGIN_URL, env.EDGE_SECRET).lookupKey(hash);
  if (keyCache.size > 10_000) keyCache.clear();
  keyCache.set(hash, { serviceId, until: Date.now() + (serviceId === null ? UNKNOWN_KEY_TTL_MS : KEY_TTL_MS) });
  return serviceId;
}

function json(status: number, body: unknown): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": "application/json", ...CORS },
  });
}

