// Spec 01, The web bridge: what the page says of each value, in words: rendering for one medium,
// as the CLI's output is for a terminal.

import { balanceFormatted, formatSatPerKvb, formatted, signedFormatted } from "./amount.js";
import type { Problem } from "./api.js";
import type {
  ActivityCheckpoint,
  ActivityClosingType,
  ActivityEntry,
  ActivityKind,
  ActivityPageItem,
  ActivityStatus,
  Channel,
  CloseFundingNeeded,
  CloseMode,
  Failure,
  InvoiceState,
  Msat,
  OnchainPayment,
  OnchainPaymentPreflight,
  OnchainSendState,
  OnchainTierPreflight,
  TierQuote,
  FeePriority,
  PaymentPreflight,
  PaymentState,
  PendingPart,
  RoutingFeeEstimate,
  SatPerKvb,
  SignedSplice,
  Timestamp,
} from "./domain.js";
import type { CloseState } from "./channels.js";
import { type Pending, chosenQuote } from "./onchain_send.js";
import { said } from "./outcome.js";
import type { LnurlContext, SendAllContext } from "./send.js";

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
    case "closing": {
      if (part.unlocks.kind === "at_height") {
        return `${amount}: from closed channel ${part.channel}, locked until block ${part.unlocks.height}`;
      }
      const { held } = part.unlocks;
      if (held === null) {
        return `${amount}: from closed channel ${part.channel}, released and to be swept on chain`;
      }
      switch (held.reason) {
        case "fee_over_limit":
          return `${amount}: still yours, from closed channel ${part.channel}; waiting for lower network fees (estimate ${held.estimate} sat/vB, limit ${held.limit} sat/vB). No action needed; it moves automatically.`;
        case "fee_over_share":
          return `${amount}: still yours, from closed channel ${part.channel}; waiting for lower network fees (single-output sweep fee ${formatted(held.fee)} exceeds ${held.maxShare}% limit). No action needed; it moves automatically.`;
        case "uneconomic":
          return `${amount}: still yours, from closed channel ${part.channel}; too small to move at current fees (single-output sweep fee ${formatted(held.fee)}). It moves if fees fall enough.`;
      }
    }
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

/** Whether the deposit already arriving lets a waiting close broadcast once it confirms. */
export function coveredByUnconfirmed({ min, unconfirmed }: CloseFundingNeeded): boolean {
  return unconfirmed >= min;
}

export function closeFunding(needed: CloseFundingNeeded): string {
  if (coveredByUnconfirmed(needed)) {
    return (
      `A channel close is waiting for your unconfirmed deposit of ${formatted(needed.unconfirmed)} ` +
      "to confirm before it can broadcast."
    );
  }
  const arriving = needed.unconfirmed > 0n ? `; ${formatted(needed.unconfirmed)} is unconfirmed so far` : "";
  return (
    "A channel close needs confirmed on-chain coins to pay its mining fee before it can broadcast. " +
    `Deposit at least ${formatted(needed.min)} (${formatted(needed.recommended)} recommended) ` +
    `to your on-chain wallet${arriving}.`
  );
}

/** What a channel's card says of its close; empty while there is nothing to say. */
export function closeStatus(close: CloseState): string {
  switch (close.kind) {
    case "ambiguous":
      return `${close.message} The close may have started. Refresh and check Channels and Activity before trying again.`;
    case "closed":
      return closedStatus(close);
    case "closing":
      if (close.mode === "force") {
        return "Force-closing; this updates when the node reports it closed.";
      }
      return close.already
        ? "This channel was already closing; following until it closes. " +
            "If your LSP does not come back, use Emergency force-close."
        : "Closing cooperatively with your LSP. This updates when it closes.";
    case "confirming":
    case "idle":
      return "";
    case "submitting":
      return "Asking to close.";
  }
}

/** Whether a cooperative request ended some other way. */
export function escalated(close: CloseState): boolean {
  return close.kind === "closed" && close.asked === "cooperative" && close.type !== null && close.type !== "cooperative";
}

