"use server";

import { cookies } from "next/headers";
import { redirect } from "next/navigation";
import { variant } from "@/lib/variant";
import { currentVisitor } from "@/lib/visitor";
import { PRODUCTS } from "@/lib/products";
import { UNIT_COOKIE } from "@/lib/unit";

export interface ActionState {
  message: string | null;
}

/** A purchase is the primary goal; its value is the price, so Variant can report revenue per visitor. */
export async function buy(_prev: ActionState, formData: FormData): Promise<ActionState> {
  const product = PRODUCTS.find((p) => p.id === formData.get("productId"));
  if (!product) return { message: "Unknown product." };
  const { unitId } = await currentVisitor();
  variant.track({ unitId, goal: "purchase", value: product.price });
  // Server actions can finish before the batch timer fires: send now.
  await variant.flush();
  return { message: `${product.name} is on its way. Thank you!` };
}

export async function signup(_prev: ActionState, formData: FormData): Promise<ActionState> {
  const email = String(formData.get("email") ?? "");
  if (!email.includes("@")) return { message: "Please enter an email address." };
  const { unitId } = await currentVisitor();
  variant.track({ unitId, goal: "signup" });
  await variant.flush();
  return { message: "You're on the list." };
}

/** Become a brand-new visitor, to see bucketing in action. */
export async function newVisitor(formData: FormData) {
  const store = await cookies();
  store.set(UNIT_COOKIE, crypto.randomUUID(), { path: "/", maxAge: 60 * 60 * 24 * 365, sameSite: "lax", httpOnly: true });
  const device = formData.get("device");
  redirect(device ? `/?device=${device}` : "/");
}
