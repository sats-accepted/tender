// Spec 01, The web bridge: the page's verification of every answer, and the rule that ends a session.

import assert from "node:assert/strict";
import { test } from "node:test";

import { Client, DAEMON_FAILED, DAEMON_UNREACHABLE, type Read, hmacKey, keep, mayHaveBeenMade, parsed, problem as readProblem, verifies } from "./api.js";
import { said } from "./outcome.js";
import { FakeBridge, KEY, MemoryStore, TOKEN, bytes, fixture, problem, session, settle, until } from "./fakes.test.js";

const subtle = globalThis.crypto.subtle;

test("a Tender-Mac verifies against the bridge's own vector, and not once any part changes", async () => {
  const { mac } = fixture("vectors") as { mac: { key: string; nonce: string; status: number; body: string; mac: string } };
  const key = await hmacKey(subtle, bytes(mac.key));
  const body = new TextEncoder().encode(mac.body);
  assert.equal(await verifies(subtle, key, bytes(mac.nonce), mac.status, body, mac.mac), true);
  assert.equal(await verifies(subtle, key, bytes(mac.nonce), 201, body, mac.mac), false);
  assert.equal(await verifies(subtle, key, bytes(`${mac.nonce.slice(0, 30)}00`), mac.status, body, mac.mac), false);
  assert.equal(await verifies(subtle, key, bytes(mac.nonce), mac.status, new TextEncoder().encode('{"id":"08"}'), mac.mac), false);
  assert.equal(await verifies(subtle, key, bytes(mac.nonce), mac.status, body, mac.mac.toUpperCase()), false);
  assert.equal(await verifies(subtle, key, bytes(mac.nonce), mac.status, body, null), false);
});

async function client(bridge: FakeBridge): Promise<{ client: Client; store: MemoryStore; ends: string[] }> {
  const store = new MemoryStore();
  keep(store, TOKEN, KEY, false);
  const made = new Client(bridge.deps(), store, await session());
  const ends: string[] = [];
  made.onEnd(() => ends.push("ended"));
  return { client: made, store, ends };
}

test("a signed answer reads, carrying the token and a fresh nonce", async () => {
  const bridge = new FakeBridge(() => ({ status: 200, body: '{"id":"02ab"}', signedBy: KEY }));
  const { client: made } = await client(bridge);
  assert.deepEqual(await made.send("GET", "/api/node"), { kind: "ok", status: 200, body: { id: "02ab" } });
  await made.send("GET", "/api/node");
  const [first, second] = bridge.sent;
  assert.equal(first?.headers.authorization, `Bearer ${TOKEN}`);
  assert.ok(/^[0-9a-f]{32}$/.test(first?.headers["tender-nonce"] ?? ""));
  assert.ok(first?.headers["tender-nonce"] !== second?.headers["tender-nonce"]);
});

for (const [name, reply] of [
  ["a fetch that rejects with a TypeError", () => new TypeError("Failed to fetch")],
  ["a 401", () => ({ status: 401, body: problem("/problems/web-unauthorized", 401), signedBy: KEY })],
  ["an unsigned answer", () => ({ status: 200, body: "{}" })],
  ["an answer whose MAC fails the key", () => ({ status: 200, body: "{}", signedBy: "33".repeat(32) })],
] as const) {
  test(`${name} ends the session: it forgets the token and key and sends nothing more`, async () => {
    const bridge = new FakeBridge(reply);
    const { client: made, store, ends } = await client(bridge);
    assert.deepEqual(await made.send("GET", "/api/balance"), { kind: "ended" });
    assert.equal(store.items.size, 0);
    assert.deepEqual(ends, ["ended"]);
    assert.deepEqual(await made.send("GET", "/api/balance"), { kind: "ended" });
    assert.equal(bridge.sent.length, 1);
    assert.equal(made.ended, true);
  });
}

test("the page's own abort does not end the session", async () => {
  const bridge = new FakeBridge(() => new DOMException("aborted", "AbortError"));
  const { client: made, store, ends } = await client(bridge);
  assert.deepEqual(await made.send("GET", "/api/balance"), { kind: "aborted" });
  assert.equal(store.items.size, 3);
  assert.deepEqual(ends, []);
});

