// Spec 01, The web bridge: an on-chain send's page and its fee bump.

import assert from "node:assert/strict";
import { test } from "node:test";

import { type Answer, DAEMON_FAILED, DAEMON_UNREACHABLE, parsed } from "./api.js";
import * as decode from "./decode.js";
import type { OnchainPayment, StreamEvent } from "./domain.js";
import { fixture, settle } from "./fakes.test.js";
import { OnchainDetailFlow, type View, refusedBump } from "./onchain_detail.js";

interface Wire {
  readonly id: string;
  readonly state: string;
  readonly txid?: string;
  readonly bump_id?: string;
}

const payments = fixture("onchain-payments") as Wire[];
function wire(state: string): Wire {
  const found = payments.find((payment) => payment.state === state);
  assert.ok(found);
  return found;
}

const CONFIRMING = wire("confirming");
const ID = CONFIRMING.id;
const REPLACED = { ...CONFIRMING, txid: "e".repeat(64) };
const IN_PROGRESS = "/problems/onchain-payment-bump-in-progress";
const UNSURE = "The bump request may have been made; outcome unknown. Check again or retry.";
const ACCEPTED = "The bump request was accepted, but reading the send failed; outcome unknown.";
const INTERRUPTED = "Stream interrupted while waiting for bump; outcome unknown. You can check again or retry.";
const NEGOTIATING = "Fee bump negotiating…";
const FAILED = "Bump failed: peer_disconnected.";
const EARLIER = "Earlier bump outcome is still unknown.";

function ok(body: unknown = CONFIRMING): Answer {
  return { kind: "ok", status: 200, body };
}

function refusal(type: string, status: number): Answer {
  return parsed(status, new TextEncoder().encode(JSON.stringify({ type, title: "t", status, detail: "d" })), null);
}

const unreadable = refusal("/problems/record-failed", 500);

const bumpFailed: StreamEvent = {
  kind: "changed",
  name: "onchain_payment_bump_failed",
  path: `/onchain-payments/${ID}`,
  failure: { reason: "peer_disconnected", lspFee: null },
  held: null,
  bumpId: null,
  closed: null,
};
const lagged: StreamEvent = { kind: "lagged", missed: 1 };

interface Call {
  readonly path: string;
  readonly answer: (answer: Answer) => void;
  readonly fail: (error: unknown) => void;
}

function harness(canSend = true) {
  const reads: ((payment: OnchainPayment | null) => void)[] = [];
  const gets: Call[] = [];
  const posts: (Call & { body: unknown })[] = [];
  const views: View[] = [];
  const failures: unknown[] = [];
  const flow = new OnchainDetailFlow({
    id: ID,
    canSend,
    read: () => new Promise((resolve) => reads.push(resolve)),
    get: (path) => new Promise((answer, fail) => gets.push({ path, answer, fail })),
    post: (path, body) => new Promise((answer, fail) => posts.push({ path, body, answer, fail })),
    show: (view) => views.push(view),
    failed: (error) => failures.push(error),
  });
  const last = (): View => {
    const view = views.at(-1);
    assert.ok(view);
    return view;
  };
  const read = async (body: Wire | null, index = reads.length - 1): Promise<void> => {
    reads[index]?.(body === null ? null : decode.onchainPayment(body));
    await settle();
  };
  const answer = async (calls: Call[], given: Answer): Promise<void> => {
    calls.at(-1)?.answer(given);
    await settle();
  };
  const get = (given: Answer) => answer(gets, given);
  const post = (given: Answer) => answer(posts, given);
  return { flow, reads, gets, posts, views, failures, last, read, get, post };
}

/** A harness showing a confirming send. */
async function shown() {
  const made = harness();
  made.flow.refresh();
  await made.read(CONFIRMING);
  return made;
}

/** A harness whose bump is posted and unanswered. */
async function posted() {
  const made = await shown();
  void made.flow.bump("7");
  await made.get(ok());
  return made;
}

