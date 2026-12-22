// Spec 01, The web bridge: the receive form's fields, as the body `POST /api/invoices` takes.

import { type SatsRefusal, sats } from "./amount.js";

const U32_MAX = 4_294_967_295;

/** The body of `POST /api/invoices`, the one wire shape the page writes. */
export interface NewInvoice {
  readonly amount_msat: string;
  readonly description: string;
  readonly expiry_secs?: number;
}

export interface Fields {
  readonly amount: string;
  readonly description: string;
  readonly expiry: string;
}

export type Refusal =
  | { readonly field: "amount"; readonly reason: SatsRefusal }
  | { readonly field: "expiry"; readonly reason: "notWholeSeconds" | "tooLarge" };

export type Request = { readonly kind: "ok"; readonly body: NewInvoice } | ({ readonly kind: "refused" } & Refusal);

/** The request the form describes; an empty expiry leaves the daemon's default. */
export function invoiceRequest(fields: Fields): Request {
  const amount = sats(fields.amount);
  if (amount.kind === "refused") {
    return { kind: "refused", field: "amount", reason: amount.reason };
  }
  const body = { amount_msat: amount.amount.toString(), description: fields.description };
  if (fields.expiry === "") {
    return { kind: "ok", body };
  }
  if (!/^[0-9]+$/.test(fields.expiry)) {
    return { kind: "refused", field: "expiry", reason: "notWholeSeconds" };
  }
  const expiry = Number(fields.expiry);
  return expiry > U32_MAX
    ? { kind: "refused", field: "expiry", reason: "tooLarge" }
    : { kind: "ok", body: { ...body, expiry_secs: expiry } };
}
