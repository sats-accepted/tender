// Spec 01, The web bridge: amounts as the page shows them, and as its receive form takes them.

import type { Msat, SatPerKvb, SignedMsat } from "./domain.js";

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

/** The least fee rate of a send on chain, 0.1 sat/vB (spec 03, Fee rate). */
export const MIN_SAT_PER_KVB = 100;

/**
 * A fee rate typed in sat/vB with at most three decimals, as sat/kvB; null for anything else
 * and below `MIN_SAT_PER_KVB`. No float is made of the text.
 */
export function decimalRate(text: string): SatPerKvb | null {
  const match = /^([0-9]+)(?:\.([0-9]{1,3}))?$/.exec(text);
  if (match === null) {
    return null;
  }
  const rate = BigInt(`${match[1]}${(match[2] ?? "").padEnd(3, "0")}`);
  return rate >= BigInt(MIN_SAT_PER_KVB) && rate <= BigInt(Number.MAX_SAFE_INTEGER)
    ? (Number(rate) as SatPerKvb)
    : null;
}

/** Exact sat/vB with no trailing zeros: `0.1 sat/vB`, `15 sat/vB`. */
export function formatSatPerKvb(rate: SatPerKvb): string {
  const rest = rate % 1000;
  const whole = (rate - rest) / 1000;
  return rest === 0 ? `${whole} sat/vB` : `${whole}.${rest.toString().padStart(3, "0").replace(/0+$/, "")} sat/vB`;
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
