// Spec 01, The web bridge: what the page says of each value.

import assert from "node:assert/strict";
import { test } from "node:test";

import * as decode from "./decode.js";
import type {
  ActivityEntry,
  ActivityKind,
  Channel,
  Msat,
  OnchainTierPreflight as Tiers,
  PendingPart,
  SatPerKvb,
  SatPerVb,
  SharePercent,
  SignedMsat,
  Timestamp,
} from "./domain.js";
import { fixture } from "./fakes.test.js";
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
    [
      { reason: "closing", amount: sat(8), channel: "cc", unlocks: { kind: "at_height", height: 144 } },
      "8 sat: from closed channel cc, locked until block 144",
    ],
    [
      { reason: "closing", amount: sat(8), channel: "cc", unlocks: { kind: "released", held: null } },
      "8 sat: from closed channel cc, released and to be swept on chain",
    ],
    [
      {
        reason: "closing",
        amount: sat(40_000),
        channel: "cc",
        unlocks: { kind: "released", held: { reason: "fee_over_limit", estimate: 40 as SatPerVb, limit: 25 as SatPerVb } },
      },
      "40000 sat: still yours, from closed channel cc; waiting for lower network fees (estimate 40 sat/vB, limit 25 sat/vB). No action needed; it moves automatically.",
    ],
    [
      {
        reason: "closing",
        amount: sat(4_000),
        channel: "cc",
        unlocks: { kind: "released", held: { reason: "fee_over_share", fee: sat(1_500), maxShare: 30 as SharePercent } },
      },
      "4000 sat: still yours, from closed channel cc; waiting for lower network fees (single-output sweep fee 1500 sat exceeds 30% limit). No action needed; it moves automatically.",
    ],
    [
      {
        reason: "closing",
        amount: sat(400),
        channel: "cc",
        unlocks: { kind: "released", held: { reason: "uneconomic", fee: sat(500) } },
      },
      "400 sat: still yours, from closed channel cc; too small to move at current fees (single-output sweep fee 500 sat). It moves if fees fall enough.",
    ],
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

const items = (fixture("activity") as unknown[]).flatMap((page) => decode.activityPage(page).entries);
const entries = items.flatMap((item) => (item.kind === "entry" ? [item.entry] : []));

function entry(id: string): ActivityEntry {
  const found = entries.find((each) => each.id === id);
  assert.ok(found, id);
  return found;
}

/** An entry's detail as `label: value`, a value to copy marked. */
function lines(id: string): string[] {
  return text.activityLines(entry(id)).map((line) => `${line.label}: ${line.value}${line.copy ? " [copy]" : ""}`);
}

test("a send's and a close's fee is always said, a zero one as 0 sat, and others' only above zero", () => {
  const said = (id: string): string | null => text.summaryFee(entry(id).kind);
  assert.equal(said("ls_03"), "fee 0 sat");
  assert.equal(said("ls_02"), "fee 0.012 sat");
  assert.equal(said("ls_01"), "fee not known");
  assert.equal(said("os_01"), "fee not known");
  assert.equal(said("os_02"), "fee 100 sat");
  assert.equal(said("cc_02"), "fee not known");
  const zero = (kind: ActivityKind): string | null => text.summaryFee({ ...kind, fee: 0n as Msat } as ActivityKind);
  assert.equal(zero(entry("os_02").kind), "fee 0 sat");
  assert.equal(zero(entry("cc_01").kind), "fee 0 sat");
  assert.equal(zero(entry("si_01").kind), null);
  assert.equal(zero(entry("ab_02").kind), null);
  assert.equal(said("lr_01"), null);
  assert.equal(said("lr_02"), "fee 10 sat");
  assert.equal(said("ab_01"), null);
  assert.equal(said("od_01"), null);
  assert.equal(said("un_01"), null);
  assert.ok(lines("ls_03").includes("Fee: 0 sat"));
  assert.ok(lines("ls_01").includes("Fee: not known"));
});

test("a change not yet known says so, and a known one its sign", () => {
  assert.equal(text.delta(entry("os_01")), "Amount not yet known");
  assert.equal(text.delta(entry("os_02")), "-1100 sat");
  assert.equal(text.delta(entry("lr_01")), "+1000 sat");
  assert.equal(text.delta({ ...entry("un_01"), delta: 0n as SignedMsat }), "0 sat");
});

