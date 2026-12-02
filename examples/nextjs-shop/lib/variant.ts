import "server-only";
import { VariantClient, type Fallback } from "@variant/client";
import { payloadSchemas, type Variations } from "./variant-types";

const globalForVariant = globalThis as unknown as { variant?: VariantClient<Variations> };

/**
 * One client per server process. The API key stays on the server: pages
 * resolve variants during rendering and server actions report conversions.
 *
 * `Variations` and `payloadSchemas` are generated from the dashboard with
 * `npm run types`, so variation keys, variant keys and payload fields are
 * type-checked, and payloads that drift from the schema fall back safely.
 */
export const variant =
  globalForVariant.variant ??
  new VariantClient<Variations>({
    baseUrl: process.env.VARIANT_URL ?? "http://localhost:8080",
    apiKey: process.env.VARIANT_API_KEY ?? "missing-api-key",
    timeoutMs: 800,
    schemas: payloadSchemas,
  });

if (process.env.NODE_ENV !== "production") globalForVariant.variant = variant;

/** What visitors see when Variant is unreachable: the control experience. */
export const FALLBACK: { [K in keyof Variations]: Fallback<Variations[K]> } = {
  "hero-headline": {
    variant: "control",
    payload: { headline: "Handmade ceramic mugs", sub: "Thrown, glazed and fired in our studio." },
  },
  "cta-color": { variant: "control", payload: { color: "#1f2937", label: "Buy" } },
};
