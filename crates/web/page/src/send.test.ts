// Spec 01, The web bridge: a send's requests and steps.

import assert from "node:assert/strict";
import { test } from "node:test";

import { type Answer, DAEMON_FAILED, DAEMON_UNREACHABLE, parsed } from "./api.js";
import { fixture, settle } from "./fakes.test.js";
import {
  type PostBody,
  SendFlow,
  type SendView,
  isLnurlTarget,
  lnurlRequest,
  sendRequest,
  withAmount,
} from "./send.js";

const HASH = "2".repeat(64);
const OTHER = "3".repeat(64);

const [fits, , amountless] = fixture("preflight") as unknown[];
const [free] = fixture("estimate") as unknown[];
const [lnurlExact, lnurlClamped] = fixture("lnurl-invoices") as unknown[];

function ok(body: unknown, status = 200): Answer {
  return { kind: "ok", status, body };
}

function refusal(type: string, status: number, location: string | null = null): Answer {
  return parsed(status, new TextEncoder().encode(JSON.stringify({ type, title: "t", status, detail: "d" })), location);
}

const SENT = { payment_hash: HASH, amount_msat: "50000", state: "pending" };

/** A flow whose posts wait until a test answers them. */
function harness() {
  const posts: { path: string; body: PostBody; answer: (answer: Answer) => void; fail: (error: unknown) => void }[] = [];
  const views: SendView[] = [];
  const paid: string[] = [];
  const failures: unknown[] = [];
  const flow = new SendFlow({
    post: (path, body) => new Promise((answer, fail) => posts.push({ path, body, answer, fail })),
    show: (view) => views.push(view),
    paid: (hash) => paid.push(hash),
    failed: (error) => failures.push(error),
  });
  const answer = async (post: number, given: Answer): Promise<void> => {
    posts[post]?.answer(given);
    await settle();
  };
  const last = (): SendView => {
    const view = views.at(-1);
    assert.ok(view);
    return view;
  };
  const confirm = async (): Promise<void> => {
    flow.check({ invoice: "lnbc1", maxFee: "" });
    await answer(0, ok(fits));
  };
  return { flow, posts, views, paid, failures, answer, last, confirm };
}

function estimateOf(view: SendView): string | null {
  return view.step === "confirm" ? view.estimate : null;
}

test("the invoice is trimmed, and an empty fee limit leaves the daemon's default", () => {
  assert.deepEqual(sendRequest({ invoice: " lnbc1 \n", maxFee: "" }), { kind: "ok", body: { bolt11: "lnbc1" } });
  assert.deepEqual(sendRequest({ invoice: "lnbc1", maxFee: "0" }), {
    kind: "ok",
    body: { bolt11: "lnbc1", max_routing_fee_msat: "0" },
  });
  assert.deepEqual(withAmount({ bolt11: "lnbc1" }, "21"), {
    kind: "ok",
    body: { bolt11: "lnbc1", amount_msat: "21000" },
  });
});

test("an empty invoice or amounts that are not whole sats are refused", () => {
  assert.deepEqual(sendRequest({ invoice: "  ", maxFee: "" }), { kind: "refused", field: "invoice", reason: "empty" });
  assert.deepEqual(sendRequest({ invoice: "lnbc1", maxFee: "1.5" }), {
    kind: "refused",
    field: "maxFee",
    reason: "notWholeSats",
  });
  assert.deepEqual(withAmount({ bolt11: "lnbc1" }, ""), { kind: "refused", field: "amount", reason: "empty" });
});

test("a refused form posts nothing", () => {
  const { flow, posts, last } = harness();
  flow.check({ invoice: "", maxFee: "" });
  assert.equal(posts.length, 0);
  assert.equal(last().note?.message, "Enter an invoice or Lightning Address.");
});

test("pay does not wait for the estimate, and posts what was checked", async () => {
  const { flow, posts, paid, answer, last, confirm } = harness();
  await confirm();
  assert.equal(estimateOf(last()), "Estimating routing fee...");
  void flow.pay();
  void flow.pay();
  flow.back();
  assert.deepEqual(
    posts.map((post) => post.path),
    ["/api/payments/preflight", "/api/payments/estimate-fee", "/api/payments"],
  );
  assert.deepEqual(posts[2]?.body, { bolt11: "lnbc1" });
  await answer(1, ok(free));
  const view = last();
  assert.ok(view.step === "confirm" && view.busy);
  assert.equal(view.estimate, "Est. fee 0 sat.");
  await answer(2, ok(SENT, 201));
  assert.deepEqual(paid, [HASH]);
});

test("an amountless invoice asks for an amount and checks again with it", async () => {
  const { flow, posts, answer, last } = harness();
  flow.check({ invoice: "lnbc1", maxFee: "2" });
  await answer(0, ok(amountless));
  assert.equal(last().step, "amount");
  flow.amount("50");
  assert.deepEqual(posts[1]?.body, { bolt11: "lnbc1", max_routing_fee_msat: "2000", amount_msat: "50000" });
  await answer(1, refusal("/problems/amount-over-limit", 422));
  assert.equal(last().step, "amount");
  assert.equal(last().note?.message, "t: d");
  flow.amount("40");
  await answer(2, ok(fits));
  assert.equal(last().step, "confirm");
});

