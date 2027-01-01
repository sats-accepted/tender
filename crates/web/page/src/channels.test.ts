// Spec 01, The web bridge: the channels page's closes, against a source that answers as told.

import assert from "node:assert/strict";
import { test } from "node:test";

import { type Answer, DAEMON_FAILED, problem } from "./api.js";
import { type Card, ChannelsFlow, type Source, type View, cooperable, forceable } from "./channels.js";
import * as decode from "./decode.js";
import type { ActivityClosingType, ActivityPage, Balance, Channel, CloseMode, StreamEvent } from "./domain.js";
import { fixture, settle } from "./fakes.test.js";
import * as text from "./text.js";

const usable = decode.channels(fixture("channels"))[3] as Channel;
const ID = usable.id;
const balance = decode.balance((fixture("balance") as unknown[])[1]);

function refusal(type: string, status: number): Answer {
  const read = problem({ type, title: "t", status, detail: "d" });
  assert.ok(read);
  return { kind: "problem", status, problem: read, payment: null, onchainPayment: null };
}

function accepted(mode: CloseMode): Answer {
  return { kind: "ok", status: 200, body: { channel_id: ID, counterparty: usable.counterparty, requested_mode: mode } };
}

function closedEvent(type: ActivityClosingType): StreamEvent {
  return {
    kind: "changed",
    name: "channel_closed",
    path: "/channels",
    failure: null,
    held: null,
    bumpId: null,
    closed: { channel: ID, type },
  };
}

function feed(type: ActivityClosingType): ActivityPage {
  const pages = fixture("activity") as { entries: Record<string, unknown>[] }[];
  const entry = pages.flatMap((page) => page.entries).find((each) => each["id"] === "cc_01");
  assert.ok(entry);
  return decode.activityPage({
    entries: [{ ...entry, channel_id: ID, closing_type: type, channel_balance_msat: null, close_loss_msat: null }],
    checkpoint: null,
    next: null,
  });
}

class Fake implements Source {
  open: readonly Channel[] = [usable];
  page: ActivityPage = { entries: [], checkpoint: null, next: null };
  view: View | null = null;
  readonly posts: CloseMode[] = [];
  answer: (mode: CloseMode) => Answer | Promise<Answer> = accepted;

  channels(): Promise<readonly Channel[]> {
    return Promise.resolve(this.open);
  }
  balance(): Promise<Balance> {
    return Promise.resolve(balance);
  }
  activity(): Promise<ActivityPage> {
    return Promise.resolve(this.page);
  }
  close(id: string, mode: CloseMode): Promise<Answer> {
    assert.equal(id, ID);
    this.posts.push(mode);
    return Promise.resolve(this.answer(mode));
  }
  show(view: View): void {
    this.view = view;
  }
  failed(error: unknown): void {
    throw error;
  }

  card(): Card {
    const card = this.view?.cards.find((each) => each.id === ID);
    assert.ok(card);
    return card;
  }
}

async function opened(): Promise<{ fake: Fake; flow: ChannelsFlow }> {
  const fake = new Fake();
  const flow = new ChannelsFlow(fake);
  flow.refresh();
  await settle();
  return { fake, flow };
}

async function cooperative(flow: ChannelsFlow): Promise<void> {
  flow.ask(ID);
  await flow.confirm(ID);
  await settle();
}

/** A close whose answer the test gives. */
function held(fake: Fake): (answer: Answer) => void {
  let give: (answer: Answer) => void = () => undefined;
  fake.answer = () => new Promise((resolve) => (give = resolve));
  return (answer) => give(answer);
}

test("a read keeps an open confirmation and an acknowledgement", async () => {
  const { fake, flow } = await opened();
  flow.ask(ID);
  flow.acknowledge(ID, true);
  fake.open = [{ ...usable, spendable: 1n as Channel["spendable"] }];
  flow.refresh();
  await settle();
  const card = fake.card();
  assert.deepEqual([card.close.kind, card.acknowledged, card.channel?.spendable], ["confirming", true, 1n]);
  flow.cancel(ID);
  assert.deepEqual([fake.card().close.kind, fake.card().acknowledged], ["idle", false]);
  assert.deepEqual(fake.posts, []);
});

test("a close is posted only from its confirmation, and a force-close only acknowledged", async () => {
  const { fake, flow } = await opened();
  await flow.confirm(ID);
  await flow.force(ID);
  assert.deepEqual(fake.posts, []);
  flow.acknowledge(ID, true);
  await flow.force(ID);
  assert.deepEqual(fake.posts, ["force"]);
  assert.deepEqual(fake.card().close, { kind: "closing", mode: "force", already: false });
  assert.equal(forceable(fake.card()), false);
});