function closedStatus(close: Extract<CloseState, { kind: "closed" }>): string {
  const { type } = close;
  if (type === null) {
    return "Channel closed; Activity says how.";
  }
  const how =
    type === "cooperative"
      ? "Channel closed cooperatively. The funds are spendable once the close confirms."
      : type === "local_force"
        ? "Channel force-closed by this wallet. Its funds stay timelocked until the delay passes."
        : `Channel closed: ${CLOSING[type]}.`;
  return escalated(close) ? `The cooperative close you asked for did not complete. ${how}` : how;
}

/** Plain browser copy for a refused close; daemon syntax like `mode: force` stays off the page. */
export function closeProblem(problem: Problem, mode: CloseMode): string {
  if (mode === "cooperative") {
    switch (problem.type) {
      case "/problems/peer-disconnected":
        return "Your LSP is offline, so the channel cannot close cooperatively right now. Try again once it reconnects, or use Emergency force-close below.";
      case "/problems/splice-starting":
        return "A channel update is starting right now. Try again in a moment, or use Emergency force-close below.";
      case "/problems/splice-unlocked":
        if (problem.splice !== null) {
          const { txid, confirmations } = problem.splice;
          const unit = confirmations === 1 ? "confirmation" : "confirmations";
          return `A channel update (transaction ${txid}, ${confirmations} ${unit}) has not finished confirming yet. Wait for it to confirm, or use Emergency force-close below.`;
        }
        return "A channel update is still in progress. Wait for it to finish, or use Emergency force-close below.";
    }
  }
  return said(problem);
}

const SPEEDS: Record<FeePriority, string> = {
  high: "High · ~10 min",
  low: "Low · ~1 day",
  medium: "Medium · ~1 hour",
};

export function speed(priority: FeePriority): string {
  return SPEEDS[priority];
}

/** Whether the speeds are one and the same, so a choice between them says nothing. */
export function oneSpeed({ allTiersEqual, atMinimum }: OnchainTierPreflight): boolean {
  return allTiersEqual || atMinimum;
}

/** What the lines of one speed's card say under its name. */
export function speedCard(tier: TierQuote, tiers: OnchainTierPreflight, all: boolean): readonly string[] {
  const { outcome, rate } = tier;
  return [
    ...(outcome.kind === "refused"
      ? [outcome.detail]
      : [
          `${formatted(outcome.fee)} · ${formatSatPerKvb(rate)}`,
          ...(all ? [`Send all: ${formatted(outcome.amount)}`] : []),
        ]),
    ...(tier.overLimit ? [`Exceeds your ${formatSatPerKvb(tiers.limit)} limit - use Custom rate to override`] : []),
  ];
}

/** What is said above the speeds: that fees are high or quiet; null where the cards say enough. */
export function speedsNotice(tiers: OnchainTierPreflight): string | null {
  const [low, medium] = tiers.tiers;
  const limit = formatSatPerKvb(tiers.limit);
  if (low.overLimit) {
    return (
      `Network fees are high right now (even Low at ${formatSatPerKvb(low.rate)} exceeds your ${limit} limit). ` +
      "Wait for fees to drop or enter a custom rate to proceed."
    );
  }
  if (medium.overLimit) {
    return (
      `Network fees are high right now (standard speed ${formatSatPerKvb(medium.rate)} exceeds your ${limit} limit). ` +
      "Choose Low or enter a custom rate to proceed."
    );
  }
  if (tiers.atMinimum) {
    return `Network fees are at minimum (${formatSatPerKvb(medium.rate)}).`;
  }
  return tiers.allTiersEqual ? `All speeds are the same right now (${formatSatPerKvb(medium.rate)}).` : null;
}

const SPLICE_OUT_WAIT =
  "While this on-chain send waits to confirm, smaller Lightning payments still work, but you can't request " +
  "larger Lightning payments, or make another on-chain send, until it confirms. New deposits are added after that.";

