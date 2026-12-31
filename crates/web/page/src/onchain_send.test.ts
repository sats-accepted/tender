// Spec 01, The web bridge: an on-chain send's requests, overrides and retries.

import assert from "node:assert/strict";
import { test } from "node:test";

import { type Answer, DAEMON_FAILED, DAEMON_UNREACHABLE, parsed } from "./api.js";
import { fixture, settle } from "./fakes.test.js";
import {
  type Fields,
  type NewOnchainPayment,
  OnchainSendFlow,
  type PreflightOnchainPayment,
  type PreflightOnchainTiers,
  type View,
  onchainRequest,
  proof,
} from "./onchain_send.js";

const EXISTING = "3".repeat(64);
const [FIRST, SECOND, THIRD] = ["01", "02", "03"].map((byte) => byte.repeat(32)) as [string, string, string];
const FIELDS: Fields = { address: "bcrt1qaddress", amount: "500", all: false };

const DUPLICATE = "/problems/onchain-payment-duplicate";
const BELOW = "/problems/fee-rate-below-estimate";
const CONFLICT = "/problems/onchain-payment-id-conflict";
const EXISTS = "/problems/onchain-payment-exists";

const [QUOTE] = fixture("onchain-preflight") as unknown[];
const [NORMAL, AT_MINIMUM, , HIGH_OVER, MEDIUM_OVER, ALL_OVER, DIRECT] = fixture("onchain-tiers") as unknown[];
const payments = fixture("onchain-payments") as { id: string; state: string }[];
const confirming = payments.find((payment) => payment.state === "confirming");
const failedPayment = payments.find((payment) => payment.state === "failed");

function ok(body: unknown, status = 200): Answer {
  return { kind: "ok", status, body };
}

function refusal(type: string, status: number, named: string | null = null): Answer {
  const location = named === null ? null : `/api/onchain-payments/${named}`;
  return parsed(status, new TextEncoder().encode(JSON.stringify({ type, title: "t", status, detail: "d" })), location);
}

interface Call {
  readonly answer: (answer: Answer) => void;
  readonly fail: (error: unknown) => void;
}

/** A flow whose requests wait until a test answers them, and whose ids count up. */
function harness() {
  const posts: (Call & { path: string; body: NewOnchainPayment })[] = [];
  const checks: (Call & { body: PreflightOnchainTiers })[] = [];
  const priced: (Call & { body: PreflightOnchainPayment })[] = [];
  const gets: (Call & { path: string })[] = [];
  const views: { view: View; locked: boolean }[] = [];
  const sent: string[] = [];
  const failures: unknown[] = [];
  let minted = 0;
  const flow = new OnchainSendFlow({
    post: (path, body) =>
      new Promise((answer, fail) => {
        if (path === "/api/onchain-payments/preflight-tiers") {
          checks.push({ body: body as PreflightOnchainTiers, answer, fail });
        } else if (path === "/api/onchain-payments/preflight") {
          priced.push({ body: body as PreflightOnchainPayment, answer, fail });
        } else {
          posts.push({ path, body: body as NewOnchainPayment, answer, fail });
        }
      }),
    get: (path) => new Promise((answer, fail) => gets.push({ path, answer, fail })),
    random: (bytes) => bytes.fill(++minted),
    show: (view, locked) => views.push({ view, locked }),
    sent: (id) => sent.push(id),
    failed: (error) => failures.push(error),
  });
  const confirm = (): Extract<View, { step: "confirm" }> & { locked: boolean } => {
    const last = views.at(-1);
    assert.ok(last?.view.step === "confirm");
    return { ...last.view, locked: last.locked };
  };
  /** Presses `run` and answers the post it makes. */
  const press = async (run: () => Promise<void>, given: Answer): Promise<NewOnchainPayment> => {
    const before = posts.length;
    void run.call(flow);
    assert.equal(posts.length, before + 1);
    posts[before]?.answer(given);
    await settle();
    return posts[before]!.body;
  };
  const check = async (given: Answer): Promise<void> => {
    void flow.check();
    gets.at(-1)?.answer(given);
    await settle();
  };
  const entered = () => {
    const view = views.at(-1)?.view;
    assert.ok(view?.step === "enter");
    return view;
  };
  /** Presses `run` for a custom rate and answers its check. */
  const price = async (run: () => Promise<void>, given: Answer = ok(QUOTE)): Promise<PreflightOnchainPayment> => {
    const before = priced.length;
    void run.call(flow);
    assert.equal(priced.length, before + 1);
    priced[before]?.answer(given);
    await settle();
    return priced[before]!.body;
  };
  /** Answers the latest check of the speeds. */
  const quote = async (given: Answer = ok(NORMAL)): Promise<void> => {
    checks.at(-1)?.answer(given);
    await settle();
  };
  return { flow, posts, checks, priced, gets, views, sent, failures, confirm, entered, press, check, price, quote };
}