test("each kind and status has its label", () => {
  assert.deepEqual([...new Set(entries.map((each) => text.activityKind(each.kind.kind)))], [
    "Anchor fee bump",
    "Channel close",
    "Lightning receive",
    "Lightning send",
    "On-chain deposit",
    "On-chain send",
    "Splice-in",
    "Unattributed change",
  ]);
  assert.deepEqual((["failed", "pending", "settled"] as const).map(text.activityStatus), ["Failed", "Pending", "Settled"]);
});

test("a time reads as how long ago it was, and one ahead of this clock as just now", () => {
  const at = 1_000_000 as Timestamp;
  const after = (seconds: number): string => text.relativeTime(at, (at + seconds) * 1000);
  assert.deepEqual(
    [-86_400, 0, 59, 60, 3599, 3600, 86_399, 86_400, 3 * 86_400].map(after),
    ["just now", "just now", "just now", "1m ago", "59m ago", "1h ago", "23h ago", "1d ago", "3d ago"],
  );
});

test("each kind's detail names what it records, with its ids to copy", () => {
  const hex = (pair: string): string => pair.repeat(32);
  const common = (status: string, final: string): string[] => [
    "Recorded: 2026-12-22T10:00:00Z",
    `Status: ${status}`,
    `Final: ${final}`,
  ];
  assert.deepEqual(lines("ab_02"), [
    ...common("Settled", "yes"),
    "Fee: 500 sat",
    "State: confirmed",
    "Confirmations: 6",
    `Transaction: ${hex("a2")} [copy]`,
    `Channel: ${hex("cc")} [copy]`,
    "Entry: ab_02 [copy]",
  ]);
  assert.deepEqual(lines("cc_01"), [
    ...common("Settled", "yes"),
    "Fee: 150 sat",
    "Closing type: cooperative",
    "State: settled",
    "Claimed: +900 sat",
    "Balance before close: 1100 sat",
    "Close loss: 50 sat",
    `Channel: ${hex("cc")} [copy]`,
    `Funding transaction: ${hex("ee")} [copy]`,
    "Funding output: 1",
    "Entry: cc_01 [copy]",
  ]);
  assert.deepEqual(lines("cc_02"), [
    ...common("Pending", "no"),
    "Fee: not known",
    "Closing type: forced by this wallet",
    "State: closing",
    "Unlocks at block: 344",
    "Claimed: 0 sat",
    `Channel: ${hex("dd")} [copy]`,
    "Entry: cc_02 [copy]",
  ]);
  assert.deepEqual(lines("lr_02").slice(3, -1), ["Amount: 990 sat", "Fee: 10 sat", `Payment hash: ${hex("11")} [copy]`]);
  assert.deepEqual(lines("ls_04").slice(3, -1), [
    "Amount: 50 sat",
    "Fee: not known",
    "Failure: route_not_found",
    `Payment hash: ${hex("22")} [copy]`,
  ]);
  assert.deepEqual(lines("od_02").slice(3, -1), [
    "Amount: 2000 sat",
    "State: confirmed",
    "Confirmations: 6",
    `Transaction: ${hex("bb")} [copy]`,
  ]);
  assert.deepEqual(lines("os_03").slice(3, -1), [
    "Amount: 2000 sat",
    "Fee: 100 sat",
    "Returned to this wallet: 1000 sat",
    "State: confirmed",
    "Confirmations: 1",
    "Address: bcrt1qfixtureaddress [copy]",
    `Transaction: ${hex("dd")} [copy]`,
    `On-chain payment: ${hex("33")} [copy]`,
  ]);
  assert.deepEqual(lines("si_04").slice(3, -1), [
    "Added: 5000 sat",
    "Fee: 300 sat",
    "State: failed",
    "Confirmations: 0",
    "Transaction: not known",
  ]);
  assert.deepEqual(lines("un_01").slice(3, -1), ["Cause: a change of the balance that no other entry accounts for"]);
});

test("an unreadable row says so, with its id where it has one", () => {
  assert.deepEqual(
    items.flatMap((item) => (item.kind === "problem" ? [text.activityProblem(item)] : [])),
    [
      "Unreadable entry lr_00: The activity feed cannot be read: Check the store.",
      "Unreadable entry: The activity feed cannot be read: Check the store.",
    ],
  );
});

