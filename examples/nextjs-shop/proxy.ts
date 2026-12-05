import { NextResponse, type NextRequest } from "next/server";
import { UNIT_COOKIE, UNIT_HEADER, URL_HEADER, VISIT_COOKIE, VISIT_HEADER } from "./lib/unit";

/**
 * Give every visitor:
 *
 * - a stable, anonymous unit id: Variant buckets by it, so a visitor keeps
 *   their variant across page loads;
 * - a visit id, in a cookie that ends with the browser session: the shop's
 *   own session, which journeys use (only as a keyed hash) to join the page
 *   loads of one visit. Variant ends a journey session after 30 minutes
 *   without activity, so a long-lived browser session still makes several.
 *
 * The request URL is passed on so pages can read UTM tags from it.
 */
export function proxy(request: NextRequest) {
  const headers = new Headers(request.headers);
  headers.set(URL_HEADER, request.nextUrl.href);
  // New ids are forwarded to this render too: the cookie only arrives on the next request.
  const unitId = request.cookies.get(UNIT_COOKIE)?.value;
  const visitId = request.cookies.get(VISIT_COOKIE)?.value;
  const newUnit = unitId ? undefined : crypto.randomUUID();
  const newVisit = visitId ? undefined : crypto.randomUUID();
  if (newUnit) headers.set(UNIT_HEADER, newUnit);
  if (newVisit) headers.set(VISIT_HEADER, newVisit);

  const response = NextResponse.next({ request: { headers } });
  if (newUnit) {
    response.cookies.set(UNIT_COOKIE, newUnit, { path: "/", maxAge: 60 * 60 * 24 * 365, sameSite: "lax", httpOnly: true });
  }
  if (newVisit) {
    // No maxAge: a session cookie.
    response.cookies.set(VISIT_COOKIE, newVisit, { path: "/", sameSite: "lax", httpOnly: true });
  }
  return response;
}

export const config = {
  matcher: ["/((?!_next/static|_next/image|favicon.ico).*)"],
};