/** A harness at the confirmation of `fields`. */
async function reviewed(fields: Partial<Fields> = {}, tiers: unknown = NORMAL) {
  const made = harness();
  made.flow.review({ ...FIELDS, ...fields });
  await made.quote(ok(tiers));
  return made;
}

/** A harness at the confirmation, with 2 sat/vB chosen as a custom rate. */
async function custom() {
  const made = await reviewed();
  await made.price(() => made.flow.custom("2"));
  return made;
}

const BASE = { address: "bcrt1qaddress", amount_msat: "500000" };

test("the request is an amount or all", () => {
  assert.deepEqual(onchainRequest({ address: " a ", amount: "500", all: false }), {
    kind: "ok",
    body: { address: "a", amount_msat: "500000" },
  });
  assert.deepEqual(onchainRequest({ address: "a", amount: "junk", all: true }), {
    kind: "ok",
    body: { address: "a", all: true },
  });
});

test("an empty address and a zero or partial amount are refused", () => {
  const cases: [Partial<Fields>, string, string][] = [
    [{ address: "  " }, "address", "empty"],
    [{ amount: "" }, "amount", "empty"],
    [{ amount: "0" }, "amount", "zero"],
    [{ amount: "1.5" }, "amount", "notWholeSats"],
    [{ amount: "-1" }, "amount", "notWholeSats"],
  ];
  for (const [fields, field, reason] of cases) {
    assert.deepEqual(onchainRequest({ ...FIELDS, ...fields }), { kind: "refused", field, reason });
  }
});

test("medium is chosen, else low, else nothing", async () => {
  for (const [tiers, fee] of [
    [NORMAL, { kind: "priority", priority: "medium" }],
    [AT_MINIMUM, { kind: "priority", priority: "medium" }],
    [HIGH_OVER, { kind: "priority", priority: "medium" }],
    [MEDIUM_OVER, { kind: "priority", priority: "low" }],
    [ALL_OVER, null],
    [DIRECT, { kind: "priority", priority: "medium" }],
  ]) {
    const { confirm } = await reviewed({}, tiers);
    assert.deepEqual(confirm().pending.fee, fee);
  }
});

test("with no speed to send and no custom rate, nothing is posted", async () => {
  const { flow, posts, priced } = await reviewed({}, ALL_OVER);
  void flow.send();
  flow.choose("low");
  void flow.send();
  assert.deepEqual([posts.length, priced.length], [0, 0]);
});

test("a chosen speed is sent by name under a new id; one over the limit or refused is not chosen", async () => {
  const { flow, press, confirm } = await reviewed();
  flow.choose("high");
  const sent = await press(flow.send, refusal("/problems/amount-over-maximum", 422));
  assert.deepEqual(sent, { id: SECOND, ...BASE, fee_priority: "high" });
  for (const tiers of [HIGH_OVER, DIRECT]) {
    const made = await reviewed({}, tiers);
    made.flow.choose("high");
    assert.deepEqual(made.confirm().pending.fee, { kind: "priority", priority: "medium" });
    assert.equal(confirm().pending.id, SECOND);
  }
});

