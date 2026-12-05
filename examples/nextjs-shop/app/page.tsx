import { after } from "next/server";
import { variant, FALLBACK } from "@/lib/variant";
import { currentVisitor } from "@/lib/visitor";
import { currentJourney } from "@/lib/journey";
import { PRODUCTS } from "@/lib/products";
import { BuyButton, SignupForm } from "./forms";
import { newVisitor } from "./actions";

const VARIATIONS = ["hero-headline", "cta-color"] as const;

export default async function Home({ searchParams }: { searchParams: Promise<{ device?: string }> }) {
  const { device: deviceParam } = await searchParams;
  const visitor = await currentVisitor(deviceParam);
  const journey = await currentJourney();
  journey.navigate("/");

  // One round trip resolves every experiment on the page and records the
  // impressions; passing the journey adds the variants it got as exposures.
  const result = await variant.resolve(
    { unitId: visitor.unitId, attributes: { device: visitor.device, country: visitor.country } },
    { variations: [...VARIATIONS], journey },
  );
  // Send the journey once the page has gone out.
  after(() => variant.flush());
  // Fully typed from lib/variant-types.ts: no casts, and every field is present.
  const hero = result.assignments["hero-headline"]?.payload ?? FALLBACK["hero-headline"].payload;
  const cta = result.assignments["cta-color"]?.payload ?? FALLBACK["cta-color"].payload;

  return (
    <>
      <header className="nav">
        <span className="brand">Stoneware Studio</span>
        <span className="muted">Free shipping over 60 €</span>
      </header>

      <main>
        <section className="hero">
          {hero.badge && <span className="badge">{hero.badge}</span>}
          <h1>{hero.headline}</h1>
          <p>{hero.sub}</p>
        </section>

        <section className="products">
          {PRODUCTS.map((p) => (
            <article key={p.id} className="product">
              <div className="mug" style={{ background: p.swatch }} aria-hidden />
              <h2>{p.name}</h2>
              <p className="muted">{p.glaze}</p>
              <BuyButton productId={p.id} price={p.price} color={cta.color} label={cta.label} />
            </article>
          ))}
        </section>

        <section className="newsletter">
          <h2>New batches, first</h2>
          <p className="muted">We fire the kiln twice a month. Get a note when fresh mugs are out.</p>
          <SignupForm />
        </section>
      </main>

      <aside className="debug" aria-label="Experiment debug panel">
        <div className="debug-head">
          <strong>Variant debug</strong>
          <span className="muted">
            unit <code>{visitor.unitId.slice(0, 8)}</code> · {visitor.device} · {visitor.country}
          </span>
        </div>
        {result.error ? (
          <p className="warn">Variant unreachable ({result.error.message}). Showing defaults.</p>
        ) : (
          <table>
            <thead>
              <tr><th>Variation</th><th>Variant</th><th>Counted</th><th>Reason</th></tr>
            </thead>
            <tbody>
              {VARIATIONS.map((key) => {
                const a = result.assignments[key];
                return (
                  <tr key={key}>
                    <td><code>{key}</code></td>
                    <td><strong>{a?.variant ?? "–"}</strong></td>
                    <td>{a?.inExperiment ? "yes" : "no"}</td>
                    <td className="muted">{a?.reason ?? "unknown variation"}</td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        )}
        <form action={newVisitor} className="debug-actions">
          <button type="submit" name="device" value="desktop">New desktop visitor</button>
          <button type="submit" name="device" value="mobile">New mobile visitor</button>
        </form>
      </aside>
    </>
  );
}
