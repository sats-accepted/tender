// Spec 01, The web bridge: the activity list, newest first and each resource once.

import assert from "node:assert/strict";
import { test } from "node:test";

import { noted } from "./activity.js";

test("a resource named again moves to the top, under its latest event's name", () => {
  const first = noted([], "/invoices/a", "invoice_payment_failed");
  const second = noted(first, "/balance", "onchain_received");
  const third = noted(second, "/invoices/a", "invoice_paid");
  assert.deepEqual(third, [
    { path: "/invoices/a", name: "invoice_paid" },
    { path: "/balance", name: "onchain_received" },
  ]);
  assert.deepEqual(first, [{ path: "/invoices/a", name: "invoice_payment_failed" }]);
});
