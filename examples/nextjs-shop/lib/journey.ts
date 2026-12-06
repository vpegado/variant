import "server-only";
import { cookies, headers } from "next/headers";
import { journeyContext } from "@vpegado/variant-client";
import { variant } from "./variant";
import { URL_HEADER, VISIT_COOKIE, VISIT_HEADER } from "./unit";

/**
 * This request's journey. Its session key is the shop's visit cookie, sent
 * only as a keyed hash; its context is coarse (device class, language, the
 * landing page's UTM tags, the referring site's domain). Nothing in it
 * identifies the visitor, and it is never linked to their unit id.
 *
 * Send it with `after(() => variant.flush())` in pages, or
 * `await variant.flush()` in server actions.
 */
export async function currentJourney() {
  const [cookieStore, headerStore] = await Promise.all([cookies(), headers()]);
  const visit = cookieStore.get(VISIT_COOKIE)?.value ?? headerStore.get(VISIT_HEADER) ?? undefined;
  return variant.journey({
    sessionKey: visit,
    context: journeyContext({
      url: headerStore.get(URL_HEADER) ?? undefined,
      referrer: headerStore.get("referer"),
      userAgent: headerStore.get("user-agent"),
      acceptLanguage: headerStore.get("accept-language"),
    }),
  });
}
