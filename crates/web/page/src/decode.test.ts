// Spec 01, The web bridge: the page's decoders against tender-api's fixtures.

import assert from "node:assert/strict";
import { test } from "node:test";

import * as decode from "./decode.js";
import { DecodeError } from "./decode.js";
import { fixture } from "./fakes.test.js";

function refused(run: () => unknown, kind: decode.DecodeKind, field: string | null = null): void {
  assert.throws(run, (error) => error instanceof DecodeError && error.kind === kind && error.field === field);
}

test("an amount is decimal digits up to u64::MAX, and nothing BigInt alone would take", () => {
  assert.equal(decode.msat("0", "a"), 0n);
  assert.equal(decode.msat("18446744073709551615", "a"), 18_446_744_073_709_551_615n);
  for (const text of ["", " 12 ", "0x10", "-1", "1e3", "18446744073709551616"]) {
    refused(() => decode.msat(text, "a"), "Malformed");
  }
  refused(() => decode.msat(1000, "a"), "Malformed");
});

test("a time is YYYY-MM-DDTHH:MM:SSZ naming a real time in or after 1970", () => {
  assert.equal(decode.timestamp("1970-01-01T00:00:00Z"), 0);
  assert.equal(decode.timestamp("2024-02-29T23:59:59Z"), 1_709_251_199);
  for (const text of [
    "2026-02-29T00:00:00Z",
    "1969-12-31T23:59:59Z",
    "2026-12-22T24:00:00Z",
    "2026-12-22T10:00:60Z",
    "2026-12-22 10:00:00Z",
    "2026-12-22T10:00:00+00:00",
  ]) {
    assert.equal(decode.timestamp(text), null, text);
  }
});

