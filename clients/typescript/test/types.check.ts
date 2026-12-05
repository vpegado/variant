// Compile-time checks (run by `npm run typecheck:tests`, never executed).
import { VariantClient } from "../src/index.ts";

interface Variations {
  hero: { variant: "control" | "treatment"; payload: { headline: string; badge?: string } };
}
interface Journeys {
  routes: "/" | "/products/:id";
  interactions: {
    "add_to_cart": { position?: "hero" | "grid" };
    "open-filters": {};
  };
  outcomes: {
    "checkout": { code: "card_declined" | "out_of_stock"; props: { giftWrap?: boolean } };
    "signup": { code: never; props: {} };
  };
}
declare const client: VariantClient<Variations>;
declare const typed: VariantClient<Variations, Journeys>;
const ctx = { unitId: "u" };

export async function checks() {
  // With a payload fallback the payload is always present and typed.
  const hero = await client.getVariant("hero", ctx, { fallback: { variant: "control", payload: { headline: "x" } } });
  const headline: string = hero.payload.headline;
  const v: "control" | "treatment" | null = hero.variant;

  // Without one, the payload may be null and must be checked.
  const maybe = await client.getVariant("hero", ctx);
  // @ts-expect-error payload can be null
  maybe.payload.headline;
  maybe.payload?.headline;

  // @ts-expect-error unknown variation key
  await client.getVariant("heroo", ctx);
  // @ts-expect-error unknown variant key in fallback
  await client.getVariant("hero", ctx, { fallback: { variant: "blue", payload: { headline: "x" } } });
  // @ts-expect-error fallback payload must match the schema
  await client.getVariant("hero", ctx, { fallback: { variant: "control", payload: { title: "x" } } });
  // @ts-expect-error typo in a field name
  hero.payload.headlin;

  const all = await client.resolve(ctx, { variations: ["hero"] });
  const badge: string | undefined = all.assignments.hero?.payload.badge;
  // @ts-expect-error unknown variation in resolve
  await client.resolve(ctx, { variations: ["nope"] });

  // Journeys: names, properties and codes come from the generated catalog.
  const j = typed.journey({ sessionKey: "s" });
  j.navigate("/products/:id");
  // @ts-expect-error a concrete path is not a declared route
  j.navigate("/products/42");
  j.interact("add_to_cart", { position: "hero" });
  j.interact("open-filters");
  // @ts-expect-error typo in an interaction name
  j.interact("add_to_crat");
  // @ts-expect-error an undeclared property value
  j.interact("add_to_cart", { position: "sidebar" });
  j.outcome("checkout", "error", { code: "card_declined", props: { giftWrap: true } });
  // @ts-expect-error an undeclared error code
  j.outcome("checkout", "error", { code: "boom" });
  // @ts-expect-error signup has no codes
  j.outcome("signup", "error", { code: "card_declined" });
  // @ts-expect-error not a status
  j.outcome("signup", "failed");
  await typed.getVariant("hero", ctx, { journey: j });

  // An untyped client takes any name.
  client.journey().interact("anything", { a: 1 });

  // An untyped client still works with any key.
  const loose = new VariantClient({ baseUrl: "x", apiKey: "k" });
  const anyPayload = (await loose.getVariant("whatever", ctx)).payload;
  return [headline, v, badge, anyPayload];
}
