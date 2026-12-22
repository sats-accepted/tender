// Spec 01, The web bridge: the page's hash routes, and the route of a resource an event names.

import assert from "node:assert/strict";
import { test } from "node:test";

import { fragmentOf, resource, route } from "./routes.js";

const HASH = "ab".repeat(32);

test("each route's fragment names it, and no fragment is the balance", () => {
  assert.deepEqual(
    ["", "#", "#/", "#/balance", "#/receive", "#/address", "#/channels", "#/activity"].map((fragment) => route(fragment).kind),
    ["balance", "balance", "balance", "balance", "receive", "address", "channels", "activity"],
  );
  assert.deepEqual(route(`#/invoices/${HASH}`), { kind: "invoice", hash: HASH });
  assert.deepEqual(route(`#/payments/${HASH}`), { kind: "payment", hash: HASH });
});

test("a hash that is not 64 lowercase hex digits, or anything after it, names no page", () => {
  for (const fragment of [
    `#/invoices/${HASH.toUpperCase()}`,
    `#/invoices/${HASH.slice(2)}`,
    `#/invoices/${HASH}/x`,
    `#/payments/${HASH}?x`,
    "#/balance/",
    "#balance",
  ]) {
    assert.deepEqual(route(fragment), { kind: "unknown", fragment }, fragment);
  }
});

test("an event's path names a resource and the fragment of the page that shows it", () => {
  assert.deepEqual(resource("/balance"), { kind: "balance" });
  assert.deepEqual(resource(`/invoices/${HASH}`), { kind: "invoice", hash: HASH });
  assert.deepEqual(resource(`/payments/${HASH}`), { kind: "payment", hash: HASH });
  assert.equal(fragmentOf("/balance"), null);
  assert.equal(fragmentOf(`/invoices/${HASH}`), `#/invoices/${HASH}`);
  assert.equal(fragmentOf(`/payments/${HASH}`), `#/payments/${HASH}`);
  for (const path of ["/channels", `/invoices/${HASH.toUpperCase()}`, `/invoices/${HASH}/x`, "/balance/"]) {
    assert.equal(resource(path), null, path);
    assert.equal(fragmentOf(path), null, path);
  }
});