test("a checkpoint says how many entries it folded, their sum and where the feed began", () => {
  const folded = { openingBalance: null, balance: -7_000n as SignedMsat, count: 1, updatedAt: 0 as Timestamp };
  assert.equal(text.checkpoint(folded), "1 older entry folded, -7 sat in all.");
  assert.equal(
    text.checkpoint({ ...folded, openingBalance: 2_000n as SignedMsat, count: 50 }),
    "50 older entries folded, -7 sat in all. The feed began from 2 sat.",
  );
});

test("a preflight's lines name the retry, the fee limit and an amount that fits only without it", () => {
  const [fits, over, amountless, unusable] = (fixture("preflight") as unknown[]).map(decode.preflight);
  assert.ok(fits && over && amountless && unusable);
  assert.deepEqual(text.preflight(fits), [
    "Amount 50 sat.",
    "coffee",
    "Payable until 2026-12-28T12:00:00Z.",
    "Max fee 50.5 sat.",
  ]);
  assert.deepEqual(text.preflight(over).slice(3), [
    "An earlier send to this invoice failed; paying tries again.",
    "Max fee 50.5 sat.",
    "The amount fits what can be sent now only without the full routing-fee limit, so the payment may fail.",
  ]);
  assert.deepEqual(text.preflight(amountless), ["The invoice names no amount."]);
  assert.equal(text.preflight(unusable).at(-1), "Max fee 50.5 sat.");
});

test("every estimate has its line, a free route's included", () => {
  assert.deepEqual((fixture("estimate") as unknown[]).map(decode.estimate).map(text.estimate), [
    "Est. fee 0 sat.",
    "Est. fee 1 sat.",
    "Est. fee not known: no gossip snapshot is applied yet.",
    "Est. fee not known: no channel is usable.",
    "Est. fee not known: no route was found. One payment can carry at most 60 sat now.",
    "Est. fee not known: no route was found.",
  ]);
});

test("an on-chain send says pending only while negotiating, and an unknown or zero fee as such", () => {
  const read = (fixture("onchain-payments") as unknown[]).map(decode.onchainPayment);
  const shown = read.map((each) => new Map(text.onchainLines(each).map((line) => [line.label, line.value])));
  assert.deepEqual(
    shown.map((lines) => [lines.get("State"), lines.get("Amount"), lines.get("Fee"), lines.get("Confirmations")]),
    [
      ["negotiating", "Pending", undefined, undefined],
      ["confirming", "50000 sat", "unknown", "0"],
      ["confirmed", "50000 sat", "0 sat (12 sat/vB)", "3"],
      ["conflicted", "50000 sat", "1410 sat (12 sat/vB)", "0"],
      ["failed", "Unknown", undefined, undefined],
    ],
  );
  assert.equal(shown[0]?.get("Fee rate"), "12 sat/vB (estimate 10 sat/vB)");
  assert.equal(shown[1]?.get("Transaction"), "dd".repeat(32));
  assert.equal(shown[4]?.get("Failure"), "peer_disconnected");
});

const [NORMAL, AT_MINIMUM, FLAT, HIGH_OVER, MEDIUM_OVER, ALL_OVER, DIRECT] = (
  fixture("onchain-tiers") as unknown[]
).map(decode.onchainTiers) as [Tiers, Tiers, Tiers, Tiers, Tiers, Tiers, Tiers];

const WAIT =
  "While this on-chain send waits to confirm, smaller Lightning payments still work, but you can't request " +
  "larger Lightning payments, or make another on-chain send, until it confirms. New deposits are added after that.";
const SLOW = "Low speed can take up to a day to confirm.";

test("quiet or high fees are said above the speeds, and a normal mempool says nothing", () => {
  assert.deepEqual([NORMAL, AT_MINIMUM, FLAT, HIGH_OVER, MEDIUM_OVER, ALL_OVER].map(text.speedsNotice), [
    null,
    "Network fees are at minimum (0.1 sat/vB).",
    "All speeds are the same right now (2 sat/vB).",
    null,
    "Network fees are high right now (standard speed 20 sat/vB exceeds your 15 sat/vB limit). " +
      "Choose Low or enter a custom rate to proceed.",
    "Network fees are high right now (even Low at 16 sat/vB exceeds your 15 sat/vB limit). " +
      "Wait for fees to drop or enter a custom rate to proceed.",
  ]);
  assert.deepEqual([NORMAL, AT_MINIMUM, FLAT, MEDIUM_OVER].map(text.oneSpeed), [false, true, true, false]);
});