test("every fixture tender-api serializes decodes", () => {
  assert.equal(decode.node(fixture("node")).id.length, 66);
  assert.deepEqual(decode.address(fixture("address")), { address: "bcrt1qfixtureaddress", qr: "bitcoin:BCRT1QFIXTUREADDRESS" });
  const [full, first] = (fixture("balance") as unknown[]).map(decode.balance);
  assert.equal(full?.spendable, 18_446_744_073_709_551_615n);
  assert.equal(full?.parts.length, 16);
  assert.deepEqual(full?.closeNeedsCoins, { min: 546_000n, recommended: 1_200_000n, unconfirmed: 0n });
  assert.equal(first?.closeNeedsCoins, null);
  assert.deepEqual(
    full?.parts.map((part) => part.reason),
    [
      "below_dust",
      "below_fee",
      "closing",
      "closing",
      "closing",
      "closing",
      "closing",
      "fee_over_limit",
      "fee_over_share",
      "incoming_payment",
      "no_channel",
      "outgoing",
      "splicing",
      "splicing",
      "unconfirmed",
      "waiting",
    ],
  );
  assert.deepEqual(
    full?.parts.flatMap((part) => (part.reason === "closing" ? [part.unlocks] : [])),
    [
      { kind: "at_height", height: 144 },
      { kind: "released", held: null },
      { kind: "released", held: { reason: "fee_over_limit", estimate: 50, limit: 25 } },
      { kind: "released", held: { reason: "fee_over_share", fee: 3_019_000n, maxShare: 30 } },
      { kind: "released", held: { reason: "uneconomic", fee: 111_000n } },
    ],
  );
  assert.deepEqual([first?.syncedAt, first?.onchainSyncedAt], [null, null]);
  assert.equal(first?.lightningSyncedAt, decode.timestamp("2026-12-22T10:00:05Z"));
  assert.deepEqual(
    decode.channels(fixture("channels")).map((channel) => [channel.state, channel.commitments, channel.funding !== null]),
    [
      ["closing", "anchors", true],
      ["offline", "other", true],
      ["opening", null, false],
      ["usable", "zero_fee", true],
    ],
  );
  assert.deepEqual(
    (fixture("invoices") as unknown[]).map((item) => decode.invoice(item).state.kind),
    ["expired", "open", "open", "paid"],
  );
  const made = decode.made(fixture("made"));
  assert.deepEqual([made.amount, made.lspFee], [1_000_000n, 10_000n]);
  assert.deepEqual(
    (fixture("lnurl-invoices") as unknown[]).map(decode.lnurlInvoice),
    [
      {
        invoice: "lnbcrt100n1p0testexact",
        paymentHash: "aa".repeat(32),
        amount: 10_000_000n,
        maxRoutingFee: 150_000n,
        clamped: false,
        description: "Coffee at Alice's",
      },
      {
        invoice: "lnbcrt500n1p0testclamped",
        paymentHash: "bb".repeat(32),
        amount: 50_000_000n,
        maxRoutingFee: 550_000n,
        clamped: true,
        description: "",
      },
    ],
  );
  refused(
    () =>
      decode.lnurlInvoice({
        invoice: "",
        payment_hash: "aa".repeat(32),
        amount_msat: "1000",
        max_routing_fee_msat: "500",
        clamped: false,
        description: "",
      }),
    "EmptyField",
    "lnurl_invoice.invoice",
  );
  assert.deepEqual(
    (fixture("payments") as unknown[]).map((item) => decode.payment(item).state),
    [
      { kind: "failed", failure: null },
      { kind: "failed", failure: { reason: "route_not_found", lspFee: null } },
      { kind: "pending" },
      { kind: "succeeded", fee: 12n },
      { kind: "succeeded", fee: null },
    ],
  );
  assert.deepEqual(
    (fixture("preflight") as unknown[]).map(decode.preflight).map((read) => [read.attempt, read.limit, read.quote]),
    [
      ["first", 1_000_000n, { amount: 50_000n, maxFee: 50_500n, fit: "fits" }],
      ["again", 60_000n, { amount: 50_000n, maxFee: 50_500n, fit: "over_with_fee" }],
      ["first", 1_000_000n, null],
      ["first", null, { amount: 50_000n, maxFee: 50_500n, fit: null }],
    ],
  );
  assert.deepEqual((fixture("estimate") as unknown[]).map(decode.estimate), [
    { status: "estimated", fee: 0n, maxFee: 50_500n },
    { status: "estimated", fee: 1_000n, maxFee: 50_500n },
    { status: "no_snapshot", maxFee: 50_500n },
    { status: "no_usable_channel", maxFee: 50_500n },
    { status: "route_not_found", limit: 60_000n, maxFee: 50_500n },
    { status: "route_not_found", limit: null, maxFee: 50_500n },
  ]);
  const events = (fixture("events") as { event: string; data: string }[]).map(({ event, data }) =>
    decode.streamEvent(event, data),
  );
  assert.equal(events.length, 18);
  assert.deepEqual(events[0], {
    kind: "changed",
    name: "channel_closed",
    path: "/channels",
    failure: null,
    held: null,
    bumpId: null,
    closed: { channel: "cc".repeat(32), type: "local_force" },
  });
  assert.deepEqual(
    events.filter((event) => event.kind === "changed" && event.held !== null).map((event) => event.kind === "changed" && event.held?.reason),
    ["fee_over_limit", "fee_over_share"],
  );
});

