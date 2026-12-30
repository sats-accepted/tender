// Spec 01, The web bridge: the event stream, held while visible and opened again after a failure only once a signed read says how.

import assert from "node:assert/strict";
import { test } from "node:test";

import { Client, DAEMON_FAILED, keep } from "./api.js";
import type { StreamEvent } from "./domain.js";
import { Events, type Source } from "./events.js";
import { FakeBridge, KEY, MemoryStore, type Reply, type Sent, TOKEN, problem, session, settle, until } from "./fakes.test.js";

const TICKET = JSON.stringify({ ticket: "ab".repeat(32) });
const NODE = JSON.stringify({ id: "02ab" });

class FakeSource implements Source {
  readonly listeners = new Map<string, ((event: Event) => void)[]>();
  closed = false;

  constructor(
    readonly url: string,
    private readonly log: string[],
  ) {}

  addEventListener(type: string, listener: (event: Event) => void): void {
    this.listeners.set(type, [...(this.listeners.get(type) ?? []), listener]);
  }

  close(): void {
    this.closed = true;
    this.log.push("close");
  }

  emit(type: string, data?: string): void {
    const event = data === undefined ? new Event(type) : new MessageEvent(type, { data });
    (this.listeners.get(type) ?? []).forEach((listener) => listener(event));
  }
}

interface Run {
  readonly bridge: FakeBridge;
  readonly client: Client;
  readonly events: Events;
  readonly sources: FakeSource[];
  readonly seen: StreamEvent[];
  hidden: boolean;
}

const TICKETED = (): Reply => ({ status: 200, body: TICKET, signedBy: KEY });

async function run(node: (request: Sent, count: number) => Reply, ticketed: () => Reply = TICKETED): Promise<Run> {
  let nodeReads = 0;
  const bridge = new FakeBridge((request) => (request.url === "/api/events/ticket" ? ticketed() : node(request, nodeReads++)));
  const store = new MemoryStore();
  keep(store, TOKEN, KEY, false);
  const client = new Client(bridge.deps(), store, await session());
  const sources: FakeSource[] = [];
  const seen: StreamEvent[] = [];
  const state = { hidden: false };
  const events = new Events({
    client,
    sleep: bridge.deps().sleep,
    open: (url) => {
      const source = new FakeSource(url, bridge.log);
      sources.push(source);
      return source;
    },
    hidden: () => state.hidden,
    names: ["invoice_paid", "lagged"],
    watcher: {
      opened: () => bridge.log.push("opened"),
      event: (event) => seen.push(event),
      broken: () => bridge.log.push("broken"),
      unavailable: () => bridge.log.push("unavailable"),
    },
  });
  return {
    bridge,
    client,
    events,
    sources,
    seen,
    get hidden() {
      return state.hidden;
    },
    set hidden(value) {
      state.hidden = value;
    },
  };
}

const signedNode = (): Reply => ({ status: 200, body: NODE, signedBy: KEY });

test("a stream that fails is closed, and /api/node is read before any new ticket", async () => {
  const opened = await run(signedNode);
  opened.events.start();
  await until(() => opened.sources.length === 1);
  assert.equal(opened.sources[0]?.url, `/api/events?ticket=${"ab".repeat(32)}`);
  opened.sources[0]?.emit("open");
  opened.sources[0]?.emit("error");
  await until(() => opened.sources.length === 2);
  assert.deepEqual(opened.bridge.log, [
    "POST /api/events/ticket",
    "opened",
    "close",
    "GET /api/node",
    "POST /api/events/ticket",
  ]);
});

test("a stream that never opened is taken again only a second after /api/node answers", async () => {
  const failed = await run(signedNode);
  failed.events.start();
  await until(() => failed.sources.length === 1);
  failed.sources[0]?.emit("error");
  await until(() => failed.sources.length === 2);
  assert.deepEqual(failed.bridge.log, [
    "POST /api/events/ticket",
    "close",
    "GET /api/node",
    "unavailable",
    "sleep 1000",
    "POST /api/events/ticket",
  ]);
});

