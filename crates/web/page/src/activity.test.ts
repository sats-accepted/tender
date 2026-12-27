// Spec 01, The web bridge: the activity feed's pages, read and read again.

import assert from "node:assert/strict";
import { test } from "node:test";

import { Feed, type View, pathOf } from "./activity.js";
import type { ActivityPage } from "./domain.js";
import { settle } from "./fakes.test.js";

function page(ids: readonly string[], next: string | null): ActivityPage {
  return {
    entries: ids.map((id) => ({ kind: "problem", id, title: "t", detail: "d" })),
    checkpoint: null,
    next,
  };
}

/** A feed whose reads wait until a test answers them. */
function harness() {
  const reads: { path: string; answer: (page: ActivityPage | null) => void; fail: (error: unknown) => void }[] = [];
  const views: View[] = [];
  const failures: unknown[] = [];
  const feed = new Feed({
    read: (path) => new Promise((answer, fail) => reads.push({ path, answer, fail })),
    show: (view) => views.push({ ...view, expanded: new Set(view.expanded) }),
    failed: (error) => failures.push(error),
  });
  const answer = async (read: number, given: ActivityPage | null): Promise<void> => {
    reads[read]?.answer(given);
    await settle();
  };
  const shown = () => {
    const view = views.at(-1);
    return view === undefined
      ? null
      : {
          ids: view.feed.entries.map((item) => (item.kind === "problem" ? item.id : null)),
          next: view.feed.next,
          busy: view.busy,
        };
  };
  return { feed, reads, views, failures, answer, shown };
}

test("a cursor goes into the path encoded", () => {
  assert.equal(pathOf(null), "/api/activity");
  assert.equal(pathOf("activity.3132"), "/api/activity?cursor=activity.3132");
  assert.equal(pathOf("a&b=#"), "/api/activity?cursor=a%26b%3D%23");
});

test("more appends the next page once, however often it is asked while in flight", async () => {
  const { feed, reads, answer, shown } = harness();
  feed.more();
  assert.equal(reads.length, 0);
  feed.refresh();
  await answer(0, page(["a"], "activity.01"));
  feed.more();
  feed.more();
  assert.deepEqual(reads.map((read) => read.path), ["/api/activity", "/api/activity?cursor=activity.01"]);
  assert.equal(shown()?.busy, true);
  await answer(1, page(["b"], null));
  assert.deepEqual(shown(), { ids: ["a", "b"], next: null, busy: false });
  feed.more();
  assert.equal(reads.length, 2);
});

test("a refresh reads the first page again and drops an older page still in flight", async () => {
  const { feed, reads, answer, shown } = harness();
  feed.refresh();
  await answer(0, page(["a"], "activity.01"));
  feed.more();
  feed.refresh();
  feed.more();
  assert.equal(reads.length, 3);
  await answer(2, page(["new", "a"], "activity.02"));
  await answer(1, page(["b"], null));
  assert.deepEqual(shown(), { ids: ["new", "a"], next: "activity.02", busy: false });
});

test("an older refresh answered late is dropped", async () => {
  const { feed, answer, shown } = harness();
  feed.refresh();
  feed.refresh();
  await answer(1, page(["new"], null));
  await answer(0, page(["old"], null));
  assert.deepEqual(shown()?.ids, ["new"]);
});

test("a read that comes to nothing keeps the list and lets more be asked again", async () => {
  const { feed, reads, failures, answer, shown } = harness();
  feed.refresh();
  await answer(0, page(["a"], "activity.01"));
  feed.more();
  await answer(1, null);
  assert.deepEqual(shown(), { ids: ["a"], next: "activity.01", busy: false });
  feed.more();
  const error = new Error("broke");
  reads[2]?.fail(error);
  await settle();
  assert.deepEqual(failures, [error]);
  assert.equal(shown()?.busy, false);
});

test("entries the user expanded stay expanded across a refresh", async () => {
  const { feed, views, answer } = harness();
  feed.refresh();
  await answer(0, page(["a", "b"], null));
  feed.toggle("a", true);
  feed.toggle("b", true);
  feed.toggle("b", false);
  feed.refresh();
  await answer(1, page(["new", "a", "b"], null));
  assert.deepEqual([...(views.at(-1)?.expanded ?? [])], ["a"]);
});

test("a feed left shows nothing its reads still give", async () => {
  const { feed, views, answer } = harness();
  feed.refresh();
  feed.leave();
  await answer(0, page(["a"], null));
  assert.equal(views.length, 0);
});

test("a stale read rejection does not report a failure", async () => {
  const { feed, reads, failures, answer, shown } = harness();
  feed.refresh();
  feed.refresh();
  await answer(1, page(["new"], null));
  reads[0]?.fail(new Error("stale"));
  await settle();
  assert.deepEqual(failures, []);
  assert.deepEqual(shown(), { ids: ["new"], next: null, busy: false });

  feed.refresh();
  feed.leave();
  reads[2]?.fail(new Error("after leave"));
  await settle();
  assert.deepEqual(failures, []);
});
