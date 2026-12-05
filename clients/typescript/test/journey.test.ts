import { test } from "node:test";
import assert from "node:assert/strict";
import { createHmac } from "node:crypto";
import { VariantClient, journeyContext, matchRoute, normalizeRoute, fromUserAgent } from "../src/index.ts";

interface Call {
  url: string;
  body: any;
}

function fakeFetch(respond: (call: Call) => { status?: number; body?: unknown } | Promise<never>) {
  const calls: Call[] = [];
  const fn = (async (url: string, init: RequestInit) => {
    const call = { url, body: init.body ? JSON.parse(String(init.body)) : undefined };
    calls.push(call);
    const r = await respond(call);
    return new Response(JSON.stringify(r.body ?? {}), { status: r.status ?? 200 });
  }) as unknown as typeof fetch;
  return { fn, calls };
}

function client(fetch: typeof globalThis.fetch) {
  const errors: Error[] = [];
  const c = new VariantClient({ baseUrl: "http://variant.test", apiKey: "vk_test", fetch, flushIntervalMs: 60_000, onError: (e) => errors.push(e) });
  return { c, errors };
}

const ok = () => ({ body: { accepted: 1, rejected: [], dropped: [] } });

test("a server-side journey sends the app's session id only as a keyed hash", async () => {
  const f = fakeFetch(ok);
  const { c, errors } = client(f.fn);
  const j = c.journey({ sessionKey: "app-session-42", context: { device: "mobile" } });
  j.navigate("/products/:id");
  j.interact("add_to_cart", { position: "hero" });
  j.outcome("checkout", "error", { code: "card_declined" });
  assert.equal(f.calls.length, 0);
  await c.flush();
  assert.deepEqual(errors, []);
  assert.equal(f.calls.length, 1);
  const { url, body } = f.calls[0]!;
  assert.equal(url, "http://variant.test/api/v1/journeys");
  const expected = createHmac("sha256", "vk_test").update("app-session-42").digest("hex");
  assert.deepEqual(body.session, { id: `k_${expected}` });
  assert.ok(!JSON.stringify(body).includes("app-session-42"));
  assert.match(body.page, /^p_[0-9a-f]{32}$/);
  assert.deepEqual(body.context, { device: "mobile" });
  assert.deepEqual(
    body.events.map((e: any) => [e.seq, e.type, e.route ?? e.name, e.status ?? null, e.code ?? null]),
    [
      [0, "navigation", "/products/:id", null, null],
      [1, "interaction", "add_to_cart", null, null],
      [2, "outcome", "checkout", "error", "card_declined"],
    ],
  );
  assert.deepEqual(body.events[1].props, { position: "hero" });

  // The context goes with the first batch only; the page stays the same.
  j.navigate("/checkout");
  await c.flush();
  assert.equal(f.calls[1]!.body.context, undefined);
  assert.equal(f.calls[1]!.body.page, body.page);
  assert.equal(f.calls[1]!.body.events[0].seq, 3);
});

test("each server-side journey is its own page", async () => {
  const f = fakeFetch(ok);
  const { c } = client(f.fn);
  c.journey({ sessionKey: "s1" }).navigate("/");
  c.journey({ sessionKey: "s1" }).navigate("/");
  await c.flush();
  assert.equal(f.calls.length, 2);
  assert.notEqual(f.calls[0]!.body.page, f.calls[1]!.body.page);
  assert.deepEqual(f.calls[0]!.body.session, f.calls[1]!.body.session);
});

test("without a sessionKey a server-side journey keeps to itself", async () => {
  const f = fakeFetch(ok);
  const { c } = client(f.fn);
  c.journey().navigate("/");
  await c.flush();
  assert.match(f.calls[0]!.body.session.id, /^s_[0-9a-f]{32}$/);
});

test("resolve adds exposures to the journey it is given", async () => {
  const f = fakeFetch((call) =>
    call.url.endsWith("/resolve")
      ? {
          body: {
            unitId: "u",
            assignments: {
              hero: { variant: "treatment", payload: null, inExperiment: true, reason: "bucketed" },
              cta: { variant: "control", payload: null, inExperiment: false, reason: "targeting_mismatch" },
            },
            warnings: [],
          },
        }
      : ok(),
  );
  const { c } = client(f.fn);
  const j = c.journey({ sessionKey: "s" });
  await c.resolve({ unitId: "u" }, { journey: j });
  await c.getVariant("hero", { unitId: "u" }, { journey: j, trackImpressions: false });
  await c.flush();
  const journeys = f.calls.filter((x) => x.url.endsWith("/journeys"));
  assert.deepEqual(
    journeys.flatMap((x) => x.body.events.map((e: any) => [e.type, e.variation, e.variant])),
    [["exposure", "hero", "treatment"]],
  );
});