test("a custom rate is checked, then sent in sat/kvB under a new id", async () => {
  const { flow, price, press, confirm } = await reviewed({}, ALL_OVER);
  const checked = await price(() => flow.custom(" 0.2 "));
  assert.deepEqual(checked, { ...BASE, fee_rate_sat_per_kvb: 200 });
  assert.equal(confirm().pending.fee?.kind, "rate");
  assert.deepEqual(await press(flow.send, refusal(DAEMON_FAILED, 502)), {
    id: SECOND,
    ...BASE,
    fee_rate_sat_per_kvb: 200,
  });
});

test("a rate that cannot be read is checked nowhere and leaves the choice", async () => {
  const { flow, priced, confirm } = await reviewed();
  await flow.custom("0.05");
  assert.equal(priced.length, 0);
  assert.equal(confirm().note, "Enter at least 0.1 sat/vB.");
  assert.deepEqual(confirm().pending.fee, { kind: "priority", priority: "medium" });
});

test("a custom rate below the estimate is used only once allowed", async () => {
  const { flow, price, press, confirm } = await reviewed();
  await price(() => flow.custom("0.2"), refusal(BELOW, 422));
  assert.equal(confirm().belowRate, 200);
  assert.deepEqual(confirm().pending.fee, { kind: "priority", priority: "medium" });
  const allowed = await price(flow.useBelowEstimate);
  assert.deepEqual(allowed, { ...BASE, fee_rate_sat_per_kvb: 200, below_estimate: true });
  assert.deepEqual([confirm().belowRate, confirm().pending.belowEstimate], [null, true]);
  assert.deepEqual(await press(flow.send, refusal(DAEMON_FAILED, 502)), { id: SECOND, ...allowed });
});

test("a refused or failed custom check keeps the choice, and a late one is dropped", async () => {
  const { flow, price, priced, views, failures, confirm } = await reviewed();
  await price(() => flow.custom("2"), refusal("/problems/amount-over-maximum", 422));
  assert.deepEqual([confirm().note, confirm().busy], ["t: d", false]);
  assert.deepEqual(confirm().pending.fee, { kind: "priority", priority: "medium" });
  void flow.custom("3");
  void flow.send();
  flow.choose("low");
  priced.at(-1)?.fail(new Error("broke"));
  await settle();
  assert.deepEqual([confirm().note, failures.length], ["The check failed.", 1]);
  void flow.custom("3");
  flow.back();
  const shown = views.length;
  priced.at(-1)?.answer(ok(QUOTE));
  await settle();
  assert.equal(views.length, shown);
});

test("the fee is not chosen again while a send may exist or its id is another's", async () => {
  for (const given of [refusal(DAEMON_FAILED, 502), refusal(CONFLICT, 409, FIRST)]) {
    const { flow, priced, press, confirm } = await reviewed();
    await press(flow.send, given);
    const before = confirm().pending;
    flow.choose("low");
    void flow.custom("2");
    assert.deepEqual(confirm().pending, before);
    assert.equal(priced.length, 0);
  }
});

test("a refused form posts nothing and mints nothing", async () => {
  const { flow, posts, checks, views, quote } = harness();
  flow.review({ ...FIELDS, address: "" });
  const refusedForm = { step: "enter", note: "Enter an address.", link: null, override: null };
  assert.deepEqual(views.at(-1), { view: refusedForm, locked: false });
  assert.equal(checks.length, 0);
  flow.review(FIELDS);
  await quote();
  const last = views.at(-1)?.view;
  assert.ok(last?.step === "confirm" && last.pending.id === FIRST);
  assert.equal(posts.length, 0);
});

