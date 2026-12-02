"use client";

import { useActionState } from "react";
import { buy, signup, type ActionState } from "./actions";

const initial: ActionState = { message: null };

export function BuyButton({ productId, price, color, label }: { productId: string; price: number; color: string; label: string }) {
  const [state, action, pending] = useActionState(buy, initial);
  return (
    <form action={action} className="buy">
      <input type="hidden" name="productId" value={productId} />
      <button type="submit" disabled={pending} style={{ background: color }}>
        {pending ? "Adding…" : `${label} · ${price} €`}
      </button>
      {state.message && <p className="toast" role="status">{state.message}</p>}
    </form>
  );
}

export function SignupForm() {
  const [state, action, pending] = useActionState(signup, initial);
  return (
    <form action={action} className="signup">
      <input type="email" name="email" placeholder="you@example.com" required aria-label="Email" />
      <button type="submit" disabled={pending}>{pending ? "…" : "Join the kiln list"}</button>
      {state.message && <p className="toast" role="status">{state.message}</p>}
    </form>
  );
}