test("a 409 of the preflight links the payment its Location names", async () => {
  const { flow, answer, last } = harness();
  flow.check({ invoice: "lnbc1", maxFee: "" });
  await answer(0, refusal("/problems/payment-exists", 409, `/api/payments/${OTHER}`));
  assert.deepEqual(last(), { step: "enter", busy: false, note: { message: "t: d", payment: OTHER } });
});

test("a Location that names no payment links nothing", () => {
  for (const location of [null, `/api/invoices/${HASH}`, `https://example.com/api/payments/${HASH}`, "/api/payments/x"]) {
    const answer = refusal("/problems/payment-exists", 409, location);
    assert.ok(answer.kind === "problem");
    assert.equal(answer.payment, null, String(location));
  }
});

test("a send that may have been made is not posted again", async () => {
  for (const given of [refusal(DAEMON_FAILED, 502), ok({ nonsense: true }, 201)]) {
    const { flow, posts, answer, last, confirm } = harness();
    await confirm();
    void flow.pay();
    await answer(2, given);
    const view = last();
    assert.ok(view.step === "confirm" && view.unsure && !view.busy);
    assert.ok(view.note?.message.endsWith("The request may have been made."));
    assert.equal(view.note?.payment, HASH);
    void flow.pay();
    assert.equal(posts.length, 3);
    flow.back();
    assert.equal(last().step, "enter");
  }
});

test("a send that was not made can be pressed again", async () => {
  const { flow, posts, answer, last, confirm } = harness();
  await confirm();
  void flow.pay();
  await answer(2, refusal(DAEMON_UNREACHABLE, 502));
  const view = last();
  assert.ok(view.step === "confirm" && !view.unsure && !view.busy);
  assert.deepEqual(view.note, { message: "t: d", payment: null });
  assert.equal(posts.length, 3);
  void flow.pay();
  assert.equal(posts.length, 4);
});

test("an older check's answer, or its failure, never replaces a newer one's", async () => {
  const { flow, posts, views, failures, answer, last } = harness();
  flow.check({ invoice: "lnbc1", maxFee: "" });
  flow.check({ invoice: "lnbc2", maxFee: "" });
  flow.check({ invoice: "lnbc3", maxFee: "" });
  await answer(2, ok(fits));
  const shown = views.length;
  await answer(0, ok(amountless));
  posts[1]?.fail(new Error("late"));
  await settle();
  assert.equal(views.length, shown);
  assert.equal(last().step, "confirm");
  assert.deepEqual(failures, []);
});

test("an estimate of a confirmation left says nothing", async () => {
  const { flow, posts, views, failures, answer, confirm } = harness();
  await confirm();
  flow.back();
  const shown = views.length;
  await answer(1, ok(free));
  assert.equal(views.length, shown);
  assert.deepEqual(failures, []);
  assert.equal(posts.length, 2);
});

test("nothing is shown, navigated to or reported after leave", async () => {
  const { flow, posts, views, paid, failures, answer, confirm } = harness();
  await confirm();
  void flow.pay();
  flow.leave();
  const shown = views.length;
  posts[1]?.fail(new Error("late"));
  await answer(2, ok(SENT, 201));
  assert.equal(views.length, shown);
  assert.deepEqual([paid, failures], [[], []]);
});

test("Lightning addresses (including @domain) and lnurl1 route to the LNURL flow, while bitcoin: URIs stay BOLT 11 and BIP 353 refuses at entry", () => {
  for (const target of [
    "alice@example.com",
    "@example.com",
    "lightning:alice@example.com",
    "LIGHTNING:LNURL1DP68GURN",
    "lnurl1dp68gurn",
  ]) {
    assert.equal(isLnurlTarget(target), true, target);
  }
  for (const nonTarget of [
    "",
    "lnbc1pvjluez",
    "bitcoin:bc1qabc",
    "bitcoin:?lightning=lnbc1&message=bob@shop.com",
    "a@b@c",
    "a b@example.com",
    "alice@",
  ]) {
    assert.equal(isLnurlTarget(nonTarget), false, nonTarget);
  }
  assert.deepEqual(sendRequest({ invoice: "\u20bfalice@example.com", maxFee: "" }), {
    kind: "refused",
    field: "invoice",
    reason: "bip353",
  });
  assert.deepEqual(lnurlRequest("alice@example.com", "21", false), {
    kind: "ok",
    body: { target: "alice@example.com", amount_msat: "21000" },
  });
  assert.deepEqual(lnurlRequest("alice@example.com", "", true, "5000"), {
    kind: "ok",
    body: { target: "alice@example.com", all: true, max_routing_fee_msat: "5000" },
  });
  assert.deepEqual(lnurlRequest("alice@example.com", "", false), {
    kind: "refused",
    field: "amount",
    reason: "empty",
  });
});

