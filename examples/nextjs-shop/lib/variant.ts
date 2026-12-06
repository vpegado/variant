import "server-only";
import { VariantClient, type Fallback } from "@vpegado/variant-client";
import { payloadSchemas, type Journeys, type Variations } from "./variant-types";

const globalForVariant = globalThis as unknown as { variant?: VariantClient<Variations, Journeys> };

/**
 * One client per server process. The API key stays on the server: pages
 * resolve variants during rendering and server actions report conversions.
 *
 * `Variations`, `payloadSchemas` and `Journeys` are generated from the
 * dashboard with `npm run types`, so variation keys, variant keys, payload
 * fields and journey events are type-checked, and payloads that drift from
 * the schema fall back safely.
 */
export const variant =
  globalForVariant.variant ??
  new VariantClient<Variations, Journeys>({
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
