/**
 * Simulate shop traffic against Variant so the dashboard has something to show.
 *
 *   node scripts/simulate.ts [visitors=3000] [days=7]
 *
 * Visitors are spread over the last `days` days. Each one resolves both demo
 * variations, then converts with a probability that depends on what it saw,
 * so the dashboard shows real differences between variants.
 *
 * Each visit is also a journey (recorded now: journeys keep server time):
 * landing on the shop from a campaign or another site, clicking Buy, and
 * purchases and signups that succeed or fail (Oat is sold out; some emails
 * are mistyped).
 */
import { VariantClient, journeyContext } from "@vpegado/variant-client";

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
const products = ["ember", "fjord", "oat"] as const;
const agents = {
  desktop: "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_1) AppleWebKit/605.1.15 Version/18.1 Safari/605.1.15",
  mobile: "Mozilla/5.0 (Linux; Android 15; Pixel 9) AppleWebKit/537.36 Chrome/131.0 Mobile Safari/537.36",
};
const arrivals = [
  { weight: 5, url: "https://shop.example/" },
  { weight: 2, url: "https://shop.example/", referrer: "https://www.google.com/" },
  { weight: 2, url: "https://shop.example/?utm_source=newsletter&utm_medium=email&utm_campaign=dec-firing" },
  { weight: 1, url: "https://shop.example/?utm_source=instagram&utm_medium=social&utm_campaign=mug-week" },
];
const arrivalWeights = arrivals.reduce((n, a) => n + a.weight, 0);

function pick<T>(items: readonly T[]): T {
  return items[Math.floor(Math.random() * items.length)]!;
}

function arrival() {
  let r = Math.random() * arrivalWeights;
  return arrivals.find((a) => (r -= a.weight) < 0) ?? arrivals[0]!;
}

async function visit(i: number) {
  const unitId = `sim-${Date.now().toString(36)}-${i}`;
  const device = Math.random() < 0.6 ? "desktop" : "mobile";
  // Spread arrivals over the window, ending a little before now.
  const seenAt = Date.now() - 60_000 - Math.random() * (days * 86_400_000 - 600_000);

  const from = arrival();
  const journey = variant.journey({
    sessionKey: `sim-visit-${Date.now().toString(36)}-${i}`,
    context: journeyContext({ url: from.url, referrer: from.referrer, userAgent: agents[device], acceptLanguage: pick(["sv-SE", "en-GB", "de-DE"]) }),
  });
  journey.navigate("/");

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
    journey.expose(key, a.variant!);
    if (key === "hero-headline") p = heroRate[a.variant ?? "control"] ?? p;
    if (key === "cta-color") p += ctaBoost[a.variant ?? "control"] ?? 0;
  }
  const later = Math.min(seenAt + Math.random() * 3_600_000, Date.now());
  if (Math.random() < p) {
    const product = products[i % 2]!; // Oat is sold out
    journey.interact("buy_click", { product });
    variant.track({ unitId, goal: "purchase", value: prices[i % 2], timestamp: later });
    journey.outcome("purchase", "success", { props: { product } });
  } else if (Math.random() < 0.03) {
    journey.interact("buy_click", { product: "oat" });
    journey.outcome("purchase", "error", { code: "out_of_stock", props: { product: "oat" } });
  } else if (Math.random() < 0.05) {
    // Clicked, then left before paying.
    journey.interact("buy_click", { product: pick(products) });
  }
  if (Math.random() < 0.08) {
    variant.track({ unitId, goal: "signup", timestamp: later });
    journey.outcome("signup", "success");
  } else if (Math.random() < 0.01) {
    journey.outcome("signup", "error", { code: "invalid_email" });
  }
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
