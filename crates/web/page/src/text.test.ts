// Spec 01, The web bridge: what the page says of each value.

import assert from "node:assert/strict";
import { test } from "node:test";

import type { Channel, Msat, PendingPart, SatPerVb, SharePercent, Timestamp } from "./domain.js";
import { EVENT_NAMES } from "./event-names.js";
import * as text from "./text.js";

const sat = (whole: number): Msat => (BigInt(whole) * 1000n) as Msat;
const TXID = "cd".repeat(32);

test("a time reads as the API wrote it, and a null sync time as not yet synced", () => {
  assert.equal(text.time(0 as Timestamp), "1970-01-01T00:00:00Z");
  assert.equal(text.synced(1_766_400_000 as Timestamp), "as of 2025-12-22T10:40:00Z");
  assert.equal(text.synced(null), "not yet synced");
});

test("each pending part says its amount and why it is not spendable yet", () => {
  const parts: [PendingPart, string][] = [
    [{ reason: "below_dust", amount: sat(766), added: sat(545), limit: sat(546) }, "766 sat: its splice-in would add 545 sat, under the dust limit of 546 sat"],
    [{ reason: "below_fee", amount: sat(69), rate: 2 as SatPerVb }, "69 sat: coins each worth at most their own input fee at 2 sat/vB"],
    [{ reason: "closing", amount: sat(8), channel: "cc", unlockHeight: 144 }, "8 sat: from closed channel cc, locked until block 144"],
    [{ reason: "closing", amount: sat(8), channel: "cc", unlockHeight: null }, "8 sat: from closed channel cc, released and to be swept on chain"],
    [
      { reason: "fee_over_limit", amount: sat(100), estimate: 26 as SatPerVb, limit: 25 as SatPerVb },
      "100 sat: held, as the fee estimate of 26 sat/vB is over the limit of 25 sat/vB",
    ],
    [
      { reason: "fee_over_share", amount: sat(1449), fee: sat(435), maxShare: 30 as SharePercent },
      "1449 sat: held, as its splice fee of 435 sat is over 30% of it",
    ],
    [{ reason: "incoming_payment", amount: sat(5) }, "5 sat: an incoming payment not yet claimed"],
    [{ reason: "no_channel", amount: sat(7) }, "7 sat: confirmed, waiting for a usable channel"],
    [{ reason: "outgoing", amount: sat(6), paymentHash: "ee", timeoutHeight: 344 }, "6 sat: payment ee, still in flight; it can time out after block 344"],
    [{ reason: "splicing", amount: sat(9), signed: null }, "9 sat: splicing into the channel (negotiating)"],
    [{ reason: "splicing", amount: sat(9), signed: { txid: TXID, confirmations: 0 } }, `9 sat: splicing into the channel (${TXID}, unconfirmed)`],
    [{ reason: "splicing", amount: sat(9), signed: { txid: TXID, confirmations: 1 } }, `9 sat: splicing into the channel (${TXID}, 1 confirmation)`],
    [{ reason: "splicing", amount: sat(9), signed: { txid: TXID, confirmations: 2 } }, `9 sat: splicing into the channel (${TXID}, 2 confirmations)`],
    [{ reason: "unconfirmed", amount: sat(3), txid: TXID }, `3 sat: unconfirmed on chain (${TXID})`],
    [{ reason: "waiting", amount: sat(4) }, "4 sat: confirmed, waiting for the next splice-in"],
  ];
  for (const [part, said] of parts) {
    assert.equal(text.pending(part), said);
  }
});

test("a failure is its reason's code, with what the LSP withheld, and an overcharge with what it quoted", () => {
  assert.equal(text.failure({ reason: "route_not_found", lspFee: null }), "route_not_found");
  assert.equal(
    text.failure({ reason: "lsp_fee_withheld", lspFee: { kind: "withheld", withheld: sat(2) } }),
    "lsp_fee_withheld; the LSP withheld 2 sat",
  );
  assert.equal(
    text.failure({ reason: "lsp_overcharged", lspFee: { kind: "overcharged", withheld: sat(3), quoted: sat(2) } }),
    "lsp_overcharged; the LSP withheld 3 sat of the 2 sat it quoted",
  );
});

