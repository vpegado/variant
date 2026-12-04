// The TypeScript engine against test/fixtures/engine.json, whose expected
// values are computed by the Rust engine (server/src/engine.rs). A unit must
// land in the same variant whichever of the two answers.

import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { bucket, decide, matches, valueToString, type Attributes, type Condition, type Json, type VariationConfig } from "../src/engine.ts";

interface Fixture {
  buckets: { salt: string; purpose: string; unitId: string; expected: number }[];
  strings: { value: Json; expected: string }[];
  conditions: { condition: Condition; actual?: Json; expected: boolean }[];
  decisions: {
    variation: VariationConfig;
    cases: {
      unitId: string;
      attributes?: Attributes;
      sticky?: number;
      expected: { variant: string | null; inExperiment: boolean; reason: string };
    }[];
  }[];
}

const fixture = JSON.parse(readFileSync(new URL("./fixtures/engine.json", import.meta.url), "utf8")) as Fixture;

test("buckets are the same as the Rust engine's", () => {
  for (const c of fixture.buckets) {
    assert.equal(bucket(c.salt, c.purpose, c.unitId), c.expected, `${c.salt}:${c.purpose}:${c.unitId}`);
  }
});

test("values print as serde_json prints them", () => {
  for (const c of fixture.strings) {
    assert.equal(valueToString(c.value), c.expected, JSON.stringify(c.value));
  }
});

test("targeting conditions agree with the Rust engine", () => {
  for (const c of fixture.conditions) {
    const actual = "actual" in c ? c.actual : undefined;
    assert.equal(
      matches(c.condition, actual),
      c.expected,
      `${c.condition.op} ${JSON.stringify(c.condition.value)} against ${"actual" in c ? JSON.stringify(c.actual) : "(missing)"}`,
    );
  }
});

test("decisions agree with the Rust engine", () => {
  let n = 0;
  for (const group of fixture.decisions) {
    for (const c of group.cases) {
      const d = decide(group.variation, c.unitId, c.attributes ?? {}, c.sticky ?? null);
      assert.deepEqual(
        { variant: d.variant?.key ?? null, inExperiment: d.inExperiment, reason: d.reason },
        c.expected,
        `${group.variation.key} / ${c.unitId}`,
      );
      n++;
    }
  }
  assert.ok(n > 100);
});
