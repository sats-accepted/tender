// Spec 01, The web bridge: a fake bridge for the page's tests, signing as the real one does.

import { readFileSync } from "node:fs";

import { type Deps, type Session, type Store, hex, hmacKey, unhex } from "./api.js";

export function fixture(name: string): unknown {
  return JSON.parse(readFileSync(new URL(`../fixtures/${name}.json`, import.meta.url), "utf8"));
}

export function bytes(text: string): Uint8Array<ArrayBuffer> {
  const read = unhex(text, text.length / 2);
  if (read === null) {
    throw new Error(`${text} is not hex`);
  }
  return read;
}

export class MemoryStore implements Store {
  readonly items = new Map<string, string>();
  getItem(key: string): string | null {
    return this.items.get(key) ?? null;
  }
  removeItem(key: string): void {
    this.items.delete(key);
  }
  setItem(key: string, value: string): void {
    this.items.set(key, value);
  }
}

export interface Sent {
  readonly url: string;
  readonly method: string;
  readonly headers: Readonly<Record<string, string>>;
  readonly body: string | null;
}

export interface Reply {
  readonly status: number;
  readonly body: string;
  /** The key to sign under, as hex; none sends the answer unsigned. */
  readonly signedBy?: string;
  readonly mac?: string;
  readonly location?: string;
}

const subtle = globalThis.crypto.subtle;

export async function mac(key: string, nonce: string, status: number, body: string): Promise<string> {
  const signing = await subtle.importKey("raw", bytes(key), { name: "HMAC", hash: "SHA-256" }, false, ["sign"]);
  const encoded = new TextEncoder().encode(body);
  const signed = new Uint8Array(16 + 2 + encoded.length);
  signed.set(bytes(nonce), 0);
  signed.set([status >> 8, status & 0xff], 16);
  signed.set(encoded, 18);
  return hex(new Uint8Array(await subtle.sign("HMAC", signing, signed)));
}

/** A bridge that answers each request with what `answer` gives for it. */
export class FakeBridge {
  readonly sent: Sent[] = [];
  readonly slept: number[] = [];
  /** Each request as its method and URL, and each sleep, in order, with what a test adds. */
  readonly log: string[] = [];

  constructor(private readonly answer: (request: Sent) => Reply | Error) {}

  deps(): Deps {
    return {
      fetch: async (url, init) => {
        const headers = (init.headers ?? {}) as Record<string, string>;
        const request: Sent = {
          url,
          method: init.method ?? "GET",
          headers,
          body: typeof init.body === "string" ? init.body : null,
        };
        this.sent.push(request);
        this.log.push(`${request.method} ${url}`);
        const reply = this.answer(request);
        if (reply instanceof Error) {
          throw reply;
        }
        const nonce = headers["tender-nonce"] ?? "";
        const signature =
          reply.mac ?? (reply.signedBy === undefined ? null : await mac(reply.signedBy, nonce, reply.status, reply.body));
        const answered: Record<string, string> = { "content-type": "application/json" };
        if (signature !== null) {
          answered["tender-mac"] = signature;
        }
        if (reply.location !== undefined) {
          answered["location"] = reply.location;
        }
        return new Response(reply.body === "" ? null : reply.body, { status: reply.status, headers: answered });
      },
      subtle,
      random: (target) => globalThis.crypto.getRandomValues(target),
      sleep: async (millis) => {
        this.slept.push(millis);
        this.log.push(`sleep ${millis}`);
      },
    };
  }
}

export const KEY = "11".repeat(32);
export const TOKEN = "22".repeat(32);

export async function session(): Promise<Session> {
  return { canSend: false, token: TOKEN, key: await hmacKey(subtle, bytes(KEY)) };
}

/** Resolves once `ready` holds, polling, as the page's crypto settles off the microtask queue. */
export async function until(ready: () => boolean): Promise<void> {
  for (let tries = 0; tries < 400; tries += 1) {
    if (ready()) {
      return;
    }
    await new Promise((resolve) => setTimeout(resolve, 5));
  }
  throw new Error("the condition never held");
}

/** Lets queued microtasks and due timers run, so a request sent a tick late is seen. */
export function settle(): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, 0));
}

export function problem(type: string, status: number): string {
  return JSON.stringify({ type, title: "t", status, detail: "d", causes: [] });
}
