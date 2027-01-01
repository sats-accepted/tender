// Spec 01, The web bridge: the page's requests, each answer's Tender-Mac verified before its
// body is read, and the rule that ends a session for good.

import { DecodeError, msat } from "./decode.js";
import type { CloseMode, Msat, SatPerKvb, SignedSplice } from "./domain.js";

/** The parts of Web Storage the page keeps a session in. */
export interface Store {
  getItem(key: string): string | null;
  removeItem(key: string): void;
  setItem(key: string, value: string): void;
}

export interface Deps {
  readonly fetch: (input: string, init: RequestInit) => Promise<Response>;
  readonly subtle: SubtleCrypto;
  readonly random: (bytes: Uint8Array<ArrayBuffer>) => Uint8Array<ArrayBuffer>;
  readonly sleep: (millis: number) => Promise<void>;
}

/** A session the exchange opened: its bearer token, the key its answers are signed under, and whether the bridge forwards its sends. */
export interface Session {
  readonly canSend: boolean;
  readonly token: string;
  readonly key: CryptoKey;
}

/** A Problem Details object the bridge or the daemon answered with, signed. */
export interface Problem {
  readonly type: string;
  readonly title: string;
  readonly status: number;
  readonly detail: string;
  /** The problem's own numbers, each null where it has none or one that does not read. */
  readonly estimateSatPerKvb: SatPerKvb | null;
  readonly minFeeRateSatPerKvb: SatPerKvb | null;
  readonly limitSatPerKvb: SatPerKvb | null;
  readonly limitMsat: Msat | null;
  readonly minMsat: Msat | null;
  readonly maxMsat: Msat | null;
  readonly requiredBalanceMsat: Msat | null;
  /** The signed splice a `splice-unlocked` refusal waits on. */
  readonly splice: SignedSplice | null;
}

export type Answer =
  | { readonly kind: "aborted" }
  | { readonly kind: "broken"; readonly error: DecodeError }
  | { readonly kind: "ended" }
  | { readonly kind: "ok"; readonly status: number; readonly body: unknown }
  | {
      readonly kind: "problem";
      readonly status: number;
      readonly problem: Problem;
      /** The payment hash the answer's `Location` names. */
      readonly payment: string | null;
      /** The on-chain send's id the answer's `Location` names. */
      readonly onchainPayment: string | null;
    };

/** The daemon could not be reached, and nothing was sent. */
export const DAEMON_UNREACHABLE = "/problems/web-daemon-unreachable";
/** The request was sent, and the daemon may have acted on it. */
export const DAEMON_FAILED = "/problems/web-daemon-failed";
/** How long the page waits before it reads again what a daemon failure answered. */
export const RETRY_MILLIS = 1_000;

const HEX = /^[0-9a-f]*$/;
const PAYMENT_LOCATION = /^\/api\/payments\/([0-9a-f]{64})$/;
const ONCHAIN_PAYMENT_LOCATION = /^\/api\/onchain-payments\/([0-9a-f]{64})$/;

export function hex(bytes: Uint8Array): string {
  return Array.from(bytes, (byte) => byte.toString(16).padStart(2, "0")).join("");
}

/** The bytes `text` names, when it is exactly `length` bytes as lowercase hex digits. */
export function unhex(text: string, length: number): Uint8Array<ArrayBuffer> | null {
  if (text.length !== length * 2 || !HEX.test(text)) {
    return null;
  }
  return Uint8Array.from({ length }, (_, index) => Number.parseInt(text.slice(index * 2, index * 2 + 2), 16));
}

export function hmacKey(subtle: SubtleCrypto, bytes: Uint8Array<ArrayBuffer>): Promise<CryptoKey> {
  return subtle.importKey("raw", bytes, { name: "HMAC", hash: "SHA-256" }, false, ["verify"]);
}

export function nonce(deps: Deps): Uint8Array<ArrayBuffer> {
  return deps.random(new Uint8Array(16));
}

/** Whether `mac` is the HMAC-SHA256 under `key` of the nonce, the status as two bytes big-endian, and the body. */
export async function verifies(
  subtle: SubtleCrypto,
  key: CryptoKey,
  sent: Uint8Array,
  status: number,
  body: Uint8Array,
  mac: string | null,
): Promise<boolean> {
  const signature = mac === null ? null : unhex(mac, 32);
  if (signature === null) {
    return false;
  }
  const signed = new Uint8Array(sent.length + 2 + body.length);
  signed.set(sent, 0);
  signed.set([status >> 8, status & 0xff], sent.length);
  signed.set(body, sent.length + 2);
  return subtle.verify("HMAC", key, signature, signed);
}