const EVERY_KIND: Record<decode.DecodeKind, true> = {
  ActivityFailureNotFailed: true,
  ActivityId: true,
  CloseFieldRuledOut: true,
  CloseFundingNotWholeSats: true,
  ConfirmationsWithoutFunding: true,
  EmptyAddress: true,
  EmptyAddressQr: true,
  EmptyFailureReason: true,
  EmptyField: true,
  EmptyNodeId: true,
  EmptyPendingChannelId: true,
  EmptyPendingPaymentHash: true,
  EmptyPendingTxid: true,
  EndedInvoiceWithFailure: true,
  EventMissingClose: true,
  EventMissingFailure: true,
  EventMissingHeld: true,
  EventWithUnexpectedBumpId: true,
  EventWithUnexpectedClose: true,
  EventWithUnexpectedFailure: true,
  EventWithUnexpectedHeld: true,
  FeeEstimateNotOverLimit: true,
  HalfAFunding: true,
  HalfSignedSplice: true,
  InvalidBumpId: true,
  InvalidFeeRate: true,
  InvalidFeeShare: true,
  LockedClosingWithHold: true,
  LspFeeNotBelowAmount: true,
  MadeEnded: true,
  MadeWithoutAmount: true,
  Malformed: true,
  NoLspFee: true,
  NonFailedPaymentWithFailure: true,
  NotHex32: true,
  OnchainConfirmationsNonZero: true,
  OnchainConfirmedZeroConfirmations: true,
  OnchainEmptyAddress: true,
  OnchainFailedMissingFailure: true,
  OnchainInvalidId: true,
  OnchainInvalidRate: true,
  OnchainNonFailedWithFailure: true,
  OnchainSignedMissingConfirmations: true,
  OnchainSignedMissingFee: true,
  OnchainSignedMissingTxid: true,
  OnchainTiersOrder: true,
  OnchainUnsignedWithBumpId: true,
  OnchainUnsignedWithSignedFields: true,
  PaidMissingAmounts: true,
  PendingSumMismatch: true,
  PreflightFitMismatch: true,
  PreflightHalfQuote: true,
  QuotedWithoutWithheld: true,
  SucceededMissingFee: true,
  SyncedAt: true,
  UnpaidWithAmounts: true,
  UnsucceededWithFee: true,
};

test("each invariant's fixture is refused with its own error", () => {
  const decoders: Record<string, (value: unknown) => unknown> = {
    activity: decode.activityPage,
    address: decode.address,
    balance: decode.balance,
    channels: decode.channels,
    closeChannel: decode.closeChannel,
    estimate: decode.estimate,
    event: (value) => {
      const { event, data } = value as { event: string; data: string };
      return decode.streamEvent(event, data);
    },
    invoice: decode.invoice,
    made: decode.made,
    node: decode.node,
    onchainPayment: decode.onchainPayment,
    onchainPreflight: decode.onchainPreflight,
    onchainTiers: decode.onchainTiers,
    payment: decode.payment,
    preflight: decode.preflight,
  };
  const invalid = fixture("invalid") as { kind: decode.DecodeKind; decoder: string; value: unknown; field?: string }[];
  assert.equal(invalid.length, 102);
  assert.deepEqual([...new Set(invalid.map(({ kind }) => kind))].sort(), Object.keys(EVERY_KIND).sort());
  for (const { kind, decoder, value, field } of invalid) {
    const run = decoders[decoder];
    assert.ok(run, decoder);
    refused(() => run(value), kind, field ?? null);
  }
});

test("a close's fixtures decode its channel, peer and requested mode", () => {
  const accepted = { channelId: "c3".repeat(32), counterparty: `02${"dd".repeat(32)}` };
  assert.deepEqual((fixture("close-channel") as unknown[]).map(decode.closeChannel), [
    { ...accepted, requestedMode: "cooperative" },
    { ...accepted, requestedMode: "force" },
  ]);
});

test("a balance whose close waits for coins decodes what it needs and what is arriving", () => {
  const read = decode.balance((fixture("balance") as unknown[])[2]);
  assert.deepEqual(read.closeNeedsCoins, { min: 546_000n, recommended: 1_200_000n, unconfirmed: 1_000_000n });
});

test("an on-chain preflight's fixtures decode its source, fee, rates and the coins left out", () => {
  const read = (fixture("onchain-preflight") as unknown[]).map(decode.onchainPreflight);
  const quoted = { amount: 50_000_000n, fee: 321_000n, feeRate: 12_000, estimate: 10_000 };
  assert.deepEqual(read, [
    { ...quoted, source: "splice_out", leftOut: null },
    { ...quoted, source: "direct", leftOut: null },
    { ...quoted, source: "direct", leftOut: { locked: 5_000_000n, unconfirmed: 0n } },
  ]);
});

