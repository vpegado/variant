import { test } from "node:test";
import assert from "node:assert/strict";
import { VariantClient, type VariantClientOptions } from "../src/index.ts";

interface Call {
  url: string;
  headers: Record<string, string>;
  body: any;
}

function fakeFetch(respond: (call: Call) => { status?: number; body?: unknown } | Promise<never>) {
  const calls: Call[] = [];
  const fn = (async (url: string, init: RequestInit) => {
    const call = { url, headers: init.headers as Record<string, string>, body: JSON.parse(String(init.body)) };
    calls.push(call);
    const r = await respond(call);
    return new Response(JSON.stringify(r.body ?? {}), { status: r.status ?? 200 });
  }) as unknown as typeof fetch;
  return { fn, calls };
}

function client(fetch: typeof globalThis.fetch, extra: Partial<VariantClientOptions> = {}) {
  const errors: Error[] = [];
  const c = new VariantClient({
    baseUrl: "http://variant.test/",
    apiKey: "vk_test",
    fetch,
    onError: (e) => errors.push(e),
    ...extra,
  });
  return { c, errors };
}

const assignment = { variant: "treatment", payload: { color: "orange" }, inExperiment: true, reason: "bucketed" };

test("getVariant posts context and returns the assignment", async () => {
  const f = fakeFetch(() => ({ body: { unitId: "u1", assignments: { cta: assignment }, warnings: [] } }));
  const { c } = client(f.fn);
  const a = await c.getVariant("cta", { unitId: "u1", attributes: { device: "desktop" } });
  assert.equal(a.variant, "treatment");
  assert.equal(a.payload.color, "orange");
  const [call] = f.calls;
  assert.equal(call!.url, "http://variant.test/api/v1/resolve");
  assert.equal(call!.headers.authorization, "Bearer vk_test");
  assert.deepEqual(call!.body, {
    unitId: "u1",
    attributes: { device: "desktop" },
    variations: ["cta"],
    trackImpressions: true,
  });
});

test("getVariant falls back when the service fails", async () => {
  const f = fakeFetch(() => ({ status: 500, body: { error: "boom" } }));
  const { c, errors } = client(f.fn);
  const a = await c.getVariant("cta", { unitId: "u1" }, { fallback: "control" });
  assert.deepEqual(a, { variant: "control", payload: null, inExperiment: false, reason: "error" });
  assert.match(errors[0]!.message, /boom/);
});

test("resolve times out instead of hanging", async () => {
  const hang = ((_: string, init: RequestInit) =>
    new Promise((_, reject) => init.signal!.addEventListener("abort", () => reject(new Error("aborted"))))) as typeof fetch;
  const { c } = client(hang, { timeoutMs: 20 });
  const r = await c.resolve({ unitId: "u" });
  assert.match(r.error!.message, /timed out/);
  assert.deepEqual(r.assignments, {});
});

test("server warnings are reported", async () => {
  const f = fakeFetch(() => ({ body: { unitId: "u", assignments: {}, warnings: ["unknown variation \"x\""] } }));
  const { c, errors } = client(f.fn);
  await c.resolve({ unitId: "u" }, { variations: ["x"] });
  assert.match(errors[0]!.message, /unknown variation/);
});

test("track batches events until flush", async () => {
  const f = fakeFetch(() => ({ body: { accepted: 2, recorded: 2, rejected: [] } }));
  const { c } = client(f.fn, { flushIntervalMs: 60_000 });
  c.track({ unitId: "u1", goal: "purchase", value: 10 });
  c.trackImpression("u1", "cta");
  assert.equal(f.calls.length, 0);
  await c.flush();
  assert.equal(f.calls.length, 1);
  const events = f.calls[0]!.body.events;
  assert.equal(events.length, 2);
  assert.equal(events[0].type, "conversion");
  assert.equal(events[0].goal, "purchase");
  assert.equal(events[1].type, "impression");
  assert.equal(typeof events[0].timestamp, "number");
  await c.flush();
  assert.equal(f.calls.length, 1, "nothing left to send");
});

test("flushes automatically at maxBatchSize", async () => {
  const f = fakeFetch(() => ({ body: { rejected: [] } }));
  const { c } = client(f.fn, { maxBatchSize: 2, flushIntervalMs: 60_000 });
  c.track({ unitId: "a", goal: "g" });
  c.track({ unitId: "b", goal: "g" });
  await c.close();
  assert.equal(f.calls.length, 1);
  assert.equal(f.calls[0]!.body.events.length, 2);
});

test("network errors are retried once, bad requests are not", async () => {
  let attempt = 0;
  const f = fakeFetch(() => {
    attempt++;
    return attempt === 1 ? Promise.reject(new TypeError("fetch failed")) : { body: { rejected: [] } };
  });
  const { c, errors } = client(f.fn, { flushIntervalMs: 60_000 });
  c.track({ unitId: "u", goal: "g" });
  await c.flush();
  await c.flush();
  assert.equal(f.calls.length, 2);
  assert.equal(errors.length, 1);

  const bad = fakeFetch(() => ({ status: 400, body: { error: "invalid" } }));
  const second = client(bad.fn, { flushIntervalMs: 60_000 });
  second.c.track({ unitId: "u", goal: "g" });
  await second.c.flush();
  await second.c.flush();
  assert.equal(bad.calls.length, 1);
});

test("rejected events are surfaced", async () => {
  const f = fakeFetch(() => ({ body: { rejected: [{ index: 0, error: "resolve it first" }] } }));
  const { c, errors } = client(f.fn, { flushIntervalMs: 0 });
  c.trackImpression("u", "cta");
  await c.flush();
  assert.match(errors[0]!.message, /impression rejected: resolve it first/);
});

test("track validates input", () => {
  const { c, errors } = client(fakeFetch(() => ({})).fn);
  c.track({ unitId: "", goal: "x" });
  assert.equal(errors.length, 1);
});