function rate(value: unknown): SatPerKvb | null {
  return typeof value === "number" && Number.isSafeInteger(value) && value > 0 ? (value as SatPerKvb) : null;
}

function amount(value: unknown): Msat | null {
  try {
    return msat(value, "problem");
  } catch (error) {
    if (!(error instanceof DecodeError)) {
      throw error;
    }
    return null;
  }
}

function splice(txid: unknown, confirmations: unknown): SignedSplice | null {
  return typeof txid === "string" &&
    unhex(txid, 32) !== null &&
    typeof confirmations === "number" &&
    Number.isSafeInteger(confirmations) &&
    confirmations >= 0
    ? { txid, confirmations }
    : null;
}

export function problem(value: unknown): Problem | null {
  if (typeof value !== "object" || value === null) {
    return null;
  }
  const fields = value as Readonly<Record<string, unknown>>;
  const { type, title, status, detail } = fields;
  return typeof type === "string" &&
    typeof title === "string" &&
    typeof status === "number" &&
    typeof detail === "string"
    ? {
        type,
        title,
        status,
        detail,
        estimateSatPerKvb: rate(fields["estimate_sat_per_kvb"]),
        minFeeRateSatPerKvb: rate(fields["min_fee_rate_sat_per_kvb"]),
        limitSatPerKvb: rate(fields["limit_sat_per_kvb"]),
        limitMsat: amount(fields["limit_msat"]),
        minMsat: amount(fields["min_msat"]),
        maxMsat: amount(fields["max_msat"]),
        requiredBalanceMsat: amount(fields["required_balance_msat"]),
        splice: splice(fields["txid"], fields["confirmations"]),
      }
    : null;
}

/** What a body that verified reads as: JSON, or a break of the contract. */
export function parsed(status: number, body: Uint8Array, location: string | null): Answer {
  let value: unknown;
  try {
    value = body.length === 0 ? null : JSON.parse(new TextDecoder("utf-8", { fatal: true }).decode(body));
  } catch {
    return { kind: "broken", error: new DecodeError("Malformed", `the body of a ${status} is not JSON`) };
  }
  if (status >= 200 && status < 300) {
    return { kind: "ok", status, body: value };
  }
  const read = problem(value);
  return read === null
    ? { kind: "broken", error: new DecodeError("Malformed", `the body of a ${status} is not a problem`) }
    : {
        kind: "problem",
        status,
        problem: read,
        payment: PAYMENT_LOCATION.exec(location ?? "")?.[1] ?? null,
        onchainPayment: ONCHAIN_PAYMENT_LOCATION.exec(location ?? "")?.[1] ?? null,
      };
}

/** Whether a `POST` answered so may have been made: the daemon failed after it was sent. */
export function mayHaveBeenMade(problem: Problem): boolean {
  return problem.type === DAEMON_FAILED;
}

/** A read's answer, and whether the daemon failed it first, so the page reads everything again. */
export interface Read {
  readonly answer: Answer;
  readonly retried: boolean;
}

/** A read waiting on its path; `failed` once the daemon has failed a request it waited on. */
interface Waiter {
  readonly failing: (problem: Problem) => void;
  readonly resolve: (read: Read) => void;
  failed: boolean;
}

function told(waiter: Waiter, problem: Problem): void {
  waiter.failed = true;
  waiter.failing(problem);
}

function daemonFailure(answer: Answer): Problem | null {
  return answer.kind === "problem" &&
    answer.status === 502 &&
    (answer.problem.type === DAEMON_UNREACHABLE || answer.problem.type === DAEMON_FAILED)
    ? answer.problem
    : null;
}

const CAN_SEND = "tender-web.can-send";
const TOKEN = "tender-web.token";
const KEY = "tender-web.key";

/** Keeps `token`, the response key's hex and `canSend` in `store`, for a reload of the tab. */
export function keep(store: Store, token: string, key: string, canSend: boolean): void {
  store.setItem(CAN_SEND, String(canSend));
  store.setItem(TOKEN, token);
  store.setItem(KEY, key);
}

export function forget(store: Store): void {
  store.removeItem(CAN_SEND);
  store.removeItem(TOKEN);
  store.removeItem(KEY);
}

/** The session `store` holds, if it holds a whole one. */
export async function kept(store: Store, subtle: SubtleCrypto): Promise<Session | null> {
  const canSend = store.getItem(CAN_SEND);
  const token = store.getItem(TOKEN);
  const key = unhex(store.getItem(KEY) ?? "", 32);
  return (canSend !== "false" && canSend !== "true") || token === null || unhex(token, 32) === null || key === null
    ? null
    : { canSend: canSend === "true", token, key: await hmacKey(subtle, key) };
}