/** What the payer confirms of an on-chain send, a line each. */
export function onchainConfirmation(pending: Pending, tiers: OnchainTierPreflight): readonly string[] {
  const { base, fee } = pending;
  const quote = chosenQuote(fee, tiers);
  const [, medium] = tiers.tiers;
  const slow =
    fee !== null && (fee.kind === "priority" ? fee.priority === "low" : fee.rate < medium.rate);
  // With one speed there are no cards to say why it cannot be sent.
  const refusal = quote === null && oneSpeed(tiers) && medium.outcome.kind === "refused" ? [medium.outcome.detail] : [];
  return [
    `To ${base.address}.`,
    ...(base.all === true
      ? quote === null
        ? ["Amount: All."]
        : [`Amount: All (${formatted(quote.amount)}).`, ...leftOut(quote)]
      : [`Amount ${formatted(BigInt(base.amount_msat) as Msat)}, and the fee on top.`]),
    ...(quote === null ? [] : [`Est. fee: ~${formatted(quote.fee)} (${formatSatPerKvb(quote.feeRate)}).`]),
    ...refusal,
    tiers.source === "direct"
      ? "Sent from on-chain coins."
      : `Spliced out of the channel${base.all === true ? ", which stays open" : ""}.`,
    ...(tiers.source === "splice_out" ? [SPLICE_OUT_WAIT] : []),
    ...(tiers.source === "splice_out" && slow ? ["Low speed can take up to a day to confirm."] : []),
    ...(quote === null ? [] : belowEstimate(pending, quote)),
    ...(pending.sendAnyway ? ["Sent although an earlier send to this address and amount may still confirm."] : []),
  ];
}

function leftOut({ leftOut }: OnchainPaymentPreflight): readonly string[] {
  const parts =
    leftOut === null
      ? []
      : [
          { amount: leftOut.locked, kind: "locked" },
          { amount: leftOut.unconfirmed, kind: "unconfirmed" },
        ].filter((part) => part.amount > 0n);
  return parts.length === 0
    ? []
    : [`Not included: ${parts.map((part) => `${formatted(part.amount)} ${part.kind}`).join(", ")}.`];
}

// `belowEstimate` can be chosen after the check, on a refused send whose estimate has risen.
function belowEstimate(pending: Pending, { feeRate, estimate }: OnchainPaymentPreflight): readonly string[] {
  if (feeRate < estimate) {
    return [`Below the estimate of ${formatSatPerKvb(estimate)}, so it may take long to confirm.`];
  }
  return pending.belowEstimate ? ["Below the estimate, so it may take long to confirm."] : [];
}

/** What the payer confirms of a checked send, a line each. */
export function preflight(
  read: PaymentPreflight,
  options?: { readonly lnurl?: LnurlContext | null; readonly sendAll?: SendAllContext | null },
): readonly string[] {
  const { quote } = read;
  const lnurl = options?.lnurl ?? null;
  const sendAll = options?.sendAll ?? null;
  const amountLine =
    quote !== null
      ? `Amount ${formatted(quote.amount)}.`
      : sendAll !== null
        ? read.limit === null
          ? "Send all spendable Lightning balance."
          : `Send all spendable Lightning balance (up to ${formatted(read.limit)}).`
        : "The invoice names no amount.";
  const descriptions =
    lnurl !== null
      ? [...new Set([lnurl.description, read.description].filter((each) => each !== ""))].map(
          (each) => `Recipient says: ${each}`,
        )
      : read.description === ""
        ? []
        : [read.description];
  const sendAllFee =
    quote === null && sendAll !== null
      ? [
          sendAll.maxFee === null
            ? "Max fee: daemon default (reserved from balance)."
            : `Max fee ${formatted(sendAll.maxFee)} (reserved from balance).`,
        ]
      : [];
  return [
    ...(lnurl === null ? [] : [`To ${lnurl.target}.`]),
    amountLine,
    ...(lnurl?.clamped
      ? ["The recipient's maximum is lower than your balance, so this sends the most they accept."]
      : []),
    ...descriptions,
    ...(read.expiresAt === null ? [] : [`Payable until ${time(read.expiresAt)}.`]),
    ...(read.attempt === "again" ? ["An earlier send to this invoice failed; paying tries again."] : []),
    ...(quote === null ? sendAllFee : [`Max fee ${formatted(quote.maxFee)}.`]),
    ...(quote?.fit === "over_with_fee"
      ? ["The amount fits what can be sent now only without the full routing-fee limit, so the payment may fail."]
      : []),
  ];
}

