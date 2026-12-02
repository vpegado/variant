import "server-only";
import { cookies, headers } from "next/headers";
import { UNIT_COOKIE, UNIT_HEADER } from "@/lib/unit";

export interface Visitor {
  unitId: string;
  device: "desktop" | "mobile";
  country: string;
}

/** The current visitor's unit id and the context attributes we send to Variant. */
export async function currentVisitor(deviceOverride?: string): Promise<Visitor> {
  const [cookieStore, headerStore] = await Promise.all([cookies(), headers()]);
  const unitId = cookieStore.get(UNIT_COOKIE)?.value ?? headerStore.get(UNIT_HEADER) ?? "anonymous";
  const ua = headerStore.get("user-agent") ?? "";
  const detected = /Mobi|Android|iPhone/i.test(ua) ? "mobile" : "desktop";
  const device = deviceOverride === "mobile" || deviceOverride === "desktop" ? deviceOverride : detected;
  // Behind a CDN you would read a geo header; default to Sweden for the demo.
  const country = headerStore.get("x-vercel-ip-country") ?? "SE";
  return { unitId, device, country };
}
