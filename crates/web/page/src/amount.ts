// Spec 01, The web bridge: amounts as the page shows them, and as its receive form takes them.

import type { Msat, SignedMsat } from "./domain.js";

const U64_MAX = 18_446_744_073_709_551_615n;
/** The most whole sats whose millisatoshis a `u64` holds. */
export const MAX_SATS = U64_MAX / 1000n;

export type SatsRefusal = "empty" | "notWholeSats" | "tooLarge";

export type Sats = { readonly kind: "ok"; readonly amount: Msat } | { readonly kind: "refused"; readonly reason: SatsRefusal };

/** Whole sats typed as decimal digits, as millisatoshis: no sign, fraction, space or exponent. */
export function sats(text: string): Sats {
  if (text === "") {
    return { kind: "refused", reason: "empty" };
  }
  if (!/^[0-9]+$/.test(text)) {
    return { kind: "refused", reason: "notWholeSats" };
  }
  const whole = BigInt(text);
  return whole > MAX_SATS
    ? { kind: "refused", reason: "tooLarge" }
    : { kind: "ok", amount: (whole * 1000n) as Msat };
}

/** A named on-chain fee rate: whole sat/vB, at least 1, as decimal digits; null for anything else. */
export function wholeRate(text: string): number | null {
  const rate = Number(text);
  return /^[0-9]+$/.test(text) && Number.isSafeInteger(rate) && rate >= 1 ? rate : null;
}

/** Sats, with any millisatoshis after the point and no trailing zeros: `1.5 sat`, `0.001 sat`. */
export function formatted(amount: Msat): string {
  return magnitude(amount);
}

function magnitude(amount: bigint): string {
  const whole = amount / 1000n;
  const rest = amount % 1000n;
  return rest === 0n ? `${whole} sat` : `${whole}.${rest.toString().padStart(3, "0").replace(/0+$/, "")} sat`;
}

/** As `formatted`, with `-` before a negative amount and nothing before another. */
export function balanceFormatted(amount: SignedMsat): string {
  return amount < 0n ? `-${magnitude(-amount)}` : magnitude(amount);
}

/** A change: `+100 sat`, `-100 sat`, `0 sat`. */
export function signedFormatted(amount: SignedMsat): string {
  return amount > 0n ? `+${magnitude(amount)}` : balanceFormatted(amount);
}