test("a speed's card says its fee and rate, what all of it sends, and why it cannot be chosen", () => {
  assert.deepEqual(["low", "medium", "high"].map((each) => text.speed(each as "low")), [
    "Low · ~1 day",
    "Medium · ~1 hour",
    "High · ~10 min",
  ]);
  assert.deepEqual(text.speedCard(NORMAL.tiers[0], NORMAL, false), ["91 sat · 0.5 sat/vB"]);
  assert.deepEqual(text.speedCard(NORMAL.tiers[1], NORMAL, true), ["142 sat · 0.782 sat/vB", "Send all: 50000 sat"]);
  assert.deepEqual(text.speedCard(HIGH_OVER.tiers[2], HIGH_OVER, false), [
    "3620 sat · 20 sat/vB",
    "Exceeds your 15 sat/vB limit - use Custom rate to override",
  ]);
  assert.deepEqual(text.speedCard(DIRECT.tiers[2], DIRECT, true), ["A detail."]);
});

test("on-chain confirmation lines name the amount, fee, source and what a splice-out holds up", () => {
  const pending = { id: "aa".repeat(32), belowEstimate: false, sendAnyway: false, mayExist: false };
  const medium = { kind: "priority", priority: "medium" } as const;
  const all = { ...pending, fee: medium, base: { address: "bcrt1qtest", all: true } as const };
  assert.deepEqual(text.onchainConfirmation(all, DIRECT), [
    "To bcrt1qtest.",
    "Amount: All (50000 sat).",
    "Not included: 5000 sat locked.",
    "Est. fee: ~142 sat (0.782 sat/vB).",
    "Sent from on-chain coins.",
  ]);
  assert.deepEqual(text.onchainConfirmation(all, NORMAL).slice(-2), [
    "Spliced out of the channel, which stays open.",
    WAIT,
  ]);
  assert.deepEqual(text.onchainConfirmation({ ...all, fee: null }, ALL_OVER), [
    "To bcrt1qtest.",
    "Amount: All.",
    "Spliced out of the channel, which stays open.",
    WAIT,
  ]);
  const exact = { ...pending, fee: medium, base: { address: "bcrt1qtest", amount_msat: "50000000" } };
  assert.deepEqual(text.onchainConfirmation({ ...exact, fee: { kind: "priority", priority: "low" } }, NORMAL), [
    "To bcrt1qtest.",
    "Amount 50000 sat, and the fee on top.",
    "Est. fee: ~91 sat (0.5 sat/vB).",
    "Spliced out of the channel.",
    WAIT,
    SLOW,
  ]);

  const [quote] = (fixture("onchain-preflight") as unknown[]).map(decode.onchainPreflight);
  assert.ok(quote);
  const custom = (rate: number, estimate: number) => ({
    kind: "rate" as const,
    rate: rate as SatPerKvb,
    quote: { ...quote, feeRate: rate as SatPerKvb, estimate: estimate as SatPerKvb },
  });
  assert.deepEqual(
    text.onchainConfirmation(
      { ...exact, fee: custom(600, 782), belowEstimate: true, sendAnyway: true },
      NORMAL,
    ),
    [
      "To bcrt1qtest.",
      "Amount 50000 sat, and the fee on top.",
      "Est. fee: ~321 sat (0.6 sat/vB).",
      "Spliced out of the channel.",
      WAIT,
      SLOW,
      "Below the estimate of 0.782 sat/vB, so it may take long to confirm.",
      "Sent although an earlier send to this address and amount may still confirm.",
    ],
  );
  assert.deepEqual(
    text.onchainConfirmation({ ...exact, fee: custom(2000, 782), belowEstimate: true }, NORMAL).slice(-2),
    [WAIT, "Below the estimate, so it may take long to confirm."],
  );
});