/** A harness waiting on a negotiating bump. */
async function negotiating() {
  const made = await posted();
  await made.post(ok());
  await made.get(ok());
  assert.deepEqual([made.last().phase, made.last().note], ["negotiating", NEGOTIATING]);
  return made;
}

test("a bump reads the send, posts once, and reads it again", async () => {
  const { flow, gets, posts, last, get, post } = await shown();
  void flow.bump(" 7 ");
  void flow.bump("8");
  assert.equal(last().phase, "submitting");
  assert.equal(posts.length, 0);
  assert.equal(gets[0]?.path, `/api/onchain-payments/${ID}`);
  await get(ok());
  assert.equal(posts[0]?.path, `/api/onchain-payments/${ID}/bump`);
  assert.deepEqual(posts[0]?.body, { fee_rate_sat_per_kvb: 7000 });
  await post(ok());
  await get(ok(REPLACED));
  assert.deepEqual([last().phase, last().note], ["idle", `Replaced with txid ${REPLACED.txid}.`]);
  assert.deepEqual([gets.length, posts.length], [2, 1]);
});

test("a rate under 0.1 sat/vB or finer than sat/kvB reads and posts nothing", async () => {
  const { flow, gets, last } = await shown();
  for (const rate of ["", "0", "0.099", "0.1234", "-1", "1e3", "9007199254740992"]) {
    void flow.bump(rate);
    assert.deepEqual([last().phase, last().note], ["idle", "Enter at least 0.1 sat/vB."]);
  }
  assert.equal(gets.length, 0);
});

test("no bump without the right to send or before a confirming send is shown", async () => {
  const forbidden = harness(false);
  forbidden.flow.refresh();
  await forbidden.read(CONFIRMING);
  void forbidden.flow.bump("7");
  const unread = harness();
  void unread.flow.bump("7");
  const confirmed = harness();
  confirmed.flow.refresh();
  await confirmed.read(wire("confirmed"));
  void confirmed.flow.bump("7");
  assert.deepEqual([forbidden.gets.length, unread.gets.length, confirmed.gets.length], [0, 0, 0]);
});

test("a failed pre-bump read posts nothing", async () => {
  for (const given of [refusal(DAEMON_FAILED, 502), ok({ nonsense: true }), parsed(200, new Uint8Array([123]), null)]) {
    const { flow, posts, last, get } = await shown();
    void flow.bump("7");
    await get(given);
    assert.equal(last().phase, "idle");
    assert.ok(last().note?.startsWith("Nothing was posted: "));
    assert.equal(posts.length, 0);
  }
});

test("a send no longer confirming is shown, and nothing is posted", async () => {
  const { flow, posts, last, get } = await shown();
  void flow.bump("7");
  await get(ok(wire("confirmed")));
  assert.equal(last().payment?.state.kind, "confirmed");
  assert.deepEqual([last().phase, posts.length], ["idle", 0]);
});

test("a failure reported before the 200 or during the read after it is said", async () => {
  for (const early of [true, false]) {
    const { flow, last, get, post } = await posted();
    if (early) {
      flow.event(bumpFailed);
    }
    await post(ok());
    if (!early) {
      flow.event(bumpFailed);
    }
    await get(ok());
    assert.deepEqual([last().phase, last().note], ["idle", FAILED], String(early));
  }
});

test("a replacement outranks a buffered failure and an interruption", async () => {
  const { flow, last, get, post } = await posted();
  flow.event(bumpFailed);
  flow.streamOpened();
  await post(ok());
  await get(ok(REPLACED));
  assert.equal(last().note, `Replaced with txid ${REPLACED.txid}.`);
});

test("a terminal state after the 200 ends the bump", async () => {
  for (const state of ["confirmed", "conflicted", "failed"]) {
    const { last, get, post } = await posted();
    await post(ok());
    await get(ok(wire(state)));
    assert.equal(last().phase, "idle", state);
    assert.ok(last().note !== null);
  }
});