test("a daemon failure on /api/node takes no ticket and reads again a second later", async () => {
  const failing = await run((_, count) =>
    count === 0 ? { status: 502, body: problem(DAEMON_FAILED, 502), signedBy: KEY } : signedNode(),
  );
  failing.events.start();
  await until(() => failing.sources.length === 1);
  failing.sources[0]?.emit("open");
  failing.sources[0]?.emit("error");
  await until(() => failing.sources.length === 2);
  assert.deepEqual(failing.bridge.log.slice(2), [
    "close",
    "GET /api/node",
    "unavailable",
    "sleep 1000",
    "GET /api/node",
    "POST /api/events/ticket",
  ]);
});

test("any other answer to /api/node ends the session", async () => {
  const refused = await run(() => ({ status: 404, body: problem("/problems/web-not-found", 404), signedBy: KEY }));
  refused.events.start();
  await until(() => refused.sources.length === 1);
  refused.sources[0]?.emit("error");
  await until(() => refused.client.ended);
  await settle();
  assert.deepEqual(refused.bridge.log, ["POST /api/events/ticket", "close", "GET /api/node"]);
});

test("the stream is closed while the page is hidden, and taken again once it is visible", async () => {
  const shown = await run(signedNode);
  shown.events.start();
  await until(() => shown.sources.length === 1);
  shown.hidden = true;
  shown.events.visibility();
  assert.equal(shown.sources[0]?.closed, true);
  shown.events.start();
  assert.equal(shown.bridge.sent.length, 1);
  shown.hidden = false;
  shown.events.visibility();
  await until(() => shown.sources.length === 2);
});

test("an event is passed on decoded, and lagged takes a new stream", async () => {
  const streaming = await run(signedNode);
  streaming.events.start();
  await until(() => streaming.sources.length === 1);
  streaming.sources[0]?.emit("invoice_paid", JSON.stringify({ path: `/invoices/${"11".repeat(32)}` }));
  streaming.sources[0]?.emit("lagged", JSON.stringify({ missed: 2 }));
  await until(() => streaming.sources.length === 2);
  assert.deepEqual(streaming.seen, [
    { kind: "changed", name: "invoice_paid", path: `/invoices/${"11".repeat(32)}`, failure: null, held: null, bumpId: null, closed: null },
    { kind: "lagged", missed: 2 },
  ]);
  assert.equal(streaming.sources[0]?.closed, true);
});

test("a 401 on the ticket ends the session for good, as every 401 does", async () => {
  const refused = await run(signedNode, () => ({ status: 401, body: problem("/problems/web-unauthorized", 401), signedBy: KEY }));
  refused.events.start();
  await until(() => refused.client.ended);
  refused.events.start();
  await settle();
  assert.deepEqual(refused.bridge.log, ["POST /api/events/ticket"]);
  assert.equal(refused.sources.length, 0);
});

test("a ticket refused other than by a 401 is shown, not asked for again, and ends nothing", async () => {
  const busy = await run(signedNode, () => ({ status: 503, body: problem("/problems/web-busy", 503), signedBy: KEY }));
  busy.events.start();
  await until(() => busy.bridge.log.includes("unavailable"));
  await settle();
  assert.deepEqual(busy.bridge.log, ["POST /api/events/ticket", "unavailable"]);
  assert.equal(busy.client.ended, false);
  assert.equal(busy.sources.length, 0);
});

test("a stream hidden while it recovers reads /api/node again before its next ticket", async () => {
  const hiding = await run(signedNode);
  hiding.events.start();
  await until(() => hiding.sources.length === 1);
  hiding.sources[0]?.emit("open");
  hiding.sources[0]?.emit("error");
  hiding.hidden = true;
  hiding.events.visibility();
  await settle();
  hiding.hidden = false;
  hiding.events.visibility();
  await until(() => hiding.sources.length === 2);
  assert.deepEqual(hiding.bridge.log, [
    "POST /api/events/ticket",
    "opened",
    "close",
    "GET /api/node",
    "GET /api/node",
    "POST /api/events/ticket",
  ]);
});
