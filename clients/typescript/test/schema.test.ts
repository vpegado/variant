import { test } from "node:test";
import assert from "node:assert/strict";
import { VariantClient, validatePayload, type PayloadSchemas } from "../src/index.ts";
import { generateTypes } from "../src/codegen.ts";

interface Variations {
  hero: { variant: "control" | "treatment"; payload: { headline: string; badge?: string } };
}
const schemas: PayloadSchemas<Variations> = {
  hero: [
    { key: "headline", type: "string", required: true },
    { key: "badge", type: "string" },
  ],
};
const FALLBACK = { variant: "control" as const, payload: { headline: "Default" } };

function clientReturning(payload: unknown) {
  const errors: Error[] = [];
  const fetch = (async () =>
    new Response(
      JSON.stringify({
        unitId: "u",
        assignments: { hero: { variant: "treatment", payload, inExperiment: true, reason: "bucketed" } },
        warnings: [],
      }),
    )) as unknown as typeof globalThis.fetch;
  const client = new VariantClient<Variations>({
    baseUrl: "http://x",
    apiKey: "k",
    fetch,
    schemas,
    onError: (e) => errors.push(e),
  });
  return { client, errors };
}

test("validatePayload", () => {
  assert.deepEqual(validatePayload(schemas.hero!, { headline: "Hi" }), []);
  assert.deepEqual(validatePayload(schemas.hero!, { headline: "Hi", extra: 1 }), []);
  assert.deepEqual(validatePayload(schemas.hero!, { badge: 3 }), ['"headline" is missing', '"badge" should be a string']);
  assert.deepEqual(validatePayload(schemas.hero!, null), ["payload is not an object"]);
  assert.deepEqual(validatePayload([], "anything"), []);
  assert.deepEqual(validatePayload([{ key: "n", type: "number", default: 1 }], {}), ['"n" is missing']);
  const color = [{ key: "bg", type: "color" }] as const;
  assert.deepEqual(validatePayload(color, { bg: "#1f2937" }), []);
  assert.deepEqual(validatePayload(color, { bg: "red" }), ['"bg" should be a color']);
});

test("matching payloads pass through", async () => {
  const { client, errors } = clientReturning({ headline: "New", badge: "Hot" });
  const hero = await client.getVariant("hero", { unitId: "u" }, { fallback: FALLBACK });
  assert.equal(hero.variant, "treatment");
  assert.equal(hero.payload.headline, "New");
  assert.equal(errors.length, 0);
});

test("a payload that drifted from the schema is replaced by the fallback", async () => {
  const { client, errors } = clientReturning({ title: "renamed field" });
  const hero = await client.getVariant("hero", { unitId: "u" }, { fallback: FALLBACK });
  assert.deepEqual(hero, { variant: "control", payload: { headline: "Default" }, inExperiment: false, reason: "error" });
  assert.match(errors[0]!.message, /does not match its schema: "headline" is missing/);

  const result = await client.resolve({ unitId: "u" });
  assert.equal(result.assignments.hero, undefined);
  assert.match(result.warnings[0]!, /regenerate types/);
});

test("generateTypes", () => {
  const code = generateTypes(
    [
      {
        key: "hero-headline",
        status: "running",
        payloadSchema: [
          { key: "headline", type: "string", required: true, description: "Main heading" },
          { key: "label", type: "string", default: "Buy" },
          { key: "badge", type: "string" },
          { key: "meta", type: "json" },
          { key: "accent", type: "color", default: "#ea580c" },
          { key: "max-items", type: "number", required: true },
        ],
        variants: [
          { key: "control", weight: 1, isControl: true, payload: {} },
          { key: "treatment", weight: 1, isControl: false, payload: {} },
        ],
      },
      { key: "free", status: "draft", payloadSchema: [], variants: [{ key: "a", weight: 1, isControl: true, payload: null }] },
    ],
  );
  assert.match(code, /"hero-headline": \{\n    variant: "control" \| "treatment";/);
  assert.match(code, /\/\*\* Main heading. \*\/\n      headline: string;/);
  assert.match(code, /\/\*\* Default: "Buy". \*\/\n      label: string;/);
  assert.ok(!code.includes("running"), "status is not part of the output, so --check stays stable");
  assert.match(code, /label: string;/, "a field with a default is always present");
  assert.match(code, /badge\?: string;/);
  assert.match(code, /meta\?: unknown;/);
  assert.match(code, /accent: string;/, "colors are #rrggbb strings");
  assert.match(code, /"max-items": number;/);
  assert.match(code, /"free": \{\n    variant: "a";\n    payload: unknown;/);
  assert.match(code, /\{ key: "label", type: "string", default: "Buy" \},/);
  assert.ok(!code.includes('"free": ['), "no runtime schema for free-form variations");
  // Sorted by key so regeneration is stable.
  assert.ok(code.indexOf('"free"') < code.indexOf('"hero-headline"'));
});

test("generateTypes matches the shared fixture (also checked by the server's generator)", async () => {
  const { readFile } = await import("node:fs/promises");
  const dir = new URL("./fixtures/", import.meta.url);
  const input = JSON.parse(await readFile(new URL("types.input.json", dir), "utf8"));
  const expected = await readFile(new URL("types.expected.ts.txt", dir), "utf8");
  assert.equal(generateTypes(input), expected);
});

test("generateTypes writes the journey catalog like the server's generator", async () => {
  const { readFile } = await import("node:fs/promises");
  const dir = new URL("./fixtures/", import.meta.url);
  const catalog = JSON.parse(await readFile(new URL("journeys.input.json", dir), "utf8"));
  const expected = await readFile(new URL("journeys.expected.ts.txt", dir), "utf8");
  const code = generateTypes([], catalog);
  assert.equal(code.slice(code.indexOf("\nexport interface Journeys")), expected);
  // Without a catalog nothing is added.
  assert.ok(!generateTypes([]).includes("Journeys"));
});