test("a read the daemon fails is read again a second later, and says it was retried", async () => {
  let calls = 0;
  const bridge = new FakeBridge(() =>
    calls++ === 0
      ? { status: 502, body: problem(DAEMON_UNREACHABLE, 502), signedBy: KEY }
      : { status: 200, body: '{"id":"02ab"}', signedBy: KEY },
  );
  const { client: made } = await client(bridge);
  const failing: string[] = [];
  const read = await made.read("/api/node", (failed) => failing.push(failed.type));
  assert.deepEqual(read, { answer: { kind: "ok", status: 200, body: { id: "02ab" } }, retried: true });
  assert.deepEqual(failing, [DAEMON_UNREACHABLE]);
  assert.deepEqual(bridge.slept, [1_000]);
});

test("a POST the daemon fails is not sent again, and the sent type says it may have been made", async () => {
  for (const [type, made] of [
    [DAEMON_FAILED, true],
    [DAEMON_UNREACHABLE, false],
  ] as const) {
    const bridge = new FakeBridge(() => ({ status: 502, body: problem(type, 502), signedBy: KEY }));
    const { client: posting } = await client(bridge);
    const answer = await posting.send("POST", "/api/invoices", { amount_msat: "1000" });
    assert.ok(answer.kind === "problem");
    assert.equal(mayHaveBeenMade(answer.problem), made);
    assert.deepEqual(bridge.slept, []);
    assert.equal(bridge.sent.length, 1);
    assert.equal(bridge.sent[0]?.headers["content-type"], "application/json");
  }
});

test("a signed answer that is not JSON breaks the contract and keeps the session", async () => {
  const bridge = new FakeBridge(() => ({ status: 200, body: "{", signedBy: KEY }));
  const { client: made } = await client(bridge);
  const answer = await made.send("GET", "/api/node");
  assert.equal(answer.kind, "broken");
  assert.equal(made.ended, false);
});

test("a retired client's 401 forgets nothing and tells no one, as a newer session owns the store", async () => {
  const bridge = new FakeBridge(() => ({ status: 401, body: problem("/problems/web-unauthorized", 401), signedBy: KEY }));
  const { client: made, store, ends } = await client(bridge);
  const sent = made.send("GET", "/api/node");
  made.retire();
  keep(store, "66".repeat(32), "77".repeat(32), false);
  assert.deepEqual(await sent, { kind: "ended" });
  assert.equal(store.getItem("tender-web.token"), "66".repeat(32));
  assert.deepEqual(ends, []);
  assert.deepEqual(await made.send("GET", "/api/node"), { kind: "ended" });
  assert.equal(bridge.sent.length, 1);
});

test("a read that joins a retry while it sleeps is answered by the next request, and is not retried", async () => {
  let up = false;
  const bridge = new FakeBridge(() =>
    up
      ? { status: 200, body: '{"id":"02ab"}', signedBy: KEY }
      : { status: 502, body: problem(DAEMON_UNREACHABLE, 502), signedBy: KEY },
  );
  let wake: () => void = () => undefined;
  const asleep = new Promise<void>((resolve) => {
    wake = resolve;
  });
  let sleeping = false;
  const deps = {
    ...bridge.deps(),
    sleep: async (millis: number) => {
      bridge.log.push(`sleep ${millis}`);
      sleeping = true;
      await asleep;
    },
  };
  const store = new MemoryStore();
  keep(store, TOKEN, KEY, false);
  const made = new Client(deps, store, await session());
  const told: string[] = [];
  const first = made.read("/api/node", () => told.push("first"));
  await until(() => sleeping);
  const second = made.read("/api/node", () => told.push("second"));
  up = true;
  wake();
  const [one, two] = await Promise.all([first, second]);
  assert.deepEqual(one, { answer: { kind: "ok", status: 200, body: { id: "02ab" } }, retried: true });
  assert.deepEqual(two, { ...one, retried: false });
  assert.deepEqual(told, ["first"]);
  assert.deepEqual(bridge.log, ["GET /api/node", "sleep 1000", "GET /api/node"]);
});

