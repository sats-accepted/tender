// Spec 01, The web bridge: a code entered, its id and the exchange that opens a session.

import assert from "node:assert/strict";
import { test } from "node:test";

import { keep, kept } from "./api.js";
import { FakeBridge, MemoryStore, bytes, fixture, problem } from "./fakes.test.js";
import { codeOf, exchange, linkId } from "./session.js";

const subtle = globalThis.crypto.subtle;
const { link } = fixture("vectors") as { link: { code: string; id: string; origin: string } };
const NEW_TOKEN = "44".repeat(32);
const NEW_KEY = "55".repeat(32);
const OPENED = JSON.stringify({ token: NEW_TOKEN, key: NEW_KEY, can_send: false });

test("an entry is a code only as 64 lowercase hex digits, surrounding whitespace aside", () => {
  const code = "ab".repeat(32);
  assert.deepEqual(codeOf(code), bytes(code));
  assert.deepEqual(codeOf(` \t${code}\r\n`), bytes(code));
  for (const entered of [
    "",
    `#code=${code}`,
    `Code: ${code}`,
    code.toUpperCase(),
    code.slice(2),
    `${code}x`,
    `${code.slice(32)} ${code.slice(32)}`,
  ]) {
    assert.equal(codeOf(entered), null, entered);
  }
});

test("a link's id is the bridge's: the SHA-256 of tender-web/id, the origin and the code", async () => {
  assert.equal(await linkId(subtle, link.origin, bytes(link.code)), link.id);
  assert.ok((await linkId(subtle, "http://127.0.0.1:8081", bytes(link.code))) !== link.id);
});

test("the exchange sends the id and never the code, and gives the session its signed 200 holds", async () => {
  const bridge = new FakeBridge(() => ({ status: 200, body: OPENED, signedBy: link.code }));
  const store = new MemoryStore();
  const exchanged = await exchange(bridge.deps(), store, link.origin, bytes(link.code));
  assert.equal(exchanged.kind, "opened");
  assert.equal(exchanged.kind === "opened" && exchanged.session.token, NEW_TOKEN);
  assert.equal(exchanged.kind === "opened" && exchanged.keyHex, NEW_KEY);
  assert.equal(bridge.sent.length, 1);
  const [sent] = bridge.sent;
  assert.equal(sent?.url, "/session");
  assert.equal(sent?.body, JSON.stringify({ id: link.id }));
  assert.ok(!JSON.stringify(bridge.sent).includes(link.code));
  assert.equal(store.items.size, 0);
});

test("whether a session may send is what the signed exchange says, kept for a reload", async () => {
  for (const canSend of [false, true]) {
    const body = JSON.stringify({ token: NEW_TOKEN, key: NEW_KEY, can_send: canSend });
    const store = new MemoryStore();
    const exchanged = await exchange(new FakeBridge(() => ({ status: 200, body, signedBy: link.code })).deps(), store, link.origin, bytes(link.code));
    assert.ok(exchanged.kind === "opened");
    assert.equal(exchanged.session.canSend, canSend);
    keep(store, exchanged.session.token, exchanged.keyHex, exchanged.session.canSend);
    assert.equal((await kept(store, subtle))?.canSend, canSend);
  }
  for (const bad of [null, "1", "TRUE", ""]) {
    const store = new MemoryStore();
    keep(store, NEW_TOKEN, NEW_KEY, true);
    if (bad === null) {
      store.removeItem("tender-web.can-send");
    } else {
      store.setItem("tender-web.can-send", bad);
    }
    assert.equal(await kept(store, subtle), null);
  }
});

test("a new code forgets the session a tab holds, and the exchange keeps none, opened or not", async () => {
  const store = new MemoryStore();
  keep(store, "66".repeat(32), "77".repeat(32), true);
  await exchange(new FakeBridge(() => ({ status: 200, body: OPENED, signedBy: link.code })).deps(), store, link.origin, bytes(link.code));
  assert.equal(store.items.size, 0);
  keep(store, "66".repeat(32), "77".repeat(32), true);
  await exchange(new FakeBridge(() => ({ status: 401, body: problem("/problems/web-link-unknown", 401) })).deps(), store, link.origin, bytes(link.code));
  assert.equal(store.items.size, 0);
});

test("an answer that does not verify under the code opens nothing and says only that the link is not live", async () => {
  for (const reply of [
    { status: 200, body: OPENED },
    { status: 200, body: OPENED, signedBy: "88".repeat(32) },
    { status: 401, body: problem("/problems/web-link-unknown", 401) },
    { status: 401, body: problem("/problems/web-link-used", 401) },
    { status: 200, body: '{"token":"44"}', signedBy: link.code },
    { status: 200, body: JSON.stringify({ token: NEW_TOKEN, key: NEW_KEY }), signedBy: link.code },
    { status: 200, body: JSON.stringify({ token: NEW_TOKEN, key: NEW_KEY, can_send: "true" }), signedBy: link.code },
  ]) {
    const store = new MemoryStore();
    assert.deepEqual(await exchange(new FakeBridge(() => reply).deps(), store, link.origin, bytes(link.code)), { kind: "notLive" });
    assert.equal(store.items.size, 0);
  }
});

test("a link already used is said so only when that answer verifies under the code", async () => {
  const bridge = new FakeBridge(() => ({ status: 401, body: problem("/problems/web-link-used", 401), signedBy: link.code }));
  assert.deepEqual(await exchange(bridge.deps(), new MemoryStore(), link.origin, bytes(link.code)), { kind: "used" });
});

test("a bridge that cannot be reached is said so", async () => {
  const bridge = new FakeBridge(() => new TypeError("Failed to fetch"));
  assert.deepEqual(await exchange(bridge.deps(), new MemoryStore(), link.origin, bytes(link.code)), { kind: "unreachable" });
});
