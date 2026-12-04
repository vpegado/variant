// Variant resolution: targeting, overrides, traffic allocation and
// deterministic weighted bucketing. A port of server/src/engine.rs, which
// must stay identical: test/fixtures/engine.json is computed by the Rust
// engine and test/engine.test.ts checks this one against it. Pure logic.

import { createHash } from "node:crypto";

/** Attribute name that always refers to the unit id passed to resolve. */
export const UNIT_ID_ATTRIBUTE = "unitId";

export type Status = "draft" | "running" | "paused" | "completed";

export type Op =
  | "eq" | "neq" | "in" | "not_in" | "contains" | "starts_with"
  | "gt" | "gte" | "lt" | "lte" | "exists" | "not_exists";

export type Json = null | boolean | number | string | Json[] | { [key: string]: Json };

export interface Condition {
  attribute: string;
  op: Op;
  value?: Json;
}

export interface VariantConfig {
  id: number;
  key: string;
  weight: number;
  isControl: boolean;
  /** Defaults already applied by the server. */
  payload: Json;
}

export interface OverrideConfig {
  attribute: string;
  value: string;
  variantId: number;
}

/** A variation as the server's edge configuration endpoint serves it. */
export interface VariationConfig {
  id: number;
  key: string;
  status: Status;
  trafficPercent: number;
  targeting: Condition[];
  salt: string;
  winnerVariantId: number | null;
  variants: VariantConfig[];
  overrides: OverrideConfig[];
  payloadSchema: Json[];
}

export type Reason =
  | "override" | "not_running" | "completed" | "targeting_mismatch"
  | "traffic_excluded" | "sticky" | "bucketed" | "no_variants";

export interface Decision {
  variant: VariantConfig | null;
  /** Only units in the experiment count towards impressions and conversions. */
  inExperiment: boolean;
  reason: Reason;
}

export type Attributes = Record<string, Json>;

function variantById(v: VariationConfig, id: number): VariantConfig | null {
  return v.variants.find((x) => x.id === id) ?? null;
}

/** The variant served to units that are not part of the experiment. */
export function fallback(v: VariationConfig): VariantConfig | null {
  return v.variants.find((x) => x.isControl) ?? v.variants[0] ?? null;
}

/**
 * Decide which variant `unitId` sees. `stickyVariantId` is the variant the
 * unit was assigned to earlier; running experiments keep units in it.
 */
export function decide(
  variation: VariationConfig,
  unitId: string,
  attributes: Attributes,
  stickyVariantId: number | null,
): Decision {
  // Present-but-null is distinct from missing, as in the Rust engine.
  const lookup = (name: string): Json | undefined =>
    name === UNIT_ID_ATTRIBUTE
      ? unitId
      : Object.hasOwn(attributes, name) ? attributes[name] : undefined;

  for (const o of variation.overrides) {
    const actual = lookup(o.attribute);
    if (actual === undefined || valueToString(actual) !== o.value) continue;
    const v = variantById(variation, o.variantId);
    if (v) return { variant: v, inExperiment: false, reason: "override" };
  }

  const outside = (reason: Reason): Decision => ({
    variant: fallback(variation),
    inExperiment: false,
    reason,
  });

  switch (variation.status) {
    case "draft":
    case "paused":
      return outside("not_running");
    case "completed": {
      const winner = variation.winnerVariantId === null ? null : variantById(variation, variation.winnerVariantId);
      return { variant: winner ?? fallback(variation), inExperiment: false, reason: "completed" };
    }
    case "running":
      break;
  }

  if (!variation.targeting.every((c) => matches(c, lookup(c.attribute)))) {
    return outside("targeting_mismatch");
  }

  const sticky = stickyVariantId === null ? null : variantById(variation, stickyVariantId);
  if (sticky) return { variant: sticky, inExperiment: true, reason: "sticky" };

  const traffic = Math.min(variation.trafficPercent, 100) / 100;
  if (bucket(variation.salt, "traffic", unitId) >= traffic) {
    return outside("traffic_excluded");
  }

  const picked = pickWeighted(variation.variants, bucket(variation.salt, "variant", unitId));
  return picked
    ? { variant: picked, inExperiment: true, reason: "bucketed" }
    : outside("no_variants");
}

/** Deterministic number in [0, 1) for a unit: the top 53 bits of a sha256. */
export function bucket(salt: string, purpose: string, unitId: string): number {
  const digest = createHash("sha256").update(`${salt}:${purpose}:${unitId}`, "utf8").digest();
  const first = new DataView(digest.buffer, digest.byteOffset, 8).getBigUint64(0);
  return Number(first >> 11n) / 2 ** 53;
}

function pickWeighted(variants: VariantConfig[], point: number): VariantConfig | null {
  const total = variants.reduce((sum, v) => sum + v.weight, 0);
  if (total === 0) return null;
  const target = point * total;
  let cumulative = 0;
  for (const v of variants) {
    if (v.weight <= 0) continue;
    cumulative += v.weight;
    if (target < cumulative) return v;
  }
  return variants.findLast((v) => v.weight > 0) ?? null;
}

