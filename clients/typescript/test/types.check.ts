// Compile-time checks (run by `npm run typecheck:tests`, never executed).
import { VariantClient } from "../src/index.ts";

interface Variations {
  hero: { variant: "control" | "treatment"; payload: { headline: string; badge?: string } };
}
declare const client: VariantClient<Variations>;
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

  // An untyped client still works with any key.
  const loose = new VariantClient({ baseUrl: "x", apiKey: "k" });
  const anyPayload = (await loose.getVariant("whatever", ctx)).payload;
  return [headline, v, badge, anyPayload];
}
