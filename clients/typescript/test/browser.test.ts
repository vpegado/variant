// A fake browser whose cookies and storage throw when touched: journeys must
// work without them. (Each test file runs in its own process.)
import { test } from "node:test";
import assert from "node:assert/strict";

const touched: string[] = [];
const forbidden = (what: string) =>
  new Proxy(
    {},
    {
      get(_, prop) {
        touched.push(`${what}.${String(prop)}`);
        throw new Error(`${what} must not be used`);
      },
    },
  );
const listeners: Record<string, (() => void)[]> = {};
const beacons: { url: string; body: any }[] = [];
const g = globalThis as any;
const document = {
  referrer: "https://news.ycombinator.com/item?id=1",
  visibilityState: "visible",
  addEventListener: (type: string, fn: () => void) => (listeners[type] ??= []).push(fn),
  removeEventListener: () => {},
};
Object.defineProperty(document, "cookie", {
  get: () => {
    touched.push("document.cookie");
    throw new Error("cookies must not be used");
  },
  set: () => {
    touched.push("document.cookie");
    throw new Error("cookies must not be used");
  },
});
g.document = document;
g.window = g;
g.innerWidth = 390;
g.location = { pathname: "/products/42", search: "?utm_source=Newsletter&utm_campaign=dec-sale&id=7", hostname: "shop.example" };
g.history = { pushState: () => {}, replaceState: () => {} };
g.addEventListener = (type: string, fn: () => void) => (listeners[type] ??= []).push(fn);
g.removeEventListener = () => {};
Object.defineProperty(g, "navigator", {
  value: {
    userAgent: "Mozilla/5.0 (Linux; Android 15; Pixel 9) AppleWebKit/537.36 Chrome/131.0 Mobile Safari/537.36",
    language: "en-GB",
    sendBeacon: (url: string, body: string) => {
      beacons.push({ url, body: JSON.parse(body) });
      return true;
    },
  },
  configurable: true,
});
for (const name of ["localStorage", "sessionStorage", "indexedDB"]) {
  Object.defineProperty(g, name, { get: () => forbidden(name), configurable: true });
}

const { VariantClient } = await import("../src/index.ts");

test("browser journeys use no cookies or storage and join the visit on the server", async () => {
  const calls: any[] = [];
  const fetch = (async (url: string, init: RequestInit) => {
    calls.push({ url, body: JSON.parse(String(init.body)) });
    const body = url.endsWith("/resolve")
      ? { unitId: "u", assignments: { hero: { variant: "treatment", payload: null, inExperiment: true, reason: "bucketed" } }, warnings: [] }
      : { accepted: 1, rejected: [], dropped: [] };
    return new Response(JSON.stringify(body));
  }) as unknown as typeof globalThis.fetch;
  const errors: Error[] = [];
  const c = new VariantClient({ baseUrl: "http://variant.test", apiKey: "vk_test", fetch, flushIntervalMs: 60_000, onError: (e) => errors.push(e) });
  const journey = c.journey();
  assert.equal(c.journey(), journey, "one journey per page");
  journey.autoNavigate({ routes: ["/products/:id"] });
  // A resolve on the page adds its exposure to the page's journey.
  await c.resolve({ unitId: "u" });
  g.location.pathname = "/checkout";
  g.history.pushState({}, "", "/checkout");
  journey.outcome("checkout", "success");
  await c.flush();

  assert.deepEqual(touched, []);
  assert.deepEqual(errors, []);
  const sent = calls.filter((x) => x.url.endsWith("/journeys"));
  assert.equal(sent.length, 1);
  const body = sent[0].body;
  assert.equal(body.session, undefined, "the server joins the visit; nothing is kept here");
  assert.deepEqual(body.context, {
    device: "mobile",
    os: "Android",
    browser: "Chrome",
    viewport: "<480",
    language: "en",
    utm: { source: "newsletter", campaign: "dec-sale" },
    referrer: "news.ycombinator.com",
  });
  assert.deepEqual(
    body.events.map((e: any) => [e.type, e.route ?? e.name ?? e.variation]),
    [
      ["navigation", "/products/:id"],
      ["exposure", "hero"],
      ["navigation", "/checkout"],
      ["outcome", "checkout"],
    ],
  );

  // When the page is hidden, what is left goes with sendBeacon.
  journey.interact("share");
  for (const fn of listeners["pagehide"] ?? []) fn();
  await new Promise((r) => setTimeout(r, 0));
  assert.equal(beacons.length, 1);
  assert.match(beacons[0]!.url, /\/api\/v1\/journeys\?apiKey=vk_test$/);
  assert.equal(beacons[0]!.body.events[0].name, "share");
  assert.deepEqual(touched, []);
});
