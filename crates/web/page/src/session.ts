// Spec 01, The web bridge: a code entered on the page, exchanged by its id for
// a session, which the page takes only from an answer signed under the code.

import { type Deps, type Session, type Store, forget, hex, hmacKey, nonce, unhex, verifies } from "./api.js";

const LINK_ID_PREFIX = new TextEncoder().encode("tender-web/id\0");
const LINK_USED = "/problems/web-link-used";

/** The code entered: 32 bytes as 64 lowercase hex digits, surrounding whitespace aside. */
export function codeOf(entered: string): Uint8Array<ArrayBuffer> | null {
  return unhex(entered.trim(), 32);
}

/**
 * The SHA-256 of `tender-web/id`, a zero byte, `origin`, a zero byte and the code's 32 bytes, as
 * hex: what the page presents. `origin` is the page's own, so another port's bridge refuses it.
 */
export async function linkId(subtle: SubtleCrypto, origin: string, code: Uint8Array): Promise<string> {
  const bound = new TextEncoder().encode(`${origin}\0`);
  const input = new Uint8Array(LINK_ID_PREFIX.length + bound.length + code.length);
  input.set(LINK_ID_PREFIX, 0);
  input.set(bound, LINK_ID_PREFIX.length);
  input.set(code, LINK_ID_PREFIX.length + bound.length);
  return hex(new Uint8Array(await subtle.digest("SHA-256", input)));
}

export type Exchanged =
  | { readonly kind: "notLive" }
  | { readonly kind: "opened"; readonly session: Session; readonly keyHex: string }
  | { readonly kind: "unreachable" }
  | { readonly kind: "used" };

function secrets(
  body: Uint8Array,
): { canSend: boolean; token: string; key: Uint8Array<ArrayBuffer>; keyHex: string } | null {
  let value: unknown;
  try {
    value = JSON.parse(new TextDecoder("utf-8", { fatal: true }).decode(body));
  } catch {
    return null;
  }
  if (typeof value !== "object" || value === null) {
    return null;
  }
  const { can_send: canSend, token, key } = value as Readonly<Record<string, unknown>>;
  const keyBytes = typeof key === "string" ? unhex(key, 32) : null;
  return typeof canSend === "boolean" &&
    typeof token === "string" &&
    unhex(token, 32) !== null &&
    typeof key === "string" &&
    keyBytes !== null
    ? { canSend, token, key: keyBytes, keyHex: key }
    : null;
}

function linkUsed(body: Uint8Array): boolean {
  try {
    const value: unknown = JSON.parse(new TextDecoder().decode(body));
    return typeof value === "object" && value !== null && (value as { type?: unknown }).type === LINK_USED;
  } catch {
    return false;
  }
}

/**
 * Exchanges `code` for a session at `POST /session`, sending only its id. `store` is left
 * holding no session: the caller keeps the one opened, if it is still the tab's newest.
 */
export async function exchange(
  deps: Deps,
  store: Store,
  origin: string,
  code: Uint8Array<ArrayBuffer>,
): Promise<Exchanged> {
  forget(store);
  const sent = nonce(deps);
  let status: number;
  let mac: string | null;
  let body: Uint8Array;
  try {
    const response = await deps.fetch("/session", {
      method: "POST",
      headers: { "content-type": "application/json", "tender-nonce": hex(sent) },
      body: JSON.stringify({ id: await linkId(deps.subtle, origin, code) }),
      cache: "no-store",
      redirect: "error",
    });
    status = response.status;
    mac = response.headers.get("tender-mac");
    body = new Uint8Array(await response.arrayBuffer());
  } catch {
    return { kind: "unreachable" };
  }
  if (!(await verifies(deps.subtle, await hmacKey(deps.subtle, code), sent, status, body, mac))) {
    return { kind: "notLive" };
  }
  if (status === 401 && linkUsed(body)) {
    return { kind: "used" };
  }
  const opened = status === 200 ? secrets(body) : null;
  if (opened === null) {
    return { kind: "notLive" };
  }
  return {
    kind: "opened",
    session: { canSend: opened.canSend, token: opened.token, key: await hmacKey(deps.subtle, opened.key) },
    keyHex: opened.keyHex,
  };
}