test("a send below 1 sat/vB says what to do while unconfirmed, and after the LSP aborts it", () => {
  const [confirming, aborted] = (fixture("onchain-sub-one") as unknown[]).map(decode.onchainPayment);
  assert.ok(confirming && aborted);
  assert.equal(
    text.subOneHint(confirming),
    "Sub-1 sat/vB sends may not relay on all nodes. If this does not confirm, bump the fee above 1 sat/vB.",
  );
  assert.equal(
    text.subOneHint(aborted),
    "The LSP aborted this splice. If it does not accept sub-1 sat/vB rates, retry at 1 sat/vB or higher.",
  );
  const others = (fixture("onchain-payments") as unknown[]).map(decode.onchainPayment);
  assert.deepEqual(others.map(text.subOneHint), others.map(() => null));
  assert.equal(text.subOneHint({ ...confirming, feeRate: 1000 as SatPerKvb }), null);
});

test("preflight confirmation lines show LNURL target, clamped notice, and send-all balance", () => {
  const [fits, , amountless] = (fixture("preflight") as unknown[]).map(decode.preflight);
  assert.ok(fits && amountless);
  assert.deepEqual(
    text.preflight(fits, {
      lnurl: {
        target: "alice@example.com",
        invoice: "lnbcrt100n1p0testexact",
        clamped: true,
        description: "Coffee at Alice's",
      },
    }),
    [
      "To alice@example.com.",
      "Amount 50 sat.",
      "The recipient's maximum is lower than your balance, so this sends the most they accept.",
      "Recipient says: Coffee at Alice's",
      "Recipient says: coffee",
      "Payable until 2026-12-28T12:00:00Z.",
      "Max fee 50.5 sat.",
    ],
  );
  assert.deepEqual(
    text.preflight(fits, {
      lnurl: {
        target: "alice@example.com",
        invoice: "lnbcrt100n1p0testexact",
        clamped: false,
        description: "coffee",
      },
    }),
    [
      "To alice@example.com.",
      "Amount 50 sat.",
      "Recipient says: coffee",
      "Payable until 2026-12-28T12:00:00Z.",
      "Max fee 50.5 sat.",
    ],
  );
  assert.deepEqual(text.preflight(amountless, { sendAll: { maxFee: null } }), [
    "Send all spendable Lightning balance (up to 1000 sat).",
    "Max fee: daemon default (reserved from balance).",
  ]);
  assert.deepEqual(text.preflight(amountless, { sendAll: { maxFee: 2000n as Msat } }), [
    "Send all spendable Lightning balance (up to 1000 sat).",
    "Max fee 2 sat (reserved from balance).",
  ]);
});

test("closeFunding covers every unconfirmed-coin boundary cleanly", () => {
  const min = 546_000n as Msat;
  const recommended = 1_200_000n as Msat;
  assert.equal(text.coveredByUnconfirmed({ min, recommended, unconfirmed: 0n as Msat }), false);
  assert.equal(text.coveredByUnconfirmed({ min, recommended, unconfirmed: 545_000n as Msat }), false);
  assert.equal(text.coveredByUnconfirmed({ min, recommended, unconfirmed: 546_000n as Msat }), true);
  assert.equal(text.coveredByUnconfirmed({ min, recommended, unconfirmed: 1_000_000n as Msat }), true);
  assert.equal(
    text.closeFunding({ min, recommended, unconfirmed: 0n as Msat }),
    "A channel close needs confirmed on-chain coins to pay its mining fee before it can broadcast. Deposit at least 546 sat (1200 sat recommended) to your on-chain wallet.",
  );
  assert.equal(
    text.closeFunding({ min, recommended, unconfirmed: 300_000n as Msat }),
    "A channel close needs confirmed on-chain coins to pay its mining fee before it can broadcast. Deposit at least 546 sat (1200 sat recommended) to your on-chain wallet; 300 sat is unconfirmed so far.",
  );
  assert.equal(
    text.closeFunding({ min, recommended, unconfirmed: 546_000n as Msat }),
    "A channel close is waiting for your unconfirmed deposit of 546 sat to confirm before it can broadcast.",
  );
  assert.equal(
    text.closeFunding({ min, recommended, unconfirmed: 1_000_000n as Msat }),
    "A channel close is waiting for your unconfirmed deposit of 1000 sat to confirm before it can broadcast.",
  );
});

