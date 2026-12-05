#!/usr/bin/env node
/**
 * variant-types: generate TypeScript types for a service's variations and journey catalog.
 *
 *   variant-types --out src/variant-types.ts [--url http://localhost:8080] [--key vk_…]
 *
 * --url and --key default to the VARIANT_URL and VARIANT_API_KEY environment variables.
 * Use --check in CI to fail when the generated file is out of date.
 */
import { readFile, writeFile } from "node:fs/promises";
import { parseArgs } from "node:util";
import { VariantClient } from "./index.ts";
import { generateTypes } from "./codegen.ts";

const { values } = parseArgs({
  options: {
    url: { type: "string", default: process.env.VARIANT_URL ?? "http://localhost:8080" },
    key: { type: "string", default: process.env.VARIANT_API_KEY },
    out: { type: "string" },
    check: { type: "boolean", default: false },
    help: { type: "boolean", short: "h", default: false },
  },
});

if (values.help || !values.key) {
  console.error("Usage: variant-types --out <file.ts> [--url <server>] [--key <api key>] [--check]");
  console.error("       (--url and --key default to VARIANT_URL and VARIANT_API_KEY)");
  process.exit(values.help ? 0 : 2);
}

const client = new VariantClient({ baseUrl: values.url!, apiKey: values.key, onError: () => {} });
let code: string;
try {
  const [variations, journeys] = await Promise.all([client.listVariations(), client.listJourneyCatalog()]);
  code = generateTypes(variations, journeys);
} catch (e) {
  console.error(`variant-types: could not list variations from ${values.url}: ${(e as Error).message}`);
  process.exit(1);
}

if (!values.out) {
  process.stdout.write(code);
} else if (values.check) {
  const existing = await readFile(values.out, "utf8").catch(() => "");
  if (existing !== code) {
    console.error(`variant-types: ${values.out} is out of date; rerun variant-types --out ${values.out}`);
    process.exit(1);
  }
  console.log(`${values.out} is up to date.`);
} else {
  await writeFile(values.out, code);
  console.log(`Wrote ${values.out}.`);
}
