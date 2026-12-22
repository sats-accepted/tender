// Spec 01, The web bridge: the page's hash routes, and the route that shows a resource an event
// names.

const HASH = /^[0-9a-f]{64}$/;

export type Route =
  | { readonly kind: "activity" }
  | { readonly kind: "address" }
  | { readonly kind: "balance" }
  | { readonly kind: "channels" }
  | { readonly kind: "invoice"; readonly hash: string }
  | { readonly kind: "payment"; readonly hash: string }
  | { readonly kind: "receive" }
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
]);

/** The route a fragment names; a `#code=` fragment is taken before routing and names none. */
export function route(fragment: string): Route {
  const plain = PLAIN.get(fragment);
  if (plain !== undefined) {
    return plain;
  }
  const [, kind, hash] = /^#\/(invoices|payments)\/(.*)$/.exec(fragment) ?? [];
  if (hash !== undefined && HASH.test(hash)) {
    return kind === "invoices" ? { kind: "invoice", hash } : { kind: "payment", hash };
  }
  return { kind: "unknown", fragment };
}

/** A resource an event names, by its path. */
export type Resource = { readonly kind: "balance" } | { readonly kind: "invoice" | "payment"; readonly hash: string };

/** The resource `path` names, or null for a path the page does not read. */
export function resource(path: string): Resource | null {
  if (path === "/balance") {
    return { kind: "balance" };
  }
  const [, kind, hash] = /^\/(invoices|payments)\/(.*)$/.exec(path) ?? [];
  return hash === undefined || !HASH.test(hash) ? null : { kind: kind === "invoices" ? "invoice" : "payment", hash };
}

/** The fragment of the route that shows the resource at `path`; null for `/balance`, which is the balance page's. */
export function fragmentOf(path: string): string | null {
  const named = resource(path);
  return named === null || named.kind === "balance" ? null : `#/${named.kind}s/${named.hash}`;
}
