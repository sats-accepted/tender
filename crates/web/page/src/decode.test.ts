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
  assert.equal(full?.parts.length, 13);
  assert.deepEqual(
    full?.parts.map((part) => part.reason),
    [
      "below_dust",
      "below_fee",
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
    (fixture("payments") as unknown[]).map((item) => decode.payment(item).state),
    [
      { kind: "failed", failure: null },
      { kind: "failed", failure: { reason: "route_not_found", lspFee: null } },
      { kind: "pending" },
      { kind: "succeeded", fee: 12n },
      { kind: "succeeded", fee: null },
    ],
  );
  const events = (fixture("events") as { event: string; data: string }[]).map(({ event, data }) =>
    decode.streamEvent(event, data),
  );
  assert.equal(events.length, 12);
  assert.deepEqual(
    events.filter((event) => event.kind === "changed" && event.held !== null).map((event) => event.kind === "changed" && event.held?.reason),
    ["fee_over_limit", "fee_over_share"],
  );
});

const EVERY_KIND: Record<decode.DecodeKind, true> = {
  ConfirmationsWithoutFunding: true,
  EmptyAddress: true,
  EmptyAddressQr: true,
  EmptyFailureReason: true,
  EmptyNodeId: true,
  EmptyPendingChannelId: true,
  EmptyPendingPaymentHash: true,
  EmptyPendingTxid: true,
  EndedInvoiceWithFailure: true,
  EventMissingFailure: true,
  EventMissingHeld: true,
  EventWithUnexpectedFailure: true,
  EventWithUnexpectedHeld: true,
  HalfAFunding: true,
  HalfSignedSplice: true,
  InvalidFeeRate: true,
  InvalidFeeShare: true,
  LspFeeNotBelowAmount: true,
  MadeEnded: true,
  MadeWithoutAmount: true,
  Malformed: true,
  NoLspFee: true,
  NonFailedPaymentWithFailure: true,
  PaidMissingAmounts: true,
  PendingSumMismatch: true,
  QuotedWithoutWithheld: true,
  SucceededMissingFee: true,
  SyncedAt: true,
  UnpaidWithAmounts: true,
  UnsucceededWithFee: true,
};

test("each invariant's fixture is refused with its own error", () => {
  const decoders: Record<string, (value: unknown) => unknown> = {
    address: decode.address,
    balance: decode.balance,
    channels: decode.channels,
    event: (value) => {
      const { event, data } = value as { event: string; data: string };
      return decode.streamEvent(event, data);
    },
    invoice: decode.invoice,
    made: decode.made,
    node: decode.node,
    payment: decode.payment,
  };
  const invalid = fixture("invalid") as { kind: decode.DecodeKind; decoder: string; value: unknown; field?: string }[];
  assert.equal(invalid.length, 36);
  assert.deepEqual([...new Set(invalid.map(({ kind }) => kind))].sort(), Object.keys(EVERY_KIND).sort());
  for (const { kind, decoder, value, field } of invalid) {
    const run = decoders[decoder];
    assert.ok(run, decoder);
    refused(() => run(value), kind, field ?? null);
  }
});

test("a balance without its sync times has none, as the CLI reads an older daemon's", () => {
  const [full] = fixture("balance") as Record<string, unknown>[];
  const { synced_at: _a, lightning_synced_at: _l, onchain_synced_at: _o, ...older } = full ?? {};
  const read = decode.balance(older);
  assert.deepEqual([read.syncedAt, read.lightningSyncedAt, read.onchainSyncedAt], [null, null, null]);
});
