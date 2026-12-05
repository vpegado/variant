/**
 * User journeys: navigation, interactions and outcomes, for funnels and flows.
 *
 * Journeys are anonymous and only read in aggregate. The client never touches
 * cookies or Web Storage, never sends a URL's query string, and sends only
 * what the service's catalog declares (see `variant-types`). A session is
 * found by the server:
 *
 * - in browsers, by default, from a hash of the request with a salt that
 *   changes daily, so the page loads of one visit join one session without
 *   anything stored in the browser;
 * - with `session: "page"`, from a random id kept in this page's memory
 *   (single-page apps that would rather not have their address hashed);
 * - on servers, from `sessionKey`: the app's own session id, sent only as a
 *   keyed hash.
 *
 * UTM tags are read from the URL of the page load that has them and sent
 * once; the server joins them to the visit.
 */

export type OutcomeStatus = "success" | "error" | "abandoned";
export type PropValue = string | number | boolean;

/** The shape `variant-types` generates as `Journeys`. */
export interface JourneyShape {
  routes: string;
  interactions: object;
  outcomes: object;
}

/** Loosely typed journeys, used when no generated types are passed to the client. */
export interface AnyJourneys {
  routes: string;
  interactions: Record<string, Record<string, PropValue>>;
  outcomes: Record<string, { code: string; props: Record<string, PropValue> }>;
}

type Interactions<J> = J extends { interactions: infer I } ? I : never;
type Outcomes<J> = J extends { outcomes: infer O } ? O : never;
type OutcomeField<J, N, F extends string> = N extends keyof Outcomes<J>
  ? Outcomes<J>[N] extends { [K in F]: infer T }
    ? T
    : never
  : never;

/** A catalog entry, as `GET /api/v1/journeys/catalog` lists it. */
export interface JourneyEntry {
  kind: "route" | "interaction" | "outcome";
  name: string;
  description?: string;
  properties?: Record<string, PropSpec>;
  codes?: string[];
}

export type PropSpec = { type: "enum"; values: string[] } | { type: "boolean" } | { type: "number"; buckets: number[] };

/** Coarse facts about the visit. No field identifies anyone. */
export interface JourneyContext {
  device?: "mobile" | "tablet" | "desktop" | "other";
  os?: "iOS" | "Android" | "Windows" | "macOS" | "Linux" | "ChromeOS" | "other";
  browser?: "Chrome" | "Safari" | "Firefox" | "Edge" | "Samsung" | "Opera" | "other";
  viewport?: "<480" | "480-767" | "768-1023" | "1024-1439" | ">=1440";
  /** Primary language subtag, e.g. "sv". */
  language?: string;
  /**
   * Campaign tags from the landing URL. `term` and `content` are read only
   * when asked for (`utmTermAndContent`), and kept only when the service allows it.
   */
  utm?: { source?: string; medium?: string; campaign?: string; term?: string; content?: string };
  /** The referring site's domain, e.g. "google.com". */
  referrer?: string;
  appVersion?: string;
  /**
   * Context parameters the service keeps on journeys (marked safe in its
   * settings), e.g. `{ plan: "pro" }`. Others are dropped by the server.
   */
  attributes?: Record<string, string | number | boolean>;
}

export interface JourneyOptions {
  /**
   * Server-side: the app's own session id (e.g. its session cookie). It is
   * sent only as an HMAC keyed with the API key, so Variant never sees it.
   * Use a per-visit id, never a user id: journeys must not link visits.
   */
  sessionKey?: string;
  /**
   * In browsers: "visit" (default) lets the server join this visit's page
   * loads by a daily-salted hash of the request; "page" keeps a random id in
   * memory, so each full page load is its own session.
   */
  session?: "visit" | "page";
  /** Context to send. In browsers it is read from the page and merged with this. */
  context?: JourneyContext;
  /**
   * In browsers: also read `utm_term` and `utm_content` from the page URL.
   * Off by default: they often carry search terms people typed.
   */
  utmTermAndContent?: boolean;
}

type JourneyEvent =
  | { type: "navigation"; seq: number; t: number; route: string }
  | { type: "interaction"; seq: number; t: number; name: string; props?: Record<string, PropValue> }
  | { type: "outcome"; seq: number; t: number; name: string; status: OutcomeStatus; code?: string; props?: Record<string, PropValue> }
  | { type: "exposure"; seq: number; t: number; variation: string; variant: string };

