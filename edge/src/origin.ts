// The Variant server's /api/v1/edge endpoints, authenticated with the shared secret.

import type { AssignmentPage, JourneyRecord, Origin, OutboxRecord, ServiceConfig } from "./store.ts";

const TIMEOUT_MS = 5_000;

export class OriginError extends Error {
  readonly status: number;

  constructor(status: number, message: string) {
    super(message);
    this.status = status;
  }
}

export class HttpOrigin implements Origin {
  private readonly base: string;
  private readonly secret: string;

  constructor(baseUrl: string, secret: string) {
    this.base = baseUrl.replace(/\/+$/, "");
    this.secret = secret;
  }

  /** The service an API key belongs to, or null for an unknown or revoked key. */
  async lookupKey(keyHash: string): Promise<number | null> {
    try {
      const body = await this.call<{ serviceId: number }>("POST", "/api/v1/edge/keys", { keyHash });
      return body.serviceId;
    } catch (e) {
      if (e instanceof OriginError && e.status === 404) return null;
      throw e;
    }
  }

  config(serviceId: number): Promise<ServiceConfig> {
    return this.call("GET", `/api/v1/edge/services/${serviceId}/config`);
  }

  assignments(serviceId: number, after: number, limit: number): Promise<AssignmentPage> {
    return this.call("GET", `/api/v1/edge/services/${serviceId}/assignments?after=${after}&limit=${limit}`);
  }

  ingest(serviceId: number, source: string, records: OutboxRecord[]): Promise<{ ackedSeq: number }> {
    return this.call("POST", `/api/v1/edge/services/${serviceId}/ingest`, { source, records });
  }

  async journeySalt(day: number): Promise<string | null> {
    try {
      const body = await this.call<{ salt: string }>("GET", `/api/v1/edge/journeys/salt?day=${day}`);
      return body.salt;
    } catch (e) {
      if (e instanceof OriginError && e.status === 404) return null;
      throw e;
    }
  }

  ingestJourneys(serviceId: number, source: string, records: JourneyRecord[]): Promise<{ ackedSeq: number }> {
    return this.call("POST", `/api/v1/edge/services/${serviceId}/journeys`, { source, records });
  }

  private async call<T>(method: string, path: string, body?: unknown): Promise<T> {
    let res: Response;
    try {
      res = await fetch(this.base + path, {
        method,
        headers: {
          authorization: `Bearer ${this.secret}`,
          ...(body === undefined ? {} : { "content-type": "application/json" }),
        },
        body: body === undefined ? undefined : JSON.stringify(body),
        signal: AbortSignal.timeout(TIMEOUT_MS),
      });
    } catch (e) {
      throw new OriginError(0, `cannot reach Variant at ${this.base}: ${e instanceof Error ? e.message : String(e)}`);
    }
    if (!res.ok) {
      const text = await res.text().catch(() => "");
      let message = `HTTP ${res.status}`;
      try {
        message = (JSON.parse(text) as { error?: string }).error ?? message;
      } catch {
        // Not JSON.
      }
      throw new OriginError(res.status, `${method} ${path}: ${message}`);
    }
    return (await res.json()) as T;
  }
}