test("a confirmation posts one id, once while in flight, and goes to the payment", async () => {
  const { flow, posts, sent, confirm } = await reviewed();
  void flow.send();
  void flow.send();
  flow.back();
  assert.equal(posts.length, 1);
  assert.equal(posts[0]?.path, "/api/onchain-payments");
  assert.deepEqual(posts[0]?.body, { id: FIRST, ...BASE, fee_priority: "medium" });
  assert.ok(confirm().busy && confirm().locked);
  posts[0]?.answer(ok(confirming, 201));
  await settle();
  assert.deepEqual(sent, [confirming?.id]);
});

const PROOFS: [string, number, string][] = [
  [DUPLICATE, 409, "absent"],
  ["/problems/splice-unlocked", 409, "absent"],
  [BELOW, 422, "absent"],
  ["/problems/amount-over-maximum", 422, "absent"],
  ["/problems/nothing-to-send", 422, "absent"],
  ["/problems/channel-unusable", 503, "absent"],
  ["/problems/malformed-body", 400, "silent"],
  [EXISTS, 409, "silent"],
  [CONFLICT, 409, "silent"],
  [DAEMON_UNREACHABLE, 502, "silent"],
  ["/problems/splice-starting", 503, "silent"],
  [DAEMON_FAILED, 502, "unsure"],
  ["/problems/record-failed", 500, "unsure"],
  ["/problems/lsp-unavailable", 503, "unsure"],
  ["/problems/unheard-of", 409, "unsure"],
  [DUPLICATE, 503, "unsure"],
];

test("only the listed answers prove anything about the id", () => {
  for (const [type, status, expected] of PROOFS) {
    assert.equal(proof(refusal(type, status)), expected, `${status} ${type}`);
  }
  assert.equal(proof({ kind: "aborted" }), "unsure");
  assert.equal(proof(ok({}, 201)), "unsure");
});

test("a definitive refusal leaves Back open, and links what it names", async () => {
  for (const [type, status, proven] of PROOFS.filter(([, , proven]) => proven !== "unsure")) {
    const { flow, views, press, confirm } = await reviewed();
    await press(flow.send, refusal(type, status, EXISTING));
    const view = confirm();
    assert.ok(!view.pending.mayExist && !view.locked && !view.busy, `${proven} ${type}`);
    assert.equal(view.link, EXISTING);
    flow.back();
    assert.equal(views.at(-1)?.view.step, "enter");
  }
});

test("anything else locks the confirmation to the same id and body", async () => {
  const unsure = [
    ...PROOFS.filter(([, , proven]) => proven === "unsure").map(([type, status]) => refusal(type, status)),
    ok({ nonsense: true }, 201),
    { kind: "aborted" } as const,
    parsed(500, new TextEncoder().encode("{"), null),
  ];
  for (const given of unsure) {
    const { flow, views, press, confirm } = await reviewed();
    const first = await press(flow.send, given);
    const view = confirm();
    assert.ok(view.pending.mayExist && view.locked && !view.busy);
    assert.ok(view.note?.endsWith("The request may have been made."));
    assert.equal(view.link, FIRST);
    const shown = views.length;
    flow.back();
    assert.equal(views.length, shown);
    assert.deepEqual(await press(flow.send, refusal(DAEMON_UNREACHABLE, 502)), first);
  }
});

test("a post that throws is unsure and reported", async () => {
  const { flow, posts, failures, confirm } = await reviewed();
  void flow.send();
  posts[0]?.fail(new Error("broke"));
  await settle();
  assert.ok(confirm().pending.mayExist && confirm().locked);
  assert.equal(failures.length, 1);
});

test("a silent answer after a daemon failure keeps the send sticky", async () => {
  for (const [type, status] of [
    [DAEMON_UNREACHABLE, 502],
    ["/problems/splice-starting", 503],
    ["/problems/malformed-body", 400],
    [EXISTS, 409],
  ] as const) {
    const { flow, views, press, confirm } = await reviewed();
    await press(flow.send, refusal(DAEMON_FAILED, 502));
    const retried = await press(flow.send, refusal(type, status));
    const view = confirm();
    assert.equal(retried.id, FIRST);
    assert.ok(view.pending.mayExist && view.locked, type);
    assert.equal(view.link, FIRST);
    const shown = views.length;
    flow.back();
    assert.equal(views.length, shown);
  }
});

