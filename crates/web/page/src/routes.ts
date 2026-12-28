// Spec 01, The web bridge: the page's hash routes.

const HASH = /^[0-9a-f]{64}$/;

export type Route =
  | { readonly kind: "activity" }
  | { readonly kind: "address" }
  | { readonly kind: "balance" }
  | { readonly kind: "channels" }
  | { readonly kind: "invoice"; readonly hash: string }
  | { readonly kind: "onchainPayment"; readonly id: string }
  | { readonly kind: "payment"; readonly hash: string }
  | { readonly kind: "receive" }
  | { readonly kind: "send" }
  | { readonly kind: "unknown"; readonly fragment: string };

const PLAIN = new Map<string, Route>([
  ["", { kind: "balance" }],
  ["#", { kind: "balance" }],
  ["#/", { kind: "balance" }],
  ["#/activity", { kind: "activity" }],
  ["#/address", { kind: "address" }],
  ["#/balance", { kind: "balance" }],
  ["#/channels", { kind: "channels" }],
  ["#/receive", { kind: "receive" }],
  ["#/send", { kind: "send" }],
]);

/** The route a fragment names. */
export function route(fragment: string): Route {
  const plain = PLAIN.get(fragment);
  if (plain !== undefined) {
    return plain;
  }
  const [, kind, hash] = /^#\/(invoices|onchain-payments|payments)\/(.*)$/.exec(fragment) ?? [];
  if (hash === undefined || !HASH.test(hash)) {
    return { kind: "unknown", fragment };
  }
  switch (kind) {
    case "invoices":
      return { kind: "invoice", hash };
    case "onchain-payments":
      return { kind: "onchainPayment", id: hash };
    default:
      return { kind: "payment", hash };
  }
}