test("an interruption during the post or the read after it leaves the outcome unknown", async () => {
  for (const early of [true, false]) {
    for (const interrupt of [(flow: OnchainDetailFlow) => flow.streamOpened(), (flow: OnchainDetailFlow) => flow.event(lagged)]) {
      const { flow, last, get, post } = await posted();
      if (early) {
        interrupt(flow);
      }
      await post(ok());
      if (!early) {
        interrupt(flow);
      }
      await get(ok());
      assert.deepEqual([last().phase, last().note], ["unknown", INTERRUPTED]);
    }
  }
});

test("an interruption while negotiating reads once, and is unknown unless that read shows an end", async () => {
  for (const [given, phase] of [
    [ok(), "unknown"],
    [refusal(DAEMON_FAILED, 502), "unknown"],
    [ok(REPLACED), "idle"],
  ] as const) {
    for (const interrupt of [(flow: OnchainDetailFlow) => flow.streamOpened(), (flow: OnchainDetailFlow) => flow.event(lagged)]) {
      const { flow, gets, last, get } = await negotiating();
      interrupt(flow);
      assert.equal(gets.length, 3);
      await get(given);
      assert.equal(last().phase, phase);
      if (phase === "unknown") {
        assert.ok(last().note?.startsWith(INTERRUPTED));
      }
    }
  }
});

test("a healthy refresh leaves a negotiating bump negotiating", async () => {
  const { flow, posts, last, read } = await negotiating();
  flow.refresh();
  await read(CONFIRMING);
  flow.refresh();
  await read(null);
  void flow.bump("9");
  assert.deepEqual([last().phase, last().note, posts.length], ["negotiating", NEGOTIATING, 1]);
});

test("a refresh showing the end clears negotiating and unknown", async () => {
  const waiting = await negotiating();
  const unsure = await posted();
  await unsure.post(unreadable);
  for (const { flow, last, read } of [waiting, unsure]) {
    flow.refresh();
    await read(REPLACED);
    assert.deepEqual([last().phase, last().note], ["idle", `Replaced with txid ${REPLACED.txid}.`]);
  }
});

test("a failure event ends negotiating and unknown, and reads again", async () => {
  const waiting = await negotiating();
  const unsure = await posted();
  await unsure.post(refusal(IN_PROGRESS, 409));
  for (const { flow, reads, last } of [waiting, unsure]) {
    const before = reads.length;
    flow.event(bumpFailed);
    assert.deepEqual([last().phase, last().note], ["idle", FAILED]);
    assert.equal(reads.length, before + 1);
  }
});

test("a bump already in progress stays unknown", async () => {
  const { last, post, gets } = await posted();
  await post(refusal(IN_PROGRESS, 409));
  assert.deepEqual([last().phase, last().note, gets.length], ["unknown", "t: d", 1]);
});

test("a failed read after the 200 leaves the outcome unknown", async () => {
  for (const given of [refusal(DAEMON_FAILED, 502), ok({ nonsense: true })]) {
    const { last, get, post } = await posted();
    await post(ok());
    await get(given);
    assert.equal(last().phase, "unknown");
    assert.ok(last().note?.startsWith(ACCEPTED));
  }
});

const REFUSALS: [string, number, boolean][] = [
  ["/problems/malformed-body", 400, true],
  ["/problems/onchain-payment-not-confirming", 409, true],
  ["/problems/onchain-payment-not-bumpable", 409, true],
  [IN_PROGRESS, 409, false],
  ["/problems/bump-fee-rate-too-low", 422, true],
  [DAEMON_UNREACHABLE, 502, true],
  [DAEMON_FAILED, 502, false],
  ["/problems/bump-refused", 503, true],
  ["/problems/channel-unusable", 503, true],
  ["/problems/lsp-unavailable", 503, true],
  ["/problems/splice-starting", 503, true],
  ["/problems/onchain-payment-busy", 503, true],
  ["/problems/unfinished", 503, false],
  ["/problems/lost", 503, false],
  ["/problems/unsettled", 503, false],
  ["/problems/record-failed", 500, false],
  ["/problems/not-found", 404, false],
];