export function estimate(read: RoutingFeeEstimate): string {
  switch (read.status) {
    case "estimated":
      return `Est. fee ${formatted(read.fee)}.`;
    case "no_snapshot":
      return "Est. fee not known: no gossip snapshot is applied yet.";
    case "no_usable_channel":
      return "Est. fee not known: no channel is usable.";
    case "route_not_found":
      return read.limit === null
        ? "Est. fee not known: no route was found."
        : `Est. fee not known: no route was found. One payment can carry at most ${formatted(read.limit)} now.`;
  }
}

const KINDS: Record<ActivityKind["kind"], string> = {
  anchor_bump: "Anchor fee bump",
  channel_close: "Channel close",
  ln_receive: "Lightning receive",
  ln_send: "Lightning send",
  onchain_deposit: "On-chain deposit",
  onchain_send: "On-chain send",
  splice_in: "Splice-in",
  unattributed: "Unattributed change",
};

export function activityKind(kind: ActivityKind["kind"]): string {
  return KINDS[kind];
}

const STATUSES: Record<ActivityStatus, string> = { failed: "Failed", pending: "Pending", settled: "Settled" };

export function activityStatus(status: ActivityStatus): string {
  return STATUSES[status];
}

export function delta(entry: ActivityEntry): string {
  return entry.delta === null ? "Amount not yet known" : signedFormatted(entry.delta);
}

/** The fee a row's summary names: always on a send or a close, elsewhere only one above zero. */
export function summaryFee(kind: ActivityKind): string | null {
  switch (kind.kind) {
    case "channel_close":
    case "ln_send":
    case "onchain_send":
      return kind.fee === null ? "fee not known" : `fee ${formatted(kind.fee)}`;
    case "anchor_bump":
    case "ln_receive":
    case "splice_in":
      return kind.fee === null || kind.fee === 0n ? null : `fee ${formatted(kind.fee)}`;
    case "onchain_deposit":
    case "unattributed":
      return null;
  }
}

/** How long before `nowMs` `at` was; a time ahead of this clock reads as just now. */
export function relativeTime(at: Timestamp, nowMs: number): string {
  const seconds = Math.floor(nowMs / 1000) - at;
  if (seconds < 60) {
    return "just now";
  }
  if (seconds < 3600) {
    return `${Math.floor(seconds / 60)}m ago`;
  }
  return seconds < 86_400 ? `${Math.floor(seconds / 3600)}h ago` : `${Math.floor(seconds / 86_400)}d ago`;
}

/** One line of an entry's detail; `copy` marks a value to take whole. */
export interface Line {
  readonly label: string;
  readonly value: string;
  readonly copy: boolean;
}

function line(label: string, value: string): Line {
  return { label, value, copy: false };
}

function copied(label: string, value: string | null): Line[] {
  return value === null ? [line(label, "not known")] : [{ label, value, copy: true }];
}

function amountLine(label: string, amount: Msat | null): Line {
  return line(label, amount === null ? "not known" : formatted(amount));
}

function signedLines(state: OnchainSendState, feeRate: SatPerKvb): Line[] {
  switch (state.kind) {
    case "confirmed":
    case "confirming":
    case "conflicted":
      return [
        ...copied("Transaction", state.txid),
        line("Fee", state.fee === null ? "unknown" : `${formatted(state.fee)} (${formatSatPerKvb(feeRate)})`),
        line("Confirmations", String(state.confirmations)),
      ];
    case "failed":
      return [line("Failure", failure(state.failure))];
    case "negotiating":
      return [];
  }
}

/** What to do about a send below 1 sat/vB that is stuck, or that the LSP aborted. */
export function subOneHint({ feeRate, state }: OnchainPayment): string | null {
  if (feeRate >= 1000) {
    return null;
  }
  if (state.kind === "confirming") {
    return "Sub-1 sat/vB sends may not relay on all nodes. If this does not confirm, bump the fee above 1 sat/vB.";
  }
  return state.kind === "failed" && state.failure.reason === "counterparty_aborted"
    ? "The LSP aborted this splice. If it does not accept sub-1 sat/vB rates, retry at 1 sat/vB or higher."
    : null;
}