test("a read that joins while a retry is in flight is answered by the next request, sent at once", async () => {
  let calls = 0;
  let joiner: Promise<Read> | null = null;
  const told: string[] = [];
  const holder: { client: Client | null } = { client: null };
  const bridge = new FakeBridge(() => {
    calls += 1;
    if (calls === 1) {
      return { status: 502, body: problem(DAEMON_UNREACHABLE, 502), signedBy: KEY };
    }
    if (calls === 2) {
      joiner = holder.client?.read("/api/node", () => told.push("joiner")) ?? null;
      return { status: 200, body: '{"id":"02aa"}', signedBy: KEY };
    }
    return { status: 200, body: '{"id":"02bb"}', signedBy: KEY };
  });
  const { client: made } = await client(bridge);
  holder.client = made;
  const first = await made.read("/api/node", () => told.push("first"));
  assert.deepEqual(first.answer, { kind: "ok", status: 200, body: { id: "02aa" } });
  assert.ok(joiner !== null);
  assert.deepEqual(await (joiner as Promise<Read>), { answer: { kind: "ok", status: 200, body: { id: "02bb" } }, retried: false });
  assert.deepEqual(bridge.log, ["GET /api/node", "sleep 1000", "GET /api/node", "GET /api/node"]);
  assert.deepEqual(told, ["first"]);
});

test("a read that joins while a retry is in flight is told when that retry fails", async () => {
  let calls = 0;
  const told: string[] = [];
  const holder: { client: Client | null } = { client: null };
  const bridge = new FakeBridge(() => {
    calls += 1;
    if (calls === 2) {
      void holder.client?.read("/api/node", () => told.push("joiner"));
    }
    return calls < 3
      ? { status: 502, body: problem(DAEMON_UNREACHABLE, 502), signedBy: KEY }
      : { status: 200, body: '{"id":"02ab"}', signedBy: KEY };
  });
  const { client: made } = await client(bridge);
  holder.client = made;
  await made.read("/api/node", () => told.push("first"));
  assert.deepEqual(told, ["first", "first", "joiner"]);
});

test("a read while one is in flight and not yet retried sends its own request", async () => {
  const bridge = new FakeBridge(() => ({ status: 200, body: '{"id":"02ab"}', signedBy: KEY }));
  const { client: made } = await client(bridge);
  const first = made.read("/api/node", () => assert.ok(false, "not failing"));
  const second = made.read("/api/node", () => assert.ok(false, "not failing"));
  assert.ok(first !== second);
  await Promise.all([first, second]);
  assert.deepEqual(bridge.log, ["GET /api/node", "GET /api/node"]);
});

test("a read made just as a retry of its path succeeds is answered by a request of its own", async () => {
  let calls = 0;
  const bridge = new FakeBridge(() =>
    calls++ === 0
      ? { status: 502, body: problem(DAEMON_UNREACHABLE, 502), signedBy: KEY }
      : { status: 200, body: '{"id":"02ab"}', signedBy: KEY },
  );
  const { client: made } = await client(bridge);
  const again = made.read("/api/node", () => undefined).then(() => made.read("/api/node", () => undefined));
  const hung = new Promise<"hung">((resolve) => setTimeout(() => resolve("hung"), 1000));
  const answered = await Promise.race([again, hung]);
  assert.deepEqual(answered, { answer: { kind: "ok", status: 200, body: { id: "02ab" } }, retried: false });
  assert.deepEqual(bridge.log, ["GET /api/node", "sleep 1000", "GET /api/node", "GET /api/node"]);
});

test("after a daemon restart, two paths retrying settle into one sleep each, and only a read it failed says retried", async () => {
  let up = false;
  const bridge = new FakeBridge(() =>
    up
      ? { status: 200, body: '{"id":"02ab"}', signedBy: KEY }
      : { status: 502, body: problem(DAEMON_UNREACHABLE, 502), signedBy: KEY },
  );
  const deps = {
    ...bridge.deps(),
    sleep: async (millis: number) => {
      bridge.log.push(`sleep ${millis}`);
      up = true;
    },
  };
  const store = new MemoryStore();
  keep(store, TOKEN, KEY, false);
  const made = new Client(deps, store, await session());
  const paths = ["/api/node", "/api/balance"];
  let rereads = 0;
  let reading = 0;
  // As the page does: a retried read reads everything again; capped, so a regression ends.
  const read = async (path: string): Promise<Read> => {
    reading += 1;
    const answered = await made.read(path, () => undefined);
    reading -= 1;
    if (answered.retried && ++rereads < 20) {
      void Promise.all(paths.map(read));
    }
    return answered;
  };
  await Promise.all(paths.map(read));
  await until(() => reading === 0);
  await settle();
  const sent = bridge.sent.length;
  assert.equal(rereads, 2);
  assert.equal(bridge.log.filter((line) => line === "sleep 1000").length, 2);
  assert.ok(bridge.sent.length <= 8, String(bridge.sent.length));
  const fresh = made.read("/api/node", () => assert.ok(false, "not failing"));
  assert.deepEqual(await fresh, { answer: { kind: "ok", status: 200, body: { id: "02ab" } }, retried: false });
  assert.equal(bridge.sent.length, sent + 1);
});