test("only the listed refusals prove that no bump started", () => {
  for (const [type, status, refused] of REFUSALS) {
    assert.equal(refusedBump(refusal(type, status)), refused, `${status} ${type}`);
  }
});

test("a refusal is idle, anything else unknown, and both can be pressed again", async () => {
  const cases: [Answer, string][] = [
    ...REFUSALS.filter(([type]) => type !== IN_PROGRESS).map(
      ([type, status, refused]): [Answer, string] => [refusal(type, status), refused ? "idle" : "unknown"],
    ),
    [ok({ nonsense: true }), "unknown"],
    [parsed(200, new Uint8Array([123]), null), "unknown"],
    [{ kind: "aborted" }, "unknown"],
  ];
  for (const [given, phase] of cases) {
    const { flow, gets, last, post } = await posted();
    await post(given);
    assert.equal(last().phase, phase);
    if (phase === "unknown") {
      assert.ok(last().note?.endsWith(UNSURE));
    }
    void flow.bump("8");
    assert.deepEqual([last().phase, gets.length], ["submitting", 2]);
  }
});

test("a post that throws is unknown and reported", async () => {
  const { posts, failures, last } = await posted();
  posts[0]?.fail(new Error("broke"));
  await settle();
  assert.deepEqual([last().phase, last().note, failures.length], ["unknown", UNSURE, 1]);
});

test("a slow read after the 200 does not undo a newer read's replacement", async () => {
  const { flow, last, read, get, post } = await posted();
  await post(ok());
  flow.refresh();
  await read(REPLACED);
  await get(ok(CONFIRMING));
  assert.deepEqual([last().phase, last().note], ["idle", `Replaced with txid ${REPLACED.txid}.`]);
  assert.deepEqual(last().payment, decode.onchainPayment(REPLACED));
});

test("an older refresh never replaces a newer one's", async () => {
  const { flow, last, read } = harness();
  flow.refresh();
  flow.refresh();
  await read(wire("confirmed"), 1);
  await read(CONFIRMING, 0);
  assert.equal(last().payment?.state.kind, "confirmed");
});

test("answers after leave are dropped", async () => {
  const before = await shown();
  void before.flow.bump("7");
  const during = await posted();
  const after = await posted();
  await after.post(ok());
  const interrupted = await negotiating();
  interrupted.flow.streamOpened();
  for (const [made, finish] of [
    [before, () => before.get(ok())],
    [during, () => during.post(ok())],
    [after, () => after.get(ok(REPLACED))],
    [interrupted, () => interrupted.get(ok())],
  ] as const) {
    made.flow.leave();
    const seen = [made.views.length, made.gets.length, made.posts.length];
    await finish();
    assert.deepEqual([made.views.length, made.gets.length, made.posts.length], seen);
  }
  const lateFailures: unknown[] = [];
  let rejectRead: ((error: unknown) => void) | null = null;
  const rejected = new OnchainDetailFlow({
    id: ID,
    canSend: true,
    read: () => new Promise((_, reject) => { rejectRead = reject; }),
    get: () => Promise.resolve(ok()),
    post: () => Promise.resolve(ok()),
    show: () => {},
    failed: (error) => lateFailures.push(error),
  });
  rejected.refresh();
  rejected.leave();
  (rejectRead as ((error: unknown) => void) | null)?.(new Error("late"));
  await settle();
  assert.equal(lateFailures.length, 0);
});

