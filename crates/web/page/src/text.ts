// Spec 01, The web bridge: what the page says of each value, in words: rendering for one medium,
// as the CLI's output is for a terminal.

import { formatted } from "./amount.js";
import type {
  Channel,
  Failure,
  InvoiceState,
  PaymentState,
  PendingPart,
  SignedSplice,
  Timestamp,
} from "./domain.js";

/** A time as `YYYY-MM-DDTHH:MM:SSZ`, as the API wrote it. */
export function time(at: Timestamp): string {
  return `${new Date(at * 1000).toISOString().slice(0, 19)}Z`;
}

/** When a view of the chain was last synced, or that it has not been yet. */
export function synced(at: Timestamp | null): string {
  return at === null ? "not yet synced" : `as of ${time(at)}`;
}

function depth(confirmations: number): string {
  return confirmations === 1 ? "1 confirmation" : `${confirmations} confirmations`;
}

function splice(signed: SignedSplice | null): string {
  return signed === null ? "negotiating" : `${signed.txid}, ${signed.confirmations === 0 ? "unconfirmed" : depth(signed.confirmations)}`;
}

/** A pending part: its amount, and why it is not spendable yet (spec 03, Balance). */
export function pending(part: PendingPart): string {
  const amount = formatted(part.amount);
  switch (part.reason) {
    case "below_dust":
      return `${amount}: its splice-in would add ${formatted(part.added)}, under the dust limit of ${formatted(part.limit)}`;
    case "below_fee":
      return `${amount}: coins each worth at most their own input fee at ${part.rate} sat/vB`;
    case "closing":
      return part.unlockHeight === null
        ? `${amount}: from closed channel ${part.channel}, released and to be swept on chain`
        : `${amount}: from closed channel ${part.channel}, locked until block ${part.unlockHeight}`;
    case "fee_over_limit":
      return `${amount}: held, as the fee estimate of ${part.estimate} sat/vB is over the limit of ${part.limit} sat/vB`;
    case "fee_over_share":
      return `${amount}: held, as its splice fee of ${formatted(part.fee)} is over ${part.maxShare}% of it`;
    case "incoming_payment":
      return `${amount}: an incoming payment not yet claimed`;
    case "no_channel":
      return `${amount}: confirmed, waiting for a usable channel`;
    case "outgoing":
      return `${amount}: payment ${part.paymentHash}, still in flight; it can time out after block ${part.timeoutHeight}`;
    case "splicing":
      return `${amount}: splicing into the channel (${splice(part.signed)})`;
    case "unconfirmed":
      return `${amount}: unconfirmed on chain (${part.txid})`;
    case "waiting":
      return `${amount}: confirmed, waiting for the next splice-in`;
  }
}

/** Why a payment failed: its reason's code, which is open, and what the LSP withheld. */
export function failure(failed: Failure): string {
  switch (failed.lspFee?.kind) {
    case "overcharged":
      return `${failed.reason}; the LSP withheld ${formatted(failed.lspFee.withheld)} of the ${formatted(failed.lspFee.quoted)} it quoted`;
    case "withheld":
      return `${failed.reason}; the LSP withheld ${formatted(failed.lspFee.withheld)}`;
    case undefined:
      return failed.reason;
  }
}

export function invoiceState(state: InvoiceState): string {
  switch (state.kind) {
    case "expired":
      return "Expired.";
    case "open":
      return state.failure === null ? "Open: not paid yet." : `Open: the last payment failed: ${failure(state.failure)}.`;
    case "paid":
      return `Paid: received ${formatted(state.received)}; the LSP withheld ${formatted(state.withheld)}.`;
  }
}

export function paymentState(state: PaymentState): string {
  switch (state.kind) {
    case "failed":
      return state.failure === null ? "Failed." : `Failed: ${failure(state.failure)}.`;
    case "pending":
      return "Pending.";
    case "succeeded":
      return state.fee === null ? "Succeeded; the fee is not known." : `Succeeded, for a fee of ${formatted(state.fee)}.`;
  }
}

/** A channel's lines: its state and amounts, then how it was funded and what it commits to. */
export function channel(open: Channel): readonly string[] {
  const funding =
    open.funding === null
      ? "Not funded yet."
      : `Funded by ${open.funding.txid}:${open.funding.vout}, ${open.funding.confirmations === null ? "confirmations unknown" : depth(open.funding.confirmations)}.`;
  const kind = [
    open.zeroConf === null ? null : open.zeroConf ? "zero-conf" : "not zero-conf",
    open.commitments === null ? null : `${open.commitments.replace("_", "-")} commitments`,
  ].filter((part) => part !== null);
  return [
    `${open.state[0]?.toUpperCase() ?? ""}${open.state.slice(1)}, with ${open.counterparty}.`,
    `Capacity ${formatted(open.capacity)}: ${formatted(open.spendable)} spendable, ${formatted(open.receivable)} receivable.`,
    funding,
    ...(kind.length === 0 ? [] : [`${kind.join(", ")}.`]),
  ];
}

const EVENTS = new Map<string, string>([
  ["invoice_expired", "Invoice expired"],
  ["invoice_paid", "Invoice paid"],
  ["invoice_payment_failed", "A payment to an invoice failed"],
  ["onchain_payment_bump_failed", "On-chain payment bump failed"],
  ["onchain_payment_confirmed", "On-chain payment confirmed"],
  ["onchain_payment_confirming", "On-chain payment confirming"],
  ["onchain_payment_conflicted", "On-chain payment conflicted"],
  ["onchain_payment_failed", "On-chain payment failed"],
  ["onchain_received", "Received on chain"],
  ["payment_failed", "Payment failed"],
  ["payment_succeeded", "Payment succeeded"],
  ["splice_in_confirmed", "Splice-in confirmed"],
  ["splice_in_failed", "Splice-in failed"],
  ["splice_in_held", "Splice-in held"],
  ["splice_in_started", "Splice-in started"],
]);

/** An event's label, or its name when the page has none for it. */
export function event(name: string): string {
  return EVENTS.get(name) ?? name;
}
