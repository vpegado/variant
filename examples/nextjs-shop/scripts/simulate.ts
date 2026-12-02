/**
 * Simulate shop traffic against Variant so the dashboard has something to show.
 *
 *   node scripts/simulate.ts [visitors=3000] [days=7]
 *
 * Visitors are spread over the last `days` days. Each one resolves both demo
 * variations, then converts with a probability that depends on what it saw,
 * so the dashboard shows real differences between variants.
 */
import { VariantClient } from "@variant/client";

const visitors = Number(process.argv[2] ?? 3000);
const days = Math.min(Number(process.argv[3] ?? 7), 7);

const variant = new VariantClient({
  baseUrl: process.env.VARIANT_URL ?? "http://localhost:8080",
  apiKey: process.env.VARIANT_API_KEY ?? "vk_demo_storefront_key",
  flushIntervalMs: 500,
  maxBatchSize: 400,
  timeoutMs: 5000,
});

// "True" purchase rates the experiment should discover.
const heroRate: Record<string, number> = { control: 0.04, treatment: 0.055, urgency: 0.047 };
const ctaBoost: Record<string, number> = { control: 0, treatment: 0.012 };
const prices = [32, 34, 29];

async function visit(i: number) {
  const unitId = `sim-${Date.now().toString(36)}-${i}`;
  const device = Math.random() < 0.6 ? "desktop" : "mobile";
  // Spread arrivals over the window, ending a little before now.
  const seenAt = Date.now() - 60_000 - Math.random() * (days * 86_400_000 - 600_000);

  // Resolve now but log the impression at the simulated time.
  const r = await variant.resolve(
    { unitId, attributes: { device, country: "SE" } },
    { variations: ["hero-headline", "cta-color"], trackImpressions: false },
  );
  if (r.error) throw r.error;

  let p = 0.04;
  for (const [key, a] of Object.entries(r.assignments)) {
    if (!a.inExperiment) continue;
    variant.trackImpression(unitId, key, { timestamp: seenAt });
    if (key === "hero-headline") p = heroRate[a.variant ?? "control"] ?? p;
    if (key === "cta-color") p += ctaBoost[a.variant ?? "control"] ?? 0;
  }
  const later = Math.min(seenAt + Math.random() * 3_600_000, Date.now());
  if (Math.random() < p) {
    variant.track({ unitId, goal: "purchase", value: prices[i % prices.length], timestamp: later });
  }
  if (Math.random() < 0.08) variant.track({ unitId, goal: "signup", timestamp: later });
}

const started = Date.now();
const concurrency = 16;
let next = 0;
await Promise.all(
  Array.from({ length: concurrency }, async () => {
    while (next < visitors) {
      const i = next++;
      await visit(i);
      if (i > 0 && i % 500 === 0) console.log(`${i} visitors…`);
    }
  }),
);
await variant.close();
console.log(`Simulated ${visitors} visitors over ${days} days in ${((Date.now() - started) / 1000).toFixed(1)} s.`);