test("a newer refresh overtaking the pre-bump read prevents stale posts and stale pre-bump txids", async () => {
  const confirmed = await shown();
  void confirmed.flow.bump("7");
  confirmed.flow.refresh();
  await confirmed.read(wire("confirmed"));
  await confirmed.get(ok(CONFIRMING));
  assert.deepEqual([confirmed.posts.length, confirmed.last().phase], [0, "idle"]);
  assert.equal(confirmed.last().note, "Nothing was posted: the send is confirmed.");

  const replaced = await shown();
  void replaced.flow.bump("7");
  replaced.flow.refresh();
  await replaced.read(REPLACED);
  await replaced.get(ok(CONFIRMING));
  assert.equal(replaced.posts.length, 1);
  await replaced.post(ok(REPLACED));
  await replaced.get(ok(REPLACED));
  assert.equal(replaced.last().phase, "negotiating");
});

test("a bump-failed event for another send is ignored, and 422 min_fee_rate_sat_per_kvb is surfaced", async () => {
  const { flow, last, reads } = await negotiating();
  const beforeReads = reads.length;
  flow.event({
    kind: "changed",
    name: "onchain_payment_bump_failed",
    path: `/onchain-payments/${"99".repeat(32)}`,
    failure: { reason: "peer_disconnected", lspFee: null },
    held: null,
    bumpId: null,
    closed: null,
  });
  assert.deepEqual([last().phase, reads.length], ["negotiating", beforeReads]);

  const { last: tooLow, post } = await posted();
  const body = new TextEncoder().encode(
    JSON.stringify({
      type: "/problems/bump-fee-rate-too-low",
      title: "The bump fee rate is below the replacement minimum",
      status: 422,
      detail: "Raise fee_rate_sat_per_kvb to at least min_fee_rate_sat_per_kvb.",
      min_fee_rate_sat_per_kvb: 14000,
    }),
  );
  await post(parsed(422, body, null));
  assert.equal(tooLow().phase, "idle");
  assert.ok(tooLow().note?.includes("14 sat/vB"), tooLow().note ?? "missing note");
});

/** A harness pressing again after a bump whose outcome is unknown. */
async function retrying() {
  const made = await posted();
  await made.post(unreadable);
  void made.flow.bump("8");
  return made;
}

test("a retry whose pre-bump read fails stays unknown, and a late failure still ends it", async () => {
  for (const given of [refusal(DAEMON_FAILED, 502), ok({ nonsense: true }), "throws"] as const) {
    const { flow, gets, posts, last, get } = await retrying();
    if (given === "throws") {
      gets.at(-1)?.fail(new Error("broke"));
      await settle();
    } else {
      await get(given);
    }
    assert.deepEqual([last().phase, posts.length], ["unknown", 1]);
    assert.ok(last().note?.startsWith("Nothing was posted"), last().note ?? "missing note");
    assert.ok(last().note?.endsWith(EARLIER), last().note ?? "missing note");
    flow.event(bumpFailed);
    assert.deepEqual([last().phase, last().note], ["idle", FAILED]);
  }
});

test("a retry that is refused stays unknown, and a late failure still ends it", async () => {
  for (const given of [refusal(DAEMON_UNREACHABLE, 502), refusal("/problems/bump-fee-rate-too-low", 422)]) {
    const { flow, last, get, post } = await retrying();
    await get(ok());
    await post(given);
    assert.equal(last().phase, "unknown");
    assert.ok(last().note?.endsWith(EARLIER), last().note ?? "missing note");
    flow.event(bumpFailed);
    assert.deepEqual([last().phase, last().note], ["idle", FAILED]);
  }
});

test("a refused retry is idle where a newer read shows the earlier bump over", async () => {
  const { flow, last, read, get, post } = await retrying();
  await get(ok());
  flow.refresh();
  await read(REPLACED);
  await post(refusal(DAEMON_UNREACHABLE, 502));
  assert.deepEqual([last().phase, last().note], ["idle", `Replaced with txid ${REPLACED.txid}.`]);
});