/** Evaluate a targeting condition against the attribute's value (undefined: not given). */
export function matches(condition: Condition, given: Json | undefined): boolean {
  const actual = given === undefined || given === null ? undefined : given;
  const expected: Json = condition.value ?? null;
  switch (condition.op) {
    case "exists":
      return actual !== undefined;
    case "not_exists":
      return actual === undefined;
    case "neq":
      return actual === undefined || !looseEq(actual, expected);
    case "not_in":
      return actual === undefined || !list(expected).some((e) => looseEq(actual, e));
  }
  if (actual === undefined) return false;
  switch (condition.op) {
    case "eq":
      return looseEq(actual, expected);
    case "in":
      return list(expected).some((e) => looseEq(actual, e));
    case "contains":
      return Array.isArray(actual)
        ? actual.some((i) => looseEq(i, expected))
        : valueToString(actual).includes(valueToString(expected));
    case "starts_with":
      return valueToString(actual).startsWith(valueToString(expected));
    case "gt":
    case "gte":
    case "lt":
    case "lte": {
      const x = asNumber(actual);
      const y = asNumber(expected);
      let ord: number;
      if (x !== null && y !== null) {
        if (Number.isNaN(x) || Number.isNaN(y)) return false;
        ord = x < y ? -1 : x > y ? 1 : 0;
      } else {
        ord = compareCodePoints(valueToString(actual), valueToString(expected));
      }
      switch (condition.op) {
        case "gt": return ord > 0;
        case "gte": return ord >= 0;
        case "lt": return ord < 0;
        default: return ord <= 0;
      }
    }
    default:
      return false;
  }
}

function list(value: Json): Json[] {
  if (Array.isArray(value)) return value;
  // Allow "SE, NO, DK" as a convenience.
  if (typeof value === "string") return value.split(",").map((p) => p.trim());
  return [value];
}

// Rust's f64 grammar: no hex, no empty string, no "Infinity" spelled other
// than inf/infinity in any case, digits on at least one side of the point.
const RUST_FLOAT = /^[+-]?(?:inf|infinity|nan|(?:\d+\.?\d*|\.\d+)(?:e[+-]?\d+)?)$/i;

function asNumber(v: Json): number | null {
  if (typeof v === "number") return v;
  if (typeof v !== "string") return null;
  const s = v.trim();
  if (!RUST_FLOAT.test(s)) return null;
  const body = s.replace(/^[+-]/, "").toLowerCase();
  const sign = s.startsWith("-") ? -1 : 1;
  if (body === "inf" || body === "infinity") return sign * Infinity;
  if (body === "nan") return NaN;
  return Number(s);
}

function looseEq(a: Json, b: Json): boolean {
  const x = asNumber(a);
  const y = asNumber(b);
  if (x !== null && y !== null) return x === y;
  return valueToString(a) === valueToString(b);
}

/** Order strings by code point, as Rust orders them (by UTF-8 bytes). */
export function compareCodePoints(a: string, b: string): number {
  const x = [...a];
  const y = [...b];
  for (let i = 0; i < Math.min(x.length, y.length); i++) {
    const d = x[i]!.codePointAt(0)! - y[i]!.codePointAt(0)!;
    if (d !== 0) return d;
  }
  return x.length - y.length;
}

/** Render a JSON value as the Rust engine does (serde_json's formatting). */
export function valueToString(v: Json): string {
  if (typeof v === "string") return v;
  if (v === null) return "";
  return toRustJson(v);
}

function toRustJson(v: Json): string {
  if (typeof v === "number") return formatNumber(v);
  if (Array.isArray(v)) return `[${v.map(toRustJson).join(",")}]`;
  if (v !== null && typeof v === "object") {
    return `{${Object.entries(v).map(([k, x]) => `${JSON.stringify(k)}:${toRustJson(x)}`).join(",")}}`;
  }
  return JSON.stringify(v);
}

/**
 * serde_json prints integers as integers and floats in ryu's shortest form.
 * JSON numbers lose that distinction in JavaScript, so whole numbers within
 * the safe range print as integers ("5", where Rust would print a literal
 * 5.0 as "5.0"); everything else follows ryu's layout.
 */
function formatNumber(n: number): string {
  if (!Number.isFinite(n)) return "null";
  if (Number.isInteger(n) && Math.abs(n) <= Number.MAX_SAFE_INTEGER) return String(n === 0 ? 0 : n);
  // Shortest round-trip digits and exponent: d.ddde±x.
  const [mantissa, exp] = Math.abs(n).toExponential().split("e") as [string, string];
  const digits = mantissa.replace(".", "");
  const length = digits.length;
  const kk = Number(exp) + 1; // 10^(kk-1) <= |n| < 10^kk
  const k = kk - length;
  const sign = n < 0 ? "-" : "";
  let out: string;
  if (k >= 0 && kk <= 16) {
    out = `${digits}${"0".repeat(k)}.0`;
  } else if (kk > 0 && kk <= 16) {
    out = `${digits.slice(0, kk)}.${digits.slice(kk)}`;
  } else if (kk > -5 && kk <= 0) {
    out = `0.${"0".repeat(-kk)}${digits}`;
  } else {
    const e = kk - 1;
    const rest = length > 1 ? `.${digits.slice(1)}` : "";
    out = `${digits[0]}${rest}e${e < 0 ? "-" : "+"}${Math.abs(e)}`;
  }
  return sign + out;
}