/** An event before it is numbered and timed (`Omit` per member of the union). */
type NewEvent = JourneyEvent extends infer E ? (E extends unknown ? Omit<E, "seq" | "t"> : never) : never;

interface JourneyBody {
  page: string;
  session?: { id: string };
  context?: JourneyContext;
  events: JourneyEvent[];
}

/** What a journey needs from its client. */
export interface JourneyTransport {
  post(body: JourneyBody): Promise<{
    rejected?: { index: number; error: string }[];
    dropped?: { index: number | null; fields: string[] }[];
    /** False when the session is outside the service's sample. */
    sampled?: boolean;
  }>;
  beacon(body: JourneyBody): boolean;
  onError(error: Error): void;
  /** Events are waiting (true) or all sent (false), so the client's `flush()` includes this journey. */
  pending(waiting: boolean): void;
  apiKey: string;
  flushIntervalMs: number;
  maxBatchSize: number;
}

const MAX_QUEUE = 1000;

export class Journey<J extends JourneyShape = AnyJourneys> {
  readonly #transport: JourneyTransport;
  readonly #page = `p_${randomToken()}`;
  #session: Promise<{ id: string } | undefined>;
  #context: JourneyContext | undefined;
  #seq = 0;
  #queue: JourneyEvent[] = [];
  /** Seqs sent once already and waiting for their one retry. */
  readonly #retried = new Set<number>();
  #timer: ReturnType<typeof setTimeout> | undefined;
  #inflight: Promise<void> | undefined;
  #stopNavigation: (() => void) | undefined;
  #unsampled = false;