test("a problem's numbers are read from the daemon's fields and said after its detail", () => {
  const read = (fixture("problems") as unknown[]).map(readProblem);
  assert.deepEqual(
    read.map((each) => [each?.estimateSatPerKvb, each?.minFeeRateSatPerKvb, each?.limitSatPerKvb, each?.limitMsat, each?.maxMsat]),
    [
      [10_000, null, null, null, null],
      [60_000, null, 50_000, null, null],
      [null, 11_000, null, null, null],
      [null, null, null, 294_000n, null],
      [null, null, null, null, 80_000_000n],
      [null, null, null, null, null],
    ],
  );
  assert.deepEqual(
    read.map((each) => each?.splice ?? null),
    [null, null, null, null, null, { txid: "ee".repeat(32), confirmations: 2 }],
  );
  assert.deepEqual(
    read.map((each) => (each === null ? null : said(each).slice(`${each.title}: ${each.detail}`.length))),
    [
      " Estimate: 10 sat/vB.",
      " Estimate: 60 sat/vB. Fee rate limit: 50 sat/vB.",
      " Minimum fee rate: 11 sat/vB.",
      " Limit: 294 sat.",
      " Maximum: 80000 sat.",
      ` Splice ${"ee".repeat(32)}, confirmations: 2.`,
    ],
  );
});

test("a close is posted to its channel's route with its mode", async () => {
  const bridge = new FakeBridge(() => ({ status: 200, body: "{}", signedBy: KEY }));
  const client = new Client(bridge.deps(), new MemoryStore(), await session());
  await client.closeChannel("c3".repeat(32), "force");
  assert.deepEqual(
    bridge.sent.map((each) => [each.method, each.url, each.body]),
    [["POST", `/api/channels/${"c3".repeat(32)}/close`, '{"mode":"force"}']],
  );
});

test("a number of a problem that does not read is absent, and the problem still reads", () => {
  const body = { type: "t", title: "t", status: 422, detail: "d" };
  for (const value of [0, -1, 1.5, "7", null, Number.MAX_SAFE_INTEGER + 1]) {
    const read = readProblem({ ...body, estimate_sat_per_kvb: value, min_fee_rate_sat_per_kvb: value, limit_sat_per_kvb: value });
    assert.deepEqual([read?.estimateSatPerKvb, read?.minFeeRateSatPerKvb, read?.limitSatPerKvb], [null, null, null], String(value));
  }
  for (const value of [1000, "-1", "1.5", "", "18446744073709551616", null]) {
    const read = readProblem({ ...body, limit_msat: value, min_msat: value, max_msat: value, required_balance_msat: value });
    assert.deepEqual([read?.limitMsat, read?.minMsat, read?.maxMsat, read?.requiredBalanceMsat], [null, null, null, null], String(value));
  }
  const lnurlRange = readProblem({ ...body, min_msat: "1000", max_msat: "50000", required_balance_msat: "51000" });
  assert.ok(lnurlRange);
  assert.equal(
    said(lnurlRange),
    "t: d Minimum: 1 sat. Maximum: 50 sat. Required balance: 51 sat.",
  );
});

test("a Location names a payment or an on-chain send only by its exact path", () => {
  const body = new TextEncoder().encode(problem("/problems/t", 409));
  const hash = "ab".repeat(32);
  for (const [location, payment, onchain] of [
    [`/api/payments/${hash}`, hash, null],
    [`/api/onchain-payments/${hash}`, null, hash],
    [`/api/onchain-payments/${hash}/bump`, null, null],
    [`/api/onchain-payments/${hash.toUpperCase()}`, null, null],
    [`https://example.com/api/onchain-payments/${hash}`, null, null],
    [null, null, null],
  ] as const) {
    const answer = parsed(409, body, location);
    assert.ok(answer.kind === "problem");
    assert.deepEqual([answer.payment, answer.onchainPayment], [payment, onchain], String(location));
  }
});