test("a failure reported during a retry that starts no bump is said", async () => {
  for (const given of [refusal(DAEMON_FAILED, 502), ok(wire("confirmed")), { kind: "ended" } as const]) {
    const { flow, posts, last, get } = await retrying();
    flow.event(bumpFailed);
    await get(given);
    assert.deepEqual([last().phase, posts.length], ["idle", 1]);
    assert.ok(last().note?.endsWith(FAILED), last().note ?? "missing note");
  }
  const { flow, last, get, post } = await retrying();
  await get(ok());
  flow.event(bumpFailed);
  await post(refusal(DAEMON_UNREACHABLE, 502));
  assert.equal(last().phase, "idle");
  assert.ok(last().note?.endsWith(FAILED), last().note ?? "missing note");
});

const OLDER = "a".repeat(32);
const OURS = "b".repeat(32);
const showing = (bumpId: string): Answer => ok({ ...CONFIRMING, bump_id: bumpId });
const failureOf = (bumpId: string): StreamEvent => ({ ...bumpFailed, bumpId });

/** A harness whose bump is posted and unanswered, on a send showing an older bump's id. */
async function postedOverOlder() {
  const made = harness();
  made.flow.refresh();
  await made.read({ ...CONFIRMING, bump_id: OLDER });
  void made.flow.bump("7");
  await made.get(showing(OLDER));
  return made;
}

test("a negotiating bump ignores another bump's failure and ends on its own", async () => {
  const { flow, gets, last, get, post } = await postedOverOlder();
  await post(showing(OURS));
  await get(showing(OURS));
  const read = gets.length;
  flow.event(failureOf(OLDER));
  assert.deepEqual([last().phase, gets.length], ["negotiating", read]);
  flow.event(failureOf(OURS));
  assert.deepEqual([last().phase, last().note], ["idle", FAILED]);
});

test("a failure reported before the post's answer is judged by the id the answer names", async () => {
  for (const [reported, phase] of [[OLDER, "negotiating"], [OURS, "idle"]] as const) {
    const { flow, last, get, post } = await postedOverOlder();
    flow.event(failureOf(reported));
    await post(showing(OURS));
    await get(showing(OURS));
    assert.equal(last().phase, phase);
  }
});

test("after an unknown POST outcome the send is re-read for the bump's id before a failure counts", async () => {
  const { flow, gets, last, get, post } = await postedOverOlder();
  await post(unreadable);
  const read = gets.length;
  flow.event(failureOf(OLDER));
  assert.deepEqual([last().phase, gets.length], ["unknown", read]);

  flow.event(failureOf(OURS));
  assert.equal(gets.length, read + 1);
  await get(showing(OLDER));
  assert.equal(last().phase, "unknown");

  flow.event(failureOf(OURS));
  await get(showing(OURS));
  assert.deepEqual([last().phase, last().note], ["idle", FAILED]);
});

test("a failure reported during a post with an unknown outcome is judged after a re-read", async () => {
  const { flow, gets, last, get, post } = await postedOverOlder();
  flow.event(failureOf(OURS));
  const read = gets.length;
  await post(unreadable);
  assert.deepEqual([last().phase, gets.length], ["unknown", read + 1]);
  await get(showing(OURS));
  assert.deepEqual([last().phase, last().note], ["idle", FAILED]);
});

test("a bump refused as in progress ends on the running bump's failure", async () => {
  const { flow, last, get, post } = await postedOverOlder();
  await post(refusal(IN_PROGRESS, 409));
  flow.event(failureOf(OLDER));
  await get(showing(OLDER));
  assert.deepEqual([last().phase, last().note], ["idle", FAILED]);
});