test("an on-chain payment's fixtures decode to each state, its amount and its fee", () => {
  const read = (fixture("onchain-payments") as unknown[]).map(decode.onchainPayment);
  assert.deepEqual(
    read.map((each) => [each.amount, each.state]),
    [
      [null, { kind: "negotiating" }],
      [50_000_000n, { kind: "confirming", txid: "dd".repeat(32), fee: null, confirmations: 0 }],
      [50_000_000n, { kind: "confirmed", txid: "dd".repeat(32), fee: 0n, confirmations: 3 }],
      [50_000_000n, { kind: "conflicted", txid: "dd".repeat(32), fee: 1_410_000n, confirmations: 0 }],
      [null, { kind: "failed", failure: { reason: "peer_disconnected", lspFee: null } }],
    ],
  );
  assert.deepEqual([read[0]?.id, read[0]?.feeRate, read[0]?.estimate], ["33".repeat(32), 12_000, 10_000]);
  assert.deepEqual(
    read.map((each) => each.bumpId),
    [null, null, "44".repeat(16), null, null],
  );
});

test("a balance without its sync times has none, as the CLI reads an older daemon's", () => {
  const [full] = fixture("balance") as Record<string, unknown>[];
  const { synced_at: _a, lightning_synced_at: _l, onchain_synced_at: _o, ...older } = full ?? {};
  const read = decode.balance(older);
  assert.deepEqual([read.syncedAt, read.lightningSyncedAt, read.onchainSyncedAt], [null, null, null]);
});

test("a signed amount is digits with an optional minus, within i128", () => {
  assert.equal(decode.signedMsat("-170141183460469231731687303715884105728", "a"), -(2n ** 127n));
  assert.equal(decode.signedMsat("170141183460469231731687303715884105727", "a"), 2n ** 127n - 1n);
  assert.equal(decode.signedMsat("0", "a"), 0n);
  for (const text of ["", "-", "+1", "-0", "01", "1.5", "170141183460469231731687303715884105728"]) {
    refused(() => decode.signedMsat(text, "a"), "Malformed");
  }
  refused(() => decode.signedMsat(-1, "a"), "Malformed");
});

test("the activity fixtures decode to every kind, the problem rows and the checkpoint", () => {
  const [first, last] = (fixture("activity") as unknown[]).map(decode.activityPage);
  const items = [...(first?.entries ?? []), ...(last?.entries ?? [])];
  const entries = items.flatMap((item) => (item.kind === "entry" ? [item.entry] : []));
  assert.deepEqual([...new Set(entries.map((entry) => entry.kind.kind))].sort(), [
    "anchor_bump",
    "channel_close",
    "ln_receive",
    "ln_send",
    "onchain_deposit",
    "onchain_send",
    "splice_in",
    "unattributed",
  ]);
  assert.equal(entries.length, items.length - 2);
  assert.deepEqual(
    items.flatMap((item) => (item.kind === "problem" ? [[item.id, item.title]] : [])),
    [
      ["lr_00", "The activity feed cannot be read"],
      [null, "The activity feed cannot be read"],
    ],
  );
  assert.deepEqual([first?.next, first?.checkpoint, last?.next], ["activity.3132", null, null]);
  assert.deepEqual(last?.checkpoint, {
    openingBalance: 0n,
    balance: -7n,
    count: 50,
    updatedAt: decode.timestamp("2026-12-22T10:00:00Z"),
  });
  const closes = entries.flatMap((entry) => (entry.kind.kind === "channel_close" ? [entry.kind.close] : []));
  assert.deepEqual(closes[0], { type: "cooperative", state: "settled", balance: 1_100_000n, loss: 50_000n });
  assert.deepEqual(closes[1], { type: "local_force", state: "closing" });
});