test("closeStatus and escalated render every close state and escalation", () => {
  assert.equal(text.closeStatus({ kind: "idle" }), "");
  assert.equal(text.closeStatus({ kind: "confirming" }), "");
  assert.equal(text.closeStatus({ kind: "submitting", mode: "cooperative", prior: { kind: "idle" } }), "Asking to close.");
  assert.equal(
    text.closeStatus({ kind: "closing", mode: "cooperative", already: false }),
    "Closing cooperatively with your LSP. This updates when it closes.",
  );
  assert.equal(
    text.closeStatus({ kind: "closing", mode: "cooperative", already: true }),
    "This channel was already closing; following until it closes. If your LSP does not come back, use Emergency force-close.",
  );
  assert.equal(
    text.closeStatus({ kind: "closing", mode: "force", already: false }),
    "Force-closing; this updates when the node reports it closed.",
  );
  assert.equal(
    text.closeStatus({ kind: "ambiguous", mode: "cooperative", message: "Lost answer." }),
    "Lost answer. The close may have started. Refresh and check Channels and Activity before trying again.",
  );
  assert.equal(
    text.closeStatus({ kind: "closed", asked: "cooperative", type: "cooperative" }),
    "Channel closed cooperatively. The funds are spendable once the close confirms.",
  );
  assert.equal(text.escalated({ kind: "closed", asked: "cooperative", type: "cooperative" }), false);
  assert.equal(
    text.closeStatus({ kind: "closed", asked: "force", type: "local_force" }),
    "Channel force-closed by this wallet. Its funds stay timelocked until the delay passes.",
  );
  assert.equal(text.escalated({ kind: "closed", asked: "force", type: "local_force" }), false);
  assert.equal(
    text.closeStatus({ kind: "closed", asked: "cooperative", type: "local_force" }),
    "The cooperative close you asked for did not complete. Channel force-closed by this wallet. Its funds stay timelocked until the delay passes.",
  );
  assert.equal(text.escalated({ kind: "closed", asked: "cooperative", type: "local_force" }), true);
  assert.equal(
    text.closeStatus({ kind: "closed", asked: "cooperative", type: "remote_force" }),
    "The cooperative close you asked for did not complete. Channel closed: forced by the peer.",
  );
  assert.equal(text.closeStatus({ kind: "closed", asked: "cooperative", type: null }), "Channel closed; Activity says how.");
});

test("closeProblem translates cooperative LSP refusals to plain browser copy", () => {
  const base = {
    title: "T",
    status: 503,
    detail: "or force-close with `mode: force`",
    estimateSatPerKvb: null,
    minFeeRateSatPerKvb: null,
    limitSatPerKvb: null,
    limitMsat: null,
    minMsat: null,
    maxMsat: null,
    requiredBalanceMsat: null,
    splice: null,
  };
  assert.equal(
    text.closeProblem({ ...base, type: "/problems/peer-disconnected" }, "cooperative"),
    "Your LSP is offline, so the channel cannot close cooperatively right now. Try again once it reconnects, or use Emergency force-close below.",
  );
  assert.equal(
    text.closeProblem({ ...base, type: "/problems/splice-starting" }, "cooperative"),
    "A channel update is starting right now. Try again in a moment, or use Emergency force-close below.",
  );
  assert.equal(
    text.closeProblem(
      { ...base, type: "/problems/splice-unlocked", status: 409, splice: { txid: "ee".repeat(32), confirmations: 1 } },
      "cooperative",
    ),
    `A channel update (transaction ${"ee".repeat(32)}, 1 confirmation) has not finished confirming yet. Wait for it to confirm, or use Emergency force-close below.`,
  );
  assert.equal(
    text.closeProblem(
      { ...base, type: "/problems/splice-unlocked", status: 409, splice: { txid: "ee".repeat(32), confirmations: 2 } },
      "cooperative",
    ),
    `A channel update (transaction ${"ee".repeat(32)}, 2 confirmations) has not finished confirming yet. Wait for it to confirm, or use Emergency force-close below.`,
  );
  assert.equal(
    text.closeProblem({ ...base, type: "/problems/splice-unlocked", status: 409 }, "cooperative"),
    "A channel update is still in progress. Wait for it to finish, or use Emergency force-close below.",
  );
  assert.equal(text.closeProblem({ ...base, type: "/problems/channel-busy" }, "cooperative"), "T: or force-close with `mode: force`");
  assert.equal(
    text.closeProblem({ ...base, type: "/problems/store-freshness-unproven", status: 409, detail: "Store freshness unproven." }, "force"),
    "T: Store freshness unproven.",
  );
});