  /** @internal Use `VariantClient.journey()`. */
  constructor(transport: JourneyTransport, options: JourneyOptions = {}) {
    this.#transport = transport;
    const context = { ...(inBrowser() ? browserContext(options.utmTermAndContent ?? false) : {}), ...options.context };
    this.#context = Object.keys(context).length > 0 ? context : undefined;
    if (options.sessionKey) {
      this.#session = hmacHex(transport.apiKey, options.sessionKey).then(
        (hex) => ({ id: `k_${hex}` }),
        (e) => {
          transport.onError(toError(e));
          return { id: `s_${randomToken()}` };
        },
      );
    } else if (options.session === "page" || !inBrowser()) {
      // On a server without a sessionKey there is no visit to join: the
      // server would hash the server's own address. Keep it to this object.
      this.#session = Promise.resolve({ id: `s_${randomToken()}` });
    } else {
      this.#session = Promise.resolve(undefined);
    }
  }

  /**
   * The user reached a screen. Pass the route template (`/products/:id`), not
   * the URL; a concrete path is reduced to one (ids become `:id`, the query
   * string is dropped) before it is sent.
   */
  navigate(route: J["routes"]): void {
    this.#push({ type: "navigation", route: normalizeRoute(route) });
  }

  /** The user did something worth counting, e.g. `add_to_cart`. */
  interact<N extends keyof Interactions<J> & string>(name: N, props?: Interactions<J>[N]): void {
    this.#push({ type: "interaction", name, ...(props && Object.keys(props).length > 0 ? { props: props as Record<string, PropValue> } : {}) });
  }

  /** A task finished: `success`, `error` (with a declared code) or `abandoned`. */
  outcome<N extends keyof Outcomes<J> & string>(
    name: N,
    status: OutcomeStatus,
    options: { code?: OutcomeField<J, N, "code">; props?: OutcomeField<J, N, "props"> } = {},
  ): void {
    const props = options.props as Record<string, PropValue> | undefined;
    this.#push({
      type: "outcome",
      name,
      status,
      ...(options.code !== undefined ? { code: options.code as string } : {}),
      ...(props && Object.keys(props).length > 0 ? { props } : {}),
    });
  }

  /**
   * The session saw a variant. The client calls this for you when a resolve
   * puts the unit in an experiment (pass `journey` to resolve on servers).
   */
  expose(variation: string, variant: string): void {
    this.#push({ type: "exposure", variation, variant });
  }

  /**
   * Browsers: record navigation for single-page apps, now and on every
   * history change. Paths are matched against `routes` (templates such as
   * `/products/:id`); others are reduced to a template. Returns a function
   * that stops it.
   */
  autoNavigate(options: { routes?: readonly J["routes"][] } = {}): () => void {
    const w = globalThis as unknown as Partial<Window & typeof globalThis>;
    if (!inBrowser() || !w.history || !w.location) return () => {};
    this.#stopNavigation?.();
    const routes = (options.routes ?? []) as readonly string[];
    let last: string | undefined;
    const record = () => {
      const route = matchRoute(w.location!.pathname, routes) ?? normalizeRoute(w.location!.pathname);
      if (route !== last) {
        last = route;
        this.#push({ type: "navigation", route });
      }
    };
    const history = w.history;
    const push = history.pushState;
    const replace = history.replaceState;
    history.pushState = function (this: History, ...args: Parameters<History["pushState"]>) {
      push.apply(this, args);
      record();
    };
    history.replaceState = function (this: History, ...args: Parameters<History["replaceState"]>) {
      replace.apply(this, args);
      record();
    };
    w.addEventListener?.("popstate", record);
    record();
    this.#stopNavigation = () => {
      history.pushState = push;
      history.replaceState = replace;
      w.removeEventListener?.("popstate", record);
      this.#stopNavigation = undefined;
    };
    return this.#stopNavigation;
  }

  /** Send queued events now. */
  async flush(): Promise<void> {
    if (this.#timer !== undefined) {
      clearTimeout(this.#timer);
      this.#timer = undefined;
    }
    while (this.#inflight) await this.#inflight;
    if (this.#queue.length === 0) return;
    const events = this.#queue.splice(0, 500);
    let delivered = true;
    this.#inflight = this.#send(events)
      .then((ok) => {
        delivered = ok;
      })
      .finally(() => {
        this.#inflight = undefined;
      });
    await this.#inflight;
    // After a failure the retry waits for the timer.
    if (!delivered) return;
    if (this.#queue.length > 0) await this.flush();
    else if (this.#inflight === undefined) this.#transport.pending(false);
  }

  /** @internal Deliver what is queued with sendBeacon (the page is going away). */
  beacon(): void {
    if (this.#queue.length === 0) return;
    // A beacon can't wait for the HMAC; in browsers there is none to wait for.
    void this.#session.then((session) => {
      const events = this.#queue.splice(0, 500);
      if (events.length === 0) return;
      const body = this.#body(session, events);
      if (!this.#transport.beacon(body)) this.#queue.unshift(...events);
    });
  }

  #push(event: NewEvent): void {
    // Outside the service's sample: the server keeps nothing of this session.
    if (this.#unsampled) return;
    try {
      if (this.#queue.length >= MAX_QUEUE) this.#queue.shift();
      this.#queue.push({ ...event, seq: this.#seq++, t: Date.now() } as JourneyEvent);
      this.#transport.pending(true);
      if (this.#queue.length >= this.#transport.maxBatchSize || this.#transport.flushIntervalMs === 0) {
        void this.flush();
      } else if (this.#timer === undefined) {
        this.#timer = setTimeout(() => {
          this.#timer = undefined;
          void this.flush();
        }, this.#transport.flushIntervalMs);
        (this.#timer as { unref?: () => void }).unref?.();
      }
    } catch (e) {
      this.#transport.onError(toError(e));
    }
  }

  #body(session: { id: string } | undefined, events: JourneyEvent[]): JourneyBody {
    const body: JourneyBody = { page: this.#page, events };
    if (session) body.session = session;
    // The context goes with this page's first batch, and with its retries.
    if (this.#context && events.some((e) => e.seq === 0)) body.context = this.#context;
    return body;
  }

  /** Send a batch; false if it failed and was queued again for one retry. */
  async #send(events: JourneyEvent[]): Promise<boolean> {
    const body = this.#body(await this.#session, events);
    try {
      const res = await this.#transport.post(body);
      for (const r of res.rejected ?? []) {
        this.#transport.onError(new Error(`journey event ${events[r.index]?.type ?? "?"} rejected: ${r.error}`));
      }
      for (const d of res.dropped ?? []) {
        const what = d.index === null ? "context" : `journey event ${events[d.index]?.type ?? "?"}`;
        this.#transport.onError(new Error(`${what}: dropped ${d.fields.join(", ")} (not in the catalog, or not allowed)`));
      }
      for (const e of events) this.#retried.delete(e.seq);
      if (res.sampled === false) {
        this.#unsampled = true;
        this.#queue = [];
        this.#transport.pending(false);
      }
      return true;
    } catch (e) {
      const error = toError(e);
      this.#transport.onError(error);
      const status = (error as { status?: number }).status;
      const retryable = status === undefined || status >= 500;
      if (!retryable || events.some((ev) => this.#retried.has(ev.seq))) {
        for (const ev of events) this.#retried.delete(ev.seq);
        return true;
      }
      // Same page and seq: the server records a retried batch once.
      for (const ev of events) this.#retried.add(ev.seq);
      this.#queue.unshift(...events);
      if (this.#timer === undefined) {
        this.#timer = setTimeout(() => {
          this.#timer = undefined;
          void this.flush();
        }, this.#transport.flushIntervalMs || 1000);
        (this.#timer as { unref?: () => void }).unref?.();
      }
      return false;
    }
  }
}

// ---------------------------------------------------------------------------
// Context

/** Context for a server-rendered request: pass what the request carries. */
export function journeyContext(request: {
  /** The full request URL; only its `utm_*` parameters are read. */
  url?: string;
  /** The Referer header. Only another site's domain is kept. */
  referrer?: string | null;
  userAgent?: string | null;
  acceptLanguage?: string | null;
  appVersion?: string;
  /** Also read `utm_term` and `utm_content` (off by default). */
  utmTermAndContent?: boolean;
}): JourneyContext {
  const ctx: JourneyContext = {};
  if (request.userAgent) Object.assign(ctx, fromUserAgent(request.userAgent));
  const language = request.acceptLanguage?.split(",")[0]?.trim();
  if (language) ctx.language = language.split(/[-_]/)[0]!.toLowerCase();
  let host: string | undefined;
  if (request.url) {
    try {
      const url = new URL(request.url);
      host = url.hostname;
      const utm = utmFrom(url.searchParams, request.utmTermAndContent ?? false);
      if (utm) ctx.utm = utm;
    } catch {
      // Not a URL: no UTM tags.
    }
  }
  const referrer = referrerDomain(request.referrer ?? undefined, host);
  if (referrer) ctx.referrer = referrer;
  if (request.appVersion) ctx.appVersion = request.appVersion;
  return ctx;
}

function browserContext(extendedUtm: boolean): JourneyContext {
  const w = globalThis as unknown as Partial<Window & typeof globalThis>;
  const ctx: JourneyContext = { ...fromUserAgent(w.navigator?.userAgent ?? "") };
  const width = w.innerWidth;
  if (typeof width === "number" && width > 0) ctx.viewport = viewportBucket(width);
  const language = w.navigator?.language;
  if (language) ctx.language = language.split(/[-_]/)[0]!.toLowerCase();
  try {
    const utm = utmFrom(new URLSearchParams(w.location?.search ?? ""), extendedUtm);
    if (utm) ctx.utm = utm;
  } catch {
    // No location.
  }
  const referrer = referrerDomain(w.document?.referrer, w.location?.hostname);
  if (referrer) ctx.referrer = referrer;
  return ctx;
}

function utmFrom(params: URLSearchParams, extended: boolean): JourneyContext["utm"] | undefined {
  const utm: NonNullable<JourneyContext["utm"]> = {};
  const keys = extended
    ? (["source", "medium", "campaign", "term", "content"] as const)
    : (["source", "medium", "campaign"] as const);
  for (const key of keys) {
    const value = params.get(`utm_${key}`)?.trim();
    if (value) utm[key] = value.toLowerCase().slice(0, 64);
  }
  return Object.keys(utm).length > 0 ? utm : undefined;
}

/** Another site's hostname, without `www.`; nothing for this site or no referrer. */
function referrerDomain(referrer: string | undefined, ownHost: string | undefined): string | undefined {
  if (!referrer) return undefined;
  try {
    const host = new URL(referrer).hostname.toLowerCase();
    if (!host || host === ownHost?.toLowerCase()) return undefined;
    return host.replace(/^www\./, "");
  } catch {
    return undefined;
  }
}

function viewportBucket(width: number): NonNullable<JourneyContext["viewport"]> {
  if (width < 480) return "<480";
  if (width < 768) return "480-767";
  if (width < 1024) return "768-1023";
  if (width < 1440) return "1024-1439";
  return ">=1440";
}

/** Device class and OS and browser families: never versions, never the string itself. */
export function fromUserAgent(ua: string): Pick<JourneyContext, "device" | "os" | "browser"> {
  if (!ua) return {};
  const device: JourneyContext["device"] = /iPad|Tablet/i.test(ua)
    ? "tablet"
    : /Mobi|iPhone|iPod/i.test(ua) || /Android.*Mobile/i.test(ua)
      ? "mobile"
      : /Android/i.test(ua)
        ? "tablet"
        : /bot|crawl|spider/i.test(ua)
          ? "other"
          : "desktop";
  const os: JourneyContext["os"] = /iPhone|iPad|iPod/.test(ua)
    ? "iOS"
    : /Android/.test(ua)
      ? "Android"
      : /CrOS/.test(ua)
        ? "ChromeOS"
        : /Windows/.test(ua)
          ? "Windows"
          : /Mac OS X|Macintosh/.test(ua)
            ? "macOS"
            : /Linux/.test(ua)
              ? "Linux"
              : "other";
  const browser: JourneyContext["browser"] = /Edg\//.test(ua)
    ? "Edge"
    : /OPR\/|Opera/.test(ua)
      ? "Opera"
      : /SamsungBrowser/.test(ua)
        ? "Samsung"
        : /Firefox|FxiOS/.test(ua)
          ? "Firefox"
          : /Chrome|CriOS|Chromium/.test(ua)
            ? "Chrome"
            : /Safari/.test(ua)
              ? "Safari"
              : "other";
  return { device, os, browser };
}

// ---------------------------------------------------------------------------
// Routes

/** The template among `routes` that `path` matches (`:name` matches one segment). */
export function matchRoute(path: string, routes: readonly string[]): string | undefined {
  const segments = path.split("/").filter(Boolean);
  // Literal segments win over parameters.
  const byParams = [...routes].sort((a, b) => params(a) - params(b));
  return byParams.find((route) => {
    const parts = route.split("/").filter(Boolean);
    return parts.length === segments.length && parts.every((p, i) => p.startsWith(":") || p === segments[i]);
  });
}

function params(route: string): number {
  return route.split("/").filter((p) => p.startsWith(":")).length;
}

/**
 * Reduce a path to a template: drop the query string and fragment, and
 * replace segments that look like ids or personal data with `:id`.
 */
export function normalizeRoute(path: string): string {
  const bare = String(path).split(/[?#]/)[0] ?? "/";
  const segments = bare
    .split("/")
    .filter(Boolean)
    .map((segment) => (segment.startsWith(":") ? segment : idLike(segment) ? ":id" : segment));
  return `/${segments.join("/")}`;
}

function idLike(segment: string): boolean {
  let s = segment;
  try {
    s = decodeURIComponent(segment);
  } catch {
    // Keep it encoded.
  }
  return (
    /^\d+$/.test(s) ||
    /[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/i.test(s) ||
    s.includes("@") ||
    /\d[\d\s().+-]{7,}\d/.test(s) ||
    (/^[A-Za-z0-9_-]{16,}$/.test(s) && /\d/.test(s) && /[A-Za-z]/.test(s))
  );
}

// ---------------------------------------------------------------------------
// Helpers

function inBrowser(): boolean {
  const g = globalThis as { window?: unknown; document?: unknown };
  return typeof g.window !== "undefined" && typeof g.document !== "undefined";
}

function randomToken(): string {
  const uuid = globalThis.crypto?.randomUUID?.();
  if (uuid) return uuid.replace(/-/g, "");
  return `${Date.now().toString(36)}${Math.random().toString(36).slice(2)}${Math.random().toString(36).slice(2)}`;
}

async function hmacHex(key: string, message: string): Promise<string> {
  const subtle = globalThis.crypto?.subtle;
  if (!subtle) throw new Error("sessionKey needs Web Crypto (crypto.subtle)");
  const enc = new TextEncoder();
  const k = await subtle.importKey("raw", enc.encode(key), { name: "HMAC", hash: "SHA-256" }, false, ["sign"]);
  const sig = new Uint8Array(await subtle.sign("HMAC", k, enc.encode(message)));
  return Array.from(sig, (b) => b.toString(16).padStart(2, "0")).join("");
}

function toError(e: unknown): Error {
  return e instanceof Error ? e : new Error(String(e));
}