test("a Lightning Address fetches an invoice, preflights it, and pays it once", async () => {
  const { flow, posts, paid, answer, last } = harness();
  flow.check({ invoice: " alice@example.com ", maxFee: "150" });
  assert.equal(posts.length, 0);
  assert.deepEqual(last(), { step: "lnurlAmount", target: "alice@example.com", busy: false, note: null });

  flow.lnurlAmount("10000", false);
  assert.equal(posts[0]?.path, "/api/lnurl-invoices");
  assert.deepEqual(posts[0]?.body, {
    target: "alice@example.com",
    amount_msat: "10000000",
    max_routing_fee_msat: "150000",
  });

  await answer(0, ok(lnurlExact));
  assert.equal(posts[1]?.path, "/api/payments/preflight");
  assert.deepEqual(posts[1]?.body, {
    bolt11: "lnbcrt100n1p0testexact",
    max_routing_fee_msat: "150000",
  });

  await answer(1, ok(fits));
  const confirmed = last();
  assert.ok(confirmed.step === "confirm");
  assert.deepEqual(confirmed.lnurl, {
    target: "alice@example.com",
    invoice: "lnbcrt100n1p0testexact",
    clamped: false,
    description: "Coffee at Alice's",
  });
  assert.equal(confirmed.sendAll, null);
  assert.equal(posts[2]?.path, "/api/payments/estimate-fee");

  void flow.pay();
  assert.equal(posts[3]?.path, "/api/payments");
  assert.deepEqual(posts[3]?.body, {
    bolt11: "lnbcrt100n1p0testexact",
    max_routing_fee_msat: "150000",
  });
  await answer(3, ok(SENT, 201));
  assert.deepEqual(paid, [HASH]);
});

test("an LNURL send that may have been made locks Pay and Back and never re-fetches", async () => {
  const { flow, posts, answer, last } = harness();
  flow.check({ invoice: "alice@example.com", maxFee: "" });
  flow.lnurlAmount("10000", false);
  await answer(0, ok(lnurlExact));
  await answer(1, ok(fits));
  void flow.pay();
  await answer(3, refusal(DAEMON_FAILED, 502));
  const view = last();
  assert.ok(view.step === "confirm" && view.unsure && !view.busy);
  assert.ok(view.note?.message.includes("could pay twice"));
  assert.equal(view.lnurl?.invoice, "lnbcrt100n1p0testexact");
  flow.back();
  void flow.pay();
  assert.equal(last().step, "confirm");
  assert.equal(posts.length, 4);
});

test("a stale /api/lnurl-invoices answer after Back is dropped", async () => {
  const { flow, posts, answer, last } = harness();
  flow.check({ invoice: "alice@example.com", maxFee: "" });
  flow.lnurlAmount("10000", false);
  flow.back();
  assert.equal(last().step, "enter");
  await answer(0, ok(lnurlExact));
  assert.equal(last().step, "enter");
  assert.equal(posts.length, 1);
});

test("an LNURL send-all carries clamped context and surfaces LNURL refusals on the amount step", async () => {
  const { flow, posts, answer, last } = harness();
  flow.check({ invoice: "alice@example.com", maxFee: "" });
  flow.lnurlAmount("", true);
  assert.deepEqual(posts[0]?.body, { target: "alice@example.com", all: true });
  await answer(0, refusal("/problems/amount-outside-sendable", 422));
  assert.deepEqual(last(), {
    step: "lnurlAmount",
    target: "alice@example.com",
    busy: false,
    note: { message: "t: d", payment: null },
  });

  flow.lnurlAmount("", true);
  await answer(1, ok(lnurlClamped));
  await answer(2, ok(fits));
  const confirmed = last();
  assert.ok(confirmed.step === "confirm");
  assert.deepEqual(confirmed.lnurl, {
    target: "alice@example.com",
    invoice: "lnbcrt500n1p0testclamped",
    clamped: true,
    description: "",
  });
});

test("an amountless invoice with send-all confirms without calling preflight or estimate-fee", async () => {
  const { flow, posts, paid, answer, last } = harness();
  flow.check({ invoice: "lnbc1", maxFee: "2" });
  await answer(0, ok(amountless));
  assert.equal(last().step, "amount");

  flow.amount("", true);
  assert.equal(posts.length, 1);
  const confirmed = last();
  assert.ok(confirmed.step === "confirm");
  assert.deepEqual(confirmed.sendAll, { maxFee: 2000n });
  assert.equal(confirmed.lnurl, null);
  assert.equal(confirmed.estimate, "");

  void flow.pay();
  assert.equal(posts.length, 2);
  assert.equal(posts[1]?.path, "/api/payments");
  assert.deepEqual(posts[1]?.body, { bolt11: "lnbc1", all: true, max_routing_fee_msat: "2000" });
  await answer(1, ok(SENT, 201));
  assert.deepEqual(paid, [HASH]);
});
