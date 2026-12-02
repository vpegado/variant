import { NextResponse, type NextRequest } from "next/server";
import { UNIT_COOKIE, UNIT_HEADER } from "./lib/unit";


/**
 * Give every visitor a stable, anonymous unit id. Variant buckets by this id,
 * so a visitor keeps seeing the same variant across page loads.
 */
export function proxy(request: NextRequest) {
  const existing = request.cookies.get(UNIT_COOKIE)?.value;
  if (existing) return NextResponse.next();

  const unitId = crypto.randomUUID();
  // Forward the id to this render (the cookie only arrives on the next request).
  const headers = new Headers(request.headers);
  headers.set(UNIT_HEADER, unitId);
  const response = NextResponse.next({ request: { headers } });
  response.cookies.set(UNIT_COOKIE, unitId, { path: "/", maxAge: 60 * 60 * 24 * 365, sameSite: "lax", httpOnly: true });
  return response;
}

export const config = {
  matcher: ["/((?!_next/static|_next/image|favicon.ico).*)"],
};