test("a read made for an earlier press's failure never ends a later press's bump", async () => {
  const newer = "c".repeat(32);
  for (const [before, after, late] of [
    [ok(), ok(), ok()],
    [showing(OLDER), showing(newer), showing(OURS)],
  ] as const) {
    const { flow, gets, last, get, post } = await posted();
    await post(unreadable);
    flow.event(failureOf(OURS));
    const learning = gets.at(-1);
    void flow.bump("8");
    await get(before);
    await post(after);
    await get(after);
    learning?.answer(late);
    await settle();
    assert.deepEqual([last().phase, last().note], ["negotiating", NEGOTIATING]);
  }
});

test("a send that names no bump takes a named failure as its own", async () => {
  const { flow, last, get, post } = await posted();
  await post(unreadable);
  flow.event(failureOf(OURS));
  await get(ok());
  assert.deepEqual([last().phase, last().note], ["idle", FAILED]);
});

test("no read is made for a buffered failure once the send shows the bump over", async () => {
  const { flow, gets, last, read, post } = await postedOverOlder();
  flow.event(failureOf(OURS));
  flow.refresh();
  await read(REPLACED);
  const made = gets.length;
  await post(unreadable);
  assert.deepEqual([last().phase, gets.length], ["idle", made]);
});

/** A harness pressing again after a bump whose id no answer or read has given. */
async function retryingOverOlder() {
  const made = await postedOverOlder();
  await made.post(unreadable);
  void made.flow.bump("8");
  return made;
}

test("a retry that finds the send over still says the earlier bump's failure", async () => {
  const { flow, posts, last, get } = await retryingOverOlder();
  flow.event(failureOf(OURS));
  await get(ok({ ...wire("confirmed"), bump_id: OURS }));
  assert.deepEqual([last().note, posts.length], [`Nothing was posted: the send is confirmed. ${FAILED}`, 1]);
});

test("a refused retry knows the earlier bump by the id its read showed", async () => {
  for (const early of [true, false]) {
    const { flow, gets, last, get, post } = await retryingOverOlder();
    await get(showing(OURS));
    if (early) {
      flow.event(failureOf(OURS));
    }
    await post(refusal("/problems/bump-fee-rate-too-low", 422));
    if (!early) {
      const read = gets.length;
      flow.event(failureOf(OLDER));
      assert.deepEqual([last().phase, gets.length], ["unknown", read]);
      flow.event(failureOf(OURS));
      assert.deepEqual([last().phase, last().note, gets.length], ["idle", FAILED, read]);
    } else {
      assert.deepEqual([last().phase, last().note], ["idle", `t: d ${FAILED}`]);
    }
  }
});

const EARLIER_ROUND = { ...CONFIRMING, txid: "d".repeat(64) };

test("a splice handover rebases on the 200 confirming txid when an earlier round signed first", async () => {
  const { flow, last, get, post, read } = await postedOverOlder();
  const handover = { ...EARLIER_ROUND, bump_id: OURS };
  await post(ok(handover));
  await get(ok(handover));
  assert.deepEqual([last().phase, last().note], ["negotiating", NEGOTIATING]);
  const state = last().payment?.state;
  assert.equal(state?.kind === "confirming" ? state.txid : null, EARLIER_ROUND.txid);

  flow.event(failureOf(OLDER));
  assert.equal(last().phase, "negotiating");

  flow.refresh();
  await read({ ...REPLACED, bump_id: OURS });
  assert.deepEqual([last().phase, last().note], ["idle", `Replaced with txid ${REPLACED.txid}.`]);
});

test("a fast-signing splice bump replacing the rebased handover txid ends immediately", async () => {
  const { last, get, post } = await postedOverOlder();
  await post(ok({ ...EARLIER_ROUND, bump_id: OURS }));
  await get(ok({ ...REPLACED, bump_id: OURS }));
  assert.deepEqual([last().phase, last().note], ["idle", `Replaced with txid ${REPLACED.txid}.`]);
});