test("a failed batch is retried once with the same page and seqs", async () => {
  let attempt = 0;
  const f = fakeFetch(() => (++attempt === 1 ? Promise.reject(new TypeError("fetch failed")) : ok()));
  const { c, errors } = client(f.fn);
  c.journey({ sessionKey: "s" }).navigate("/");
  await c.flush();
  assert.equal(f.calls.length, 1);
  assert.equal(errors.length, 1);
  await c.flush();
  assert.equal(f.calls.length, 2);
  assert.deepEqual(f.calls[1]!.body, f.calls[0]!.body);
  await c.flush();
  assert.equal(f.calls.length, 2, "nothing left");

  // A server that stays down: one retry, then the batch is dropped.
  const down = fakeFetch(() => ({ status: 503, body: { error: "down" } }));
  const second = client(down.fn);
  second.c.journey({ sessionKey: "s" }).navigate("/");
  for (let i = 0; i < 4; i++) await second.c.flush();
  assert.equal(down.calls.length, 2);
});

test("rejections and dropped fields are reported", async () => {
  const f = fakeFetch(() => ({
    body: { accepted: 0, rejected: [{ index: 0, error: "route looks like personal data" }], dropped: [{ index: null, fields: ["context.utm.source: email"] }] },
  }));
  const { c, errors } = client(f.fn);
  c.journey({ sessionKey: "s" }).navigate("/");
  await c.flush();
  assert.match(errors[0]!.message, /navigation rejected: route looks like personal data/);
  assert.match(errors[1]!.message, /context: dropped context.utm.source/);
});

test("a session outside the service's sample stops sending", async () => {
  const f = fakeFetch(() => ({ body: { accepted: 1, rejected: [], dropped: [], sampled: false } }));
  const { c, errors } = client(f.fn);
  const journey = c.journey({ sessionKey: "s" });
  journey.navigate("/");
  await c.flush();
  journey.interact("buy_click");
  journey.outcome("purchase", "success");
  await c.flush();
  assert.equal(f.calls.length, 1);
  assert.deepEqual(errors, []);
});

test("paths are reduced to templates", () => {
  assert.equal(normalizeRoute("/products/42?ref=mail#top"), "/products/:id");
  assert.equal(normalizeRoute("/users/anna%40example.com/orders"), "/users/:id/orders");
  assert.equal(normalizeRoute("/orders/3f2b8c1e-9a4d-4e2b-8f1a-2c3d4e5f6a7b"), "/orders/:id");
  assert.equal(normalizeRoute("/reset/a8f3k29dm3k2l9x0q7"), "/reset/:id");
  assert.equal(normalizeRoute("/blog/hello-world/"), "/blog/hello-world");
  assert.equal(normalizeRoute("/"), "/");
  assert.equal(matchRoute("/products/new", ["/products/:id", "/products/new"]), "/products/new");
  assert.equal(matchRoute("/products/ember", ["/products/:id", "/products/new"]), "/products/:id");
  assert.equal(matchRoute("/cart/x", ["/cart"]), undefined);
});

test("request context keeps UTM tags and another site's domain, nothing more", () => {
  assert.deepEqual(
    journeyContext({
      url: "https://shop.example/?utm_source=Newsletter&utm_medium=email&utm_campaign=dec-sale&email=anna%40example.com",
      referrer: "https://www.google.com/search?q=mugs",
      userAgent: "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 Version/18.0 Mobile/15E148 Safari/604.1",
      acceptLanguage: "sv-SE,sv;q=0.9,en;q=0.8",
    }),
    {
      device: "mobile",
      os: "iOS",
      browser: "Safari",
      language: "sv",
      utm: { source: "newsletter", medium: "email", campaign: "dec-sale" },
      referrer: "google.com",
    },
  );
  // utm_term and utm_content only when asked for.
  const tagged = "https://shop.example/?utm_source=ads&utm_term=Blue+Mugs&utm_content=hero";
  assert.deepEqual(journeyContext({ url: tagged }), { utm: { source: "ads" } });
  assert.deepEqual(journeyContext({ url: tagged, utmTermAndContent: true }), {
    utm: { source: "ads", term: "blue mugs", content: "hero" },
  });
  // Our own pages as referrer, and no tags: neither is sent.
  assert.deepEqual(journeyContext({ url: "https://shop.example/cart", referrer: "https://shop.example/" }), {});
  assert.deepEqual(fromUserAgent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Chrome/131.0 Safari/537.36 Edg/131.0"), {
    device: "desktop",
    os: "Windows",
    browser: "Edge",
  });
});