test("an invoice's and a payment's states read as what they are", () => {
  assert.equal(text.invoiceState({ kind: "expired" }), "Expired.");
  assert.equal(text.invoiceState({ kind: "open", failure: null }), "Open: not paid yet.");
  assert.equal(
    text.invoiceState({ kind: "open", failure: { reason: "x", lspFee: null } }),
    "Open: the last payment failed: x.",
  );
  assert.equal(
    text.invoiceState({ kind: "paid", received: sat(9), withheld: sat(1) }),
    "Paid: received 9 sat; the LSP withheld 1 sat.",
  );
  assert.equal(text.paymentState({ kind: "failed", failure: null }), "Failed.");
  assert.equal(text.paymentState({ kind: "failed", failure: { reason: "x", lspFee: null } }), "Failed: x.");
  assert.equal(text.paymentState({ kind: "pending" }), "Pending.");
  assert.equal(text.paymentState({ kind: "succeeded", fee: null }), "Succeeded; the fee is not known.");
  assert.equal(text.paymentState({ kind: "succeeded", fee: sat(1) }), "Succeeded, for a fee of 1 sat.");
});

test("a channel reads as its state, amounts, funding and kind, leaving out what the daemon does not say", () => {
  const open: Channel = {
    id: "ch",
    counterparty: "02ab",
    state: "usable",
    capacity: sat(100),
    spendable: sat(60),
    receivable: sat(30),
    funding: { txid: TXID, vout: 1, confirmations: 3 },
    zeroConf: true,
    commitments: "zero_fee",
  };
  assert.deepEqual(text.channel(open), [
    "Usable, with 02ab.",
    "Capacity 100 sat: 60 sat spendable, 30 sat receivable.",
    `Funded by ${TXID}:1, 3 confirmations.`,
    "zero-conf, zero-fee commitments.",
  ]);
  assert.deepEqual(text.channel({ ...open, state: "opening", funding: null, zeroConf: null, commitments: null }), [
    "Opening, with 02ab.",
    "Capacity 100 sat: 60 sat spendable, 30 sat receivable.",
    "Not funded yet.",
  ]);
  assert.equal(
    text.channel({ ...open, funding: { txid: TXID, vout: 0, confirmations: null } })[2],
    `Funded by ${TXID}:0, confirmations unknown.`,
  );
  assert.equal(
    text.channel({ ...open, funding: { txid: TXID, vout: 0, confirmations: 0 } })[2],
    `Funded by ${TXID}:0, 0 confirmations.`,
  );
  assert.equal(
    text.channel({ ...open, funding: { txid: TXID, vout: 0, confirmations: 1 } })[2],
    `Funded by ${TXID}:0, 1 confirmation.`,
  );
});

test("every event but lagged has its own label, and a name without one shows as itself", () => {
  const labels: Record<Exclude<(typeof EVENT_NAMES)[number], "lagged">, string> = {
    invoice_expired: "Invoice expired",
    invoice_paid: "Invoice paid",
    invoice_payment_failed: "A payment to an invoice failed",
    onchain_payment_bump_failed: "On-chain payment bump failed",
    onchain_payment_confirmed: "On-chain payment confirmed",
    onchain_payment_confirming: "On-chain payment confirming",
    onchain_payment_conflicted: "On-chain payment conflicted",
    onchain_payment_failed: "On-chain payment failed",
    onchain_received: "Received on chain",
    payment_failed: "Payment failed",
    payment_succeeded: "Payment succeeded",
    splice_in_confirmed: "Splice-in confirmed",
    splice_in_failed: "Splice-in failed",
    splice_in_held: "Splice-in held",
    splice_in_started: "Splice-in started",
  };
  for (const [name, label] of Object.entries(labels)) {
    assert.equal(text.event(name), label, name);
  }
  assert.equal(text.event("unknown_event"), "unknown_event");
});