test("a splice handover whose post-200 read fails or throws keeps the rebased baseline and bump id", async () => {
  for (const mode of ["502", "throws"] as const) {
    const { flow, gets, failures, last, get, post, read } = await postedOverOlder();
    const handover = { ...EARLIER_ROUND, bump_id: OURS };
    await post(ok(handover));
    if (mode === "throws") {
      gets.at(-1)?.fail(new Error("broke"));
      await settle();
      assert.equal(failures.length, 1);
    } else {
      await get(refusal(DAEMON_FAILED, 502));
    }
    assert.equal(last().phase, "unknown", mode);
    assert.ok(last().note?.startsWith(ACCEPTED), `${mode}: ${last().note ?? "missing"}`);
    const state = last().payment?.state;
    assert.equal(state?.kind === "confirming" ? state.txid : null, EARLIER_ROUND.txid);

    flow.refresh();
    await read(handover);
    assert.equal(last().phase, "unknown", mode);

    flow.event(failureOf(OLDER));
    assert.equal(last().phase, "unknown", mode);

    flow.event(failureOf(OURS));
    assert.deepEqual([last().phase, last().note], ["idle", FAILED], mode);
  }
});

test("direct bumps and repeated stale bump ids keep the pre-bump txid as baseline", async () => {
  for (const answer of [ok(REPLACED), ok({ ...REPLACED, bump_id: OLDER })]) {
    const { last, get, post } = await postedOverOlder();
    await post(answer);
    await get(answer);
    assert.deepEqual([last().phase, last().note], ["idle", `Replaced with txid ${REPLACED.txid}.`]);
  }
});

test("a terminal splice handover ends immediately against the pre-bump txid", async () => {
  const { last, get, post } = await postedOverOlder();
  const confirmed = { ...wire("confirmed"), txid: REPLACED.txid, bump_id: OURS };
  await post(ok(confirmed));
  await get(ok(confirmed));
  assert.deepEqual([last().phase, last().note], ["idle", `Replaced with txid ${REPLACED.txid}; the send is confirmed.`]);
});

test("a 200 already showing replacement or terminal state settles even when the follow-up read fails or throws", async () => {
  const confirmed = { ...wire("confirmed"), txid: REPLACED.txid, bump_id: OURS };
  const cases: readonly [Wire, string][] = [
    [REPLACED, `Replaced with txid ${REPLACED.txid}.`],
    [confirmed, `Replaced with txid ${REPLACED.txid}; the send is confirmed.`],
  ];
  for (const [body, note] of cases) {
    for (const mode of ["502", "throws"] as const) {
      const { gets, failures, last, get, post } = await postedOverOlder();
      await post(ok(body));
      if (mode === "throws") {
        gets.at(-1)?.fail(new Error("broke"));
        await settle();
        assert.equal(failures.length, 1);
      } else {
        await get(refusal(DAEMON_FAILED, 502));
      }
      assert.deepEqual([last().phase, last().note], ["idle", note], `${body.state} ${mode}`);
    }
  }
});

test("a refresh started before the 200 cannot overwrite it, and a refresh during the follow-up read wins", async () => {
  const { flow, last, get, post, read } = await postedOverOlder();
  flow.refresh();
  const handover = { ...EARLIER_ROUND, bump_id: OURS };
  await post(ok(handover));
  await read(CONFIRMING, 1);
  flow.refresh();
  await read({ ...REPLACED, bump_id: OURS }, 2);
  await get(ok(handover));
  assert.deepEqual([last().phase, last().note], ["idle", `Replaced with txid ${REPLACED.txid}.`]);
  assert.deepEqual(last().payment, decode.onchainPayment({ ...REPLACED, bump_id: OURS }));
});

test("leave before a thrown follow-up read drops the error", async () => {
  const { flow, gets, views, failures, post } = await postedOverOlder();
  await post(ok({ ...EARLIER_ROUND, bump_id: OURS }));
  flow.leave();
  const shownCount = views.length;
  gets.at(-1)?.fail(new Error("broke"));
  await settle();
  assert.deepEqual([views.length, failures.length], [shownCount, 0]);
});