test("a 422 after a daemon failure clears it", async () => {
  const { flow, views, press, confirm } = await reviewed();
  await press(flow.send, refusal(DAEMON_FAILED, 502));
  await press(flow.send, refusal("/problems/amount-over-maximum", 422));
  assert.ok(!confirm().pending.mayExist && !confirm().locked);
  flow.back();
  assert.equal(views.at(-1)?.view.step, "enter");
});

test("send anyway mints one id, however often it is pressed after a failure", async () => {
  const { flow, press, confirm } = await reviewed();
  await press(flow.send, refusal(DUPLICATE, 409, EXISTING));
  assert.deepEqual(confirm().offer, { kind: "sendAnyway" });
  assert.equal(confirm().link, EXISTING);
  const anyway = await press(flow.sendAnyway, refusal("/problems/record-failed", 500));
  assert.deepEqual([anyway.id, anyway.send_anyway], [SECOND, true]);
  assert.deepEqual(await press(flow.sendAnyway, refusal("/problems/unsettled", 503)), anyway);
  assert.deepEqual(await press(flow.send, refusal(DAEMON_FAILED, 502)), anyway);
});

test("duplicate then below estimate keeps both overrides under one id", async () => {
  const { flow, press, confirm } = await custom();
  await press(flow.send, refusal(DUPLICATE, 409, EXISTING));
  await press(flow.sendAnyway, refusal(BELOW, 422));
  assert.deepEqual(confirm().offer, { kind: "belowEstimate", rate: 2000 });
  const both = await press(flow.sendBelowEstimate, refusal(DAEMON_FAILED, 502));
  assert.deepEqual(both, {
    id: THIRD,
    ...BASE,
    fee_rate_sat_per_kvb: 2000,
    below_estimate: true,
    send_anyway: true,
  });
  assert.deepEqual(await press(flow.sendBelowEstimate, refusal(DAEMON_FAILED, 502)), both);
});

test("an override not offered posts nothing", async () => {
  const { flow, posts } = await reviewed();
  void flow.sendAnyway();
  void flow.sendBelowEstimate();
  void flow.sendUnderNewId();
  assert.equal(posts.length, 0);
});

test("below estimate is offered by its type, not by a problem naming an estimate", async () => {
  const { flow, press, confirm } = await custom();
  const overLimit = parsed(
    422,
    new TextEncoder().encode(
      JSON.stringify({ type: "/problems/fee-rate-over-limit", title: "t", status: 422, detail: "d", estimate_sat_per_kvb: 9000 }),
    ),
    null,
  );
  await press(flow.send, overLimit);
  assert.deepEqual(confirm().offer, { kind: "none" });
});

test("an id conflict allows a new id only once a read shows the send failed", async () => {
  const { flow, posts, gets, press, check, confirm } = await reviewed();
  await press(flow.send, refusal(CONFLICT, 409, FIRST));
  assert.deepEqual(confirm().offer, { kind: "idConflict", failed: false });
  assert.equal(confirm().link, FIRST);
  void flow.send();
  void flow.sendUnderNewId();
  await check(ok(confirming));
  assert.equal(gets[0]?.path, `/api/onchain-payments/${FIRST}`);
  assert.equal(confirm().note, "The send under this id is confirming.");
  await check(refusal("/problems/not-found", 404));
  void flow.sendUnderNewId();
  assert.equal(posts.length, 1);
  await check(ok(failedPayment));
  assert.deepEqual(confirm().offer, { kind: "idConflict", failed: true });
  const renewed = await press(flow.sendUnderNewId, refusal(DUPLICATE, 409, EXISTING));
  assert.equal(renewed.id, SECOND);
  assert.equal((await press(flow.sendAnyway, refusal(DAEMON_FAILED, 502))).id, THIRD);
});