test("a read does not disturb a close in flight", async () => {
  const { fake, flow } = await opened();
  const give = held(fake);
  flow.ask(ID);
  const posted = flow.confirm(ID);
  flow.refresh();
  await settle();
  assert.equal(fake.card().close.kind, "submitting");
  await flow.confirm(ID);
  give(accepted("cooperative"));
  await posted;
  assert.deepEqual([fake.card().close.kind, fake.posts], ["closing", ["cooperative"]]);
});

test("a channel already closing is not offered a cooperative close", async () => {
  const { fake, flow } = await opened();
  fake.open = [{ ...usable, state: "closing" }];
  flow.refresh();
  await settle();
  flow.ask(ID);
  assert.deepEqual([fake.card().close.kind, cooperable(fake.card()), forceable(fake.card())], ["idle", false, true]);
});

test("a cooperative close already under way is followed, and still offers the force-close", async () => {
  const { fake, flow } = await opened();
  fake.answer = () => refusal("/problems/channel-already-closing", 409);
  await cooperative(flow);
  assert.deepEqual(fake.card().close, { kind: "closing", mode: "cooperative", already: true });
  assert.equal(forceable(fake.card()), true);
  assert.equal(text.closeStatus(fake.card().close).includes("Emergency force-close"), true);
});

test("the event of a close says how it ended, and a cooperative one that did not is escalated", async () => {
  for (const [type, escalated] of [["cooperative", false], ["local_force", true]] as const) {
    const { fake, flow } = await opened();
    await cooperative(flow);
    fake.open = [];
    flow.event(closedEvent(type));
    await settle();
    assert.deepEqual(fake.card().close, { kind: "closed", asked: "cooperative", type });
    assert.equal(text.escalated(fake.card().close), escalated);
    assert.equal(fake.card().channel, null);
  }
});

test("the event overtaking the answer is not undone by it", async () => {
  const { fake, flow } = await opened();
  const give = held(fake);
  flow.ask(ID);
  const posted = flow.confirm(ID);
  flow.event(closedEvent("cooperative"));
  give(accepted("cooperative"));
  await posted;
  assert.equal(fake.card().close.kind, "closed");
});

test("with the event missed, a followed channel gone from the list is explained by the feed", async () => {
  const { fake, flow } = await opened();
  await cooperative(flow);
  fake.open = [];
  flow.refresh();
  await settle();
  assert.deepEqual(fake.card().close, { kind: "closed", asked: "cooperative", type: null });
  assert.equal(text.closeStatus(fake.card().close), "Channel closed; Activity says how.");
  fake.page = feed("remote_force");
  flow.refresh();
  await settle();
  assert.deepEqual(fake.card().close, { kind: "closed", asked: "cooperative", type: "remote_force" });
});

test("a channel nobody asked to close leaves with its card", async () => {
  const { fake, flow } = await opened();
  fake.open = [];
  flow.refresh();
  await settle();
  assert.deepEqual(fake.view?.cards, []);
});

test("an answer that may have started the close is ambiguous and never posted again", async () => {
  const answers: readonly Answer[] = [
    refusal(DAEMON_FAILED, 502),
    { kind: "aborted" },
    { kind: "broken", error: new decode.DecodeError("Malformed", "x") },
    { kind: "ok", status: 200, body: {} },
    accepted("force"),
  ];
  for (const answer of answers) {
    const { fake, flow } = await opened();
    fake.answer = () => answer;
    await cooperative(flow);
    flow.refresh();
    await settle();
    assert.equal(fake.card().close.kind, "ambiguous", answer.kind);
    assert.deepEqual(fake.posts, ["cooperative"]);
  }
});

test("a cooperative close the LSP cannot serve points at the force-close and starts none", async () => {
  for (const [type, pointToForce, expected] of [
    ["/problems/peer-disconnected", true, "Your LSP is offline"],
    ["/problems/splice-unlocked", true, "A channel update is still in progress"],
    ["/problems/splice-starting", true, "A channel update is starting right now"],
    ["/problems/channel-busy", false, "t: d"],
  ] as const) {
    const { fake, flow } = await opened();
    fake.answer = () => refusal(type, 503);
    await cooperative(flow);
    assert.deepEqual([fake.card().close.kind, fake.card().refusal?.pointToForce, fake.posts], [
      "idle",
      pointToForce,
      ["cooperative"],
    ]);
    assert.equal(fake.card().refusal?.message.includes(expected), true, type);
    assert.equal(fake.card().refusal?.message.includes("mode: force"), false, type);
  }
});