/** An on-chain send's own resource; a failed one never says its amount is still to come. */
export function onchainLines(read: OnchainPayment): readonly Line[] {
  const amount = read.amount !== null ? formatted(read.amount) : read.state.kind === "negotiating" ? "Pending" : "Unknown";
  return [
    line("State", read.state.kind),
    ...copied("Address", read.address),
    line("Amount", amount),
    line("Fee rate", `${formatSatPerKvb(read.feeRate)} (estimate ${formatSatPerKvb(read.estimate)})`),
    ...signedLines(read.state, read.feeRate),
    ...copied("On-chain payment", read.id),
  ];
}

const CLOSING: Record<ActivityClosingType, string> = {
  cooperative: "cooperative",
  local_force: "forced by this wallet",
  other: "other",
  remote_force: "forced by the peer",
  revoked: "revoked commitment",
};

function kindLines(kind: ActivityKind): Line[] {
  switch (kind.kind) {
    case "anchor_bump":
      return [
        amountLine("Fee", kind.fee),
        line("State", kind.state),
        line("Confirmations", String(kind.confirmations)),
        ...copied("Transaction", kind.txid),
        ...copied("Channel", kind.channel),
      ];
    case "channel_close": {
      const { close } = kind;
      return [
        amountLine("Fee", kind.fee),
        line("Closing type", CLOSING[close.type]),
        line("State", close.state),
        ...(kind.unlockHeight === null ? [] : [line("Unlocks at block", String(kind.unlockHeight))]),
        line("Claimed", signedFormatted(kind.claimed)),
        ...(close.type === "cooperative" ? [amountLine("Balance before close", close.balance)] : []),
        ...(close.type === "cooperative" && close.state === "settled"
          ? [line("Close loss", close.loss === null ? "not known" : balanceFormatted(close.loss))]
          : []),
        ...copied("Channel", kind.channel),
        ...(kind.funding === null
          ? []
          : [...copied("Funding transaction", kind.funding.txid), line("Funding output", String(kind.funding.vout))]),
      ];
    }
    case "ln_receive":
      return [amountLine("Amount", kind.amount), amountLine("Fee", kind.fee), ...copied("Payment hash", kind.paymentHash)];
    case "ln_send":
      return [
        amountLine("Amount", kind.amount),
        amountLine("Fee", kind.fee),
        ...(kind.failure === null ? [] : [line("Failure", failure(kind.failure))]),
        ...copied("Payment hash", kind.paymentHash),
      ];
    case "onchain_deposit":
      return [
        amountLine("Amount", kind.amount),
        line("State", kind.state),
        line("Confirmations", String(kind.confirmations)),
        ...copied("Transaction", kind.txid),
      ];
    case "onchain_send":
      return [
        amountLine("Amount", kind.amount),
        amountLine("Fee", kind.fee),
        amountLine("Returned to this wallet", kind.returned),
        line("State", kind.state),
        line("Confirmations", String(kind.confirmations)),
        ...copied("Address", kind.address),
        ...copied("Transaction", kind.txid),
        ...copied("On-chain payment", kind.paymentId),
      ];
    case "splice_in":
      return [
        amountLine("Added", kind.added),
        amountLine("Fee", kind.fee),
        line("State", kind.state),
        line("Confirmations", String(kind.confirmations)),
        ...copied("Transaction", kind.txid),
      ];
    case "unattributed":
      return [line("Cause", "a change of the balance that no other entry accounts for")];
  }
}

export function activityLines(entry: ActivityEntry): readonly Line[] {
  return [
    line("Recorded", time(entry.createdAt)),
    line("Status", activityStatus(entry.status)),
    line("Final", entry.finalized ? "yes" : "no"),
    ...kindLines(entry.kind),
    ...copied("Entry", entry.id),
  ];
}

export function activityProblem(item: Extract<ActivityPageItem, { kind: "problem" }>): string {
  const which = item.id === null ? "" : ` ${item.id}`;
  return `Unreadable entry${which}: ${item.title}: ${item.detail}`;
}

export function checkpoint(folded: ActivityCheckpoint): string {
  const entries = folded.count === 1 ? "1 older entry" : `${folded.count} older entries`;
  const opening =
    folded.openingBalance === null ? "" : ` The feed began from ${balanceFormatted(folded.openingBalance)}.`;
  return `${entries} folded, ${signedFormatted(folded.balance)} in all.${opening}`;
}