test("a read showing the send failed clears a send that may have been made", async () => {
  const { flow, press, check, confirm } = await reviewed();
  await press(flow.send, refusal(DAEMON_FAILED, 502));
  await check(ok(confirming));
  assert.ok(confirm().pending.mayExist && confirm().locked);
  await check(ok(failedPayment));
  assert.ok(!confirm().pending.mayExist && !confirm().locked);
});

test("an answer or failure after leave is dropped", async () => {
  for (const settled of [(call: Call) => call.answer(ok(confirming, 201)), (call: Call) => call.fail(new Error("late"))]) {
    const { flow, posts, views, sent, failures } = await reviewed();
    void flow.send();
    flow.leave();
    const shown = views.length;
    settled(posts[0]!);
    await settle();
    assert.equal(views.length, shown);
    assert.deepEqual([sent, failures], [[], []]);
  }
});

test("a read answered after Back is dropped", async () => {
  const { flow, gets, views } = await reviewed();
  void flow.check();
  flow.back();
  const shown = views.length;
  gets[0]?.answer(ok(failedPayment));
  await settle();
  assert.equal(views.length, shown);
});

test("a check blocks a second one, mints nothing until answered, and is dropped after Back or leave", async () => {
  for (const left of [(flow: OnchainSendFlow) => flow.back(), (flow: OnchainSendFlow) => flow.leave()]) {
    const { flow, checks, views, quote } = harness();
    flow.review(FIELDS);
    flow.review(FIELDS);
    flow.takeOverride();
    assert.equal(checks.length, 1);
    assert.deepEqual(checks[0]?.body, BASE);
    assert.deepEqual(views.at(-1), {
      view: { step: "checking", base: BASE },
      locked: false,
    });
    left(flow);
    const shown = views.length;
    await quote();
    assert.equal(views.length, shown);
  }
});

test("a check that is refused returns to the form with what the answer says", async () => {
  for (const [type, status] of [
    ["/problems/fee-rate-over-limit", 422],
    ["/problems/amount-over-maximum", 422],
    ["/problems/channel-unusable", 503],
  ] as const) {
    const { flow, posts, entered, quote } = harness();
    flow.review(FIELDS);
    await quote(refusal(type, status));
    assert.deepEqual(entered(), { step: "enter", note: "t: d", link: null, override: null }, type);
    assert.equal(posts.length, 0);
  }
});

test("a check that throws returns to the form and is reported", async () => {
  const { flow, checks, entered, failures } = harness();
  flow.review(FIELDS);
  checks[0]?.fail(new Error("broke"));
  await settle();
  assert.equal(entered().note, "The check failed.");
  assert.equal(failures.length, 1);
});

test("the duplicate override taken at the form reaches the confirmation, a custom check and the send", async () => {
  const { flow, checks, entered, price, press, confirm, quote } = harness();
  flow.review(FIELDS);
  await quote(refusal(DUPLICATE, 409, EXISTING));
  assert.ok(entered().override !== null);
  flow.takeOverride();
  await quote();
  assert.deepEqual(checks.at(-1)?.body, { ...BASE, send_anyway: true });
  assert.equal(confirm().duplicateLink, EXISTING);
  const checked = await price(() => flow.custom("2"));
  assert.deepEqual(checked, { ...BASE, fee_rate_sat_per_kvb: 2000, send_anyway: true });
  assert.deepEqual(await press(flow.send, refusal(DAEMON_FAILED, 502)), { id: SECOND, ...checked });
});

test("an edit of the form drops the override, so it never applies to another request", async () => {
  const { flow, checks, entered, quote } = harness();
  flow.review(FIELDS);
  await quote(refusal(DUPLICATE, 409, EXISTING));
  assert.equal(entered().link, EXISTING);
  flow.edited();
  assert.equal(entered().override, null);
  flow.takeOverride();
  assert.equal(checks.length, 1);
});