/**
 * A session's requests. A request that cannot reach the bridge, an answer that is unsigned or
 * fails the key, and every `401` end the session: the client forgets it and sends nothing more.
 */
export class Client {
  #session: Session | null;
  readonly #ended: Array<() => void> = [];
  readonly #retrying = new Map<string, Waiter[]>();

  constructor(
    private readonly deps: Deps,
    private readonly store: Store,
    session: Session,
  ) {
    this.#session = session;
  }

  get ended(): boolean {
    return this.#session === null;
  }

  onEnd(listener: () => void): void {
    this.#ended.push(listener);
  }

  /** Drops the session without forgetting what `store` holds, which a newer session owns. */
  retire(): void {
    this.#session = null;
    this.#ended.length = 0;
  }

  /** Ends the session: forgets it, and tells each listener once. */
  end(): void {
    if (this.#session === null) {
      return;
    }
    this.#session = null;
    forget(this.store);
    this.#ended.splice(0).forEach((listener) => listener());
  }

  async send(method: "GET" | "POST", path: string, body?: unknown): Promise<Answer> {
    const session = this.#session;
    if (session === null) {
      return { kind: "ended" };
    }
    const sent = nonce(this.deps);
    const headers: Record<string, string> = {
      authorization: `Bearer ${session.token}`,
      "tender-nonce": hex(sent),
    };
    if (body !== undefined) {
      headers["content-type"] = "application/json";
    }
    const init: RequestInit = { method, headers, cache: "no-store", redirect: "error" };
    if (body !== undefined) {
      init.body = JSON.stringify(body);
    }
    let status: number;
    let mac: string | null;
    let bytes: Uint8Array;
    // Tender-Mac does not cover Location: only the shape of a payment's or send's path is taken from it.
    let location: string | null;
    try {
      const response = await this.deps.fetch(path, init);
      status = response.status;
      mac = response.headers.get("tender-mac");
      location = response.headers.get("location");
      bytes = new Uint8Array(await response.arrayBuffer());
    } catch (error) {
      if (error instanceof DOMException && error.name === "AbortError") {
        return { kind: "aborted" };
      }
      this.end();
      return { kind: "ended" };
    }
    if (status === 401 || !(await verifies(this.deps.subtle, session.key, sent, status, bytes, mac))) {
      this.end();
      return { kind: "ended" };
    }
    return parsed(status, bytes, location);
  }

  closeChannel(channelId: string, mode: CloseMode): Promise<Answer> {
    return this.send("POST", `/api/channels/${channelId}/close`, { mode });
  }

  /**
   * A read, repeated every second while the daemon fails, with `failing` told each time. A read
   * of a path already being retried joins it, and is answered only by a request sent after it.
   */
  read(path: string, failing: (problem: Problem) => void): Promise<Read> {
    return new Promise((resolve) => {
      const waiter = { failing, resolve, failed: false };
      const retrying = this.#retrying.get(path);
      if (retrying === undefined) {
        void this.#first(path, waiter);
      } else {
        retrying.push(waiter);
      }
    });
  }

  async #first(path: string, waiter: Waiter): Promise<void> {
    const answer = await this.send("GET", path);
    const failure = daemonFailure(answer);
    if (failure === null) {
      waiter.resolve({ answer, retried: false });
      return;
    }
    told(waiter, failure);
    const retrying = this.#retrying.get(path);
    if (retrying !== undefined) {
      retrying.push(waiter);
      return;
    }
    const waiting = [waiter];
    this.#retrying.set(path, waiting);
    try {
      await this.#retry(path, waiting);
    } finally {
      if (this.#retrying.get(path) === waiting) {
        this.#retrying.delete(path);
      }
    }
  }

  /** Retries `path` until the daemon answers and no one in `waiting`, which others join, waits. */
  async #retry(path: string, waiting: Waiter[]): Promise<void> {
    let wait = true;
    for (;;) {
      if (wait) {
        await this.deps.sleep(RETRY_MILLIS);
      }
      const asked = waiting.splice(0);
      const next = await this.send("GET", path);
      const failed = daemonFailure(next);
      if (failed === null) {
        const done = waiting.length === 0;
        if (done) {
          // Here, not in #first's finally: a caller resolved below may read `path` again first.
          this.#retrying.delete(path);
        }
        asked.forEach((each) => each.resolve({ answer: next, retried: each.failed }));
        if (done) {
          return;
        }
        wait = false;
      } else {
        waiting.unshift(...asked);
        waiting.forEach((each) => told(each, failed));
        wait = true;
      }
    }
  }
}
