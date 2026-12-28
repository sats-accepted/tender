// Spec 01, The web bridge: the page's hash routes.

import assert from "node:assert/strict";
import { test } from "node:test";

import { route } from "./routes.js";

const HASH = "ab".repeat(32);

test("each route's fragment names it, and no fragment is the balance", () => {
  assert.deepEqual(
    ["", "#", "#/", "#/balance", "#/receive", "#/address", "#/channels", "#/activity", "#/send"].map((fragment) => route(fragment).kind),
    ["balance", "balance", "balance", "balance", "receive", "address", "channels", "activity", "send"],
  );
  assert.deepEqual(route(`#/invoices/${HASH}`), { kind: "invoice", hash: HASH });
  assert.deepEqual(route(`#/payments/${HASH}`), { kind: "payment", hash: HASH });
  assert.deepEqual(route(`#/onchain-payments/${HASH}`), { kind: "onchainPayment", id: HASH });
});

test("a hash that is not 64 lowercase hex digits, or anything after it, names no page", () => {
  for (const fragment of [
    `#/invoices/${HASH.toUpperCase()}`,
    `#/invoices/${HASH.slice(2)}`,
    `#/invoices/${HASH}/x`,
    `#/payments/${HASH}?x`,
    `#/onchain-payments/${HASH.toUpperCase()}`,
    `#/onchain-payments/${HASH}/bump`,
    "#/balance/",
    "#balance",
  ]) {
    assert.deepEqual(route(fragment), { kind: "unknown", fragment }, fragment);
  }
});
