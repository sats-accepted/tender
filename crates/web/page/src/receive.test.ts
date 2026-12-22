// Spec 01, The web bridge: the receive form's fields, as the body POST /api/invoices takes.

import assert from "node:assert/strict";
import { test } from "node:test";

import { invoiceRequest } from "./receive.js";

test("the form's sats become amount_msat, and an empty expiry leaves the daemon's default", () => {
  assert.deepEqual(invoiceRequest({ amount: "21", description: "coffee", expiry: "" }), {
    kind: "ok",
    body: { amount_msat: "21000", description: "coffee" },
  });
});

test("an expiry is whole seconds up to u32::MAX", () => {
  assert.deepEqual(invoiceRequest({ amount: "1", description: "", expiry: "4294967295" }), {
    kind: "ok",
    body: { amount_msat: "1000", description: "", expiry_secs: 4_294_967_295 },
  });
  assert.deepEqual(invoiceRequest({ amount: "1", description: "", expiry: "4294967296" }), {
    kind: "refused",
    field: "expiry",
    reason: "tooLarge",
  });
  for (const typed of ["1.5", "-1", " 60", "1e3"]) {
    assert.deepEqual(
      invoiceRequest({ amount: "1", description: "", expiry: typed }),
      { kind: "refused", field: "expiry", reason: "notWholeSeconds" },
      typed,
    );
  }
});

test("an amount the sats rule refuses makes no request, whatever the expiry", () => {
  assert.deepEqual(invoiceRequest({ amount: "", description: "", expiry: "x" }), {
    kind: "refused",
    field: "amount",
    reason: "empty",
  });
  assert.deepEqual(invoiceRequest({ amount: "0.5", description: "", expiry: "" }), {
    kind: "refused",
    field: "amount",
    reason: "notWholeSats",
  });
});
