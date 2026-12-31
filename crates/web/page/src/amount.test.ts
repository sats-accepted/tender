// Spec 01, The web bridge: the receive form's sats rule, and amounts as the page shows them.

import assert from "node:assert/strict";
import { test } from "node:test";

import { balanceFormatted, decimalRate, formatSatPerKvb, formatted, MAX_SATS, sats, signedFormatted } from "./amount.js";
import type { Msat, SatPerKvb, SignedMsat } from "./domain.js";

test("whole sats are millisatoshis a thousand times over, from 0 up to u64::MAX / 1000", () => {
  assert.deepEqual(sats("0"), { kind: "ok", amount: 0n });
  assert.deepEqual(sats("1"), { kind: "ok", amount: 1000n });
  assert.deepEqual(sats(MAX_SATS.toString()), { kind: "ok", amount: 18_446_744_073_709_551_000n });
});

test("an empty field, a fraction, a sign, a space or an exponent is no amount, nor is one past u64::MAX / 1000", () => {
  assert.deepEqual(sats(""), { kind: "refused", reason: "empty" });
  for (const typed of ["1.5", "-1", "+1", " 1", "1 ", "1e3", "0x10", "1,000"]) {
    assert.deepEqual(sats(typed), { kind: "refused", reason: "notWholeSats" }, typed);
  }
  assert.deepEqual(sats((MAX_SATS + 1n).toString()), { kind: "refused", reason: "tooLarge" });
});

test("an amount shows as sats, with its millisatoshis after the point and no trailing zeros", () => {
  const shown = (amount: bigint): string => formatted(amount as Msat);
  assert.equal(shown(0n), "0 sat");
  assert.equal(shown(1n), "0.001 sat");
  assert.equal(shown(1000n), "1 sat");
  assert.equal(shown(1500n), "1.5 sat");
  assert.equal(shown(1010n), "1.01 sat");
  assert.equal(shown(18_446_744_073_709_551_615n), "18446744073709551.615 sat");
});

test("a change shows its sign, to the millisatoshi, and zero shows none", () => {
  const signed = (amount: bigint): string => signedFormatted(amount as SignedMsat);
  assert.equal(signed(100_000n), "+100 sat");
  assert.equal(signed(-100_000n), "-100 sat");
  assert.equal(signed(0n), "0 sat");
  assert.equal(signed(1n), "+0.001 sat");
  assert.equal(signed(-1_500n), "-1.5 sat");
  assert.equal(balanceFormatted(5_000n as SignedMsat), "5 sat");
  assert.equal(balanceFormatted(-5_000n as SignedMsat), "-5 sat");
});

test("a send's fee rate is typed in sat/vB to three decimals, from 0.1, as exact sat/kvB", () => {
  assert.deepEqual(
    ["0.1", "0.100", "0.2", "0.31", "1", "1.012", "1.5", "25"].map(decimalRate),
    [100, 100, 200, 310, 1000, 1012, 1500, 25_000],
  );
  for (const typed of ["", "0", "0.099", "0.1000", ".5", "1.", "-1", "1e3", "1,5", " 1", "9007199254741"]) {
    assert.equal(decimalRate(typed), null, typed);
  }
});

test("a rate is shown as exact sat/vB", () => {
  assert.deepEqual(
    [100, 150, 1000, 1012, 15_000].map((rate) => formatSatPerKvb(rate as SatPerKvb)),
    ["0.1 sat/vB", "0.15 sat/vB", "1 sat/vB", "1.012 sat/vB", "15 sat/vB"],
  );
});
