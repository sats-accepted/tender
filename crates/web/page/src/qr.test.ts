// Spec 01, The web bridge: the QR text's split into segments by bit cost.

import assert from "node:assert/strict";
import { test } from "node:test";

import { LARGE, MIDDLE, SMALL, bars, encode, segments, split } from "./qr.js";

const INVOICE = `LNBCRT10U1P${"Q".repeat(40)}SP5${"7".repeat(30)}`;

test("a receive's QR text is bytes for bitcoin:?lightning= and the invoice alphanumeric, at every version range", () => {
  for (const widths of [SMALL, MIDDLE, LARGE]) {
    assert.deepEqual(split(`bitcoin:?lightning=${INVOICE}`, widths), [
      { mode: "byte", text: "bitcoin:?lightning=" },
      { mode: "alphanumeric", text: INVOICE },
    ]);
  }
});

test("a text all in the set is one alphanumeric segment, and one with none of it one byte segment", () => {
  assert.deepEqual(split("AB:12", MIDDLE), [{ mode: "alphanumeric", text: "AB:12" }]);
  assert.deepEqual(split("abc?", MIDDLE), [{ mode: "byte", text: "abc?" }]);
});

test("a lone colon between bytes folds into them", () => {
  assert.deepEqual(split("a:b", MIDDLE), [{ mode: "byte", text: "a:b" }]);
});

test("each run is judged against its original neighbours", () => {
  assert.deepEqual(split("a:b:C", MIDDLE), [{ mode: "byte", text: "a:b:C" }]);
  assert.deepEqual(split("AB:c:DE", MIDDLE), [{ mode: "byte", text: "AB:c:DE" }]);
});

test("a run between bytes keeps its segment unless folding it costs fewer bits", () => {
  // At 10-26, 14 characters cost 4 + 11 + 77 bits and a second byte header 4 + 16: 112, as folded.
  assert.deepEqual(split(`ab${"C".repeat(14)}de`, MIDDLE), [
    { mode: "byte", text: "ab" },
    { mode: "alphanumeric", text: "C".repeat(14) },
    { mode: "byte", text: "de" },
  ]);
  assert.deepEqual(split(`ab${"C".repeat(12)}de`, MIDDLE), [{ mode: "byte", text: `ab${"C".repeat(12)}de` }]);
});

test("the segments hold the text and encode", () => {
  const text = `bitcoin:?lightning=${INVOICE}`;
  const runs = split(text, MIDDLE);
  assert.equal(runs.map((run) => run.text).join(""), text);
  assert.equal(segments(runs).length, 2);
  assert.ok(encode(text).size > 0);
});

test("the dark modules are drawn row by row, each run of them one bar", () => {
  const rows = ["##.#", "....", "####", ".#.."];
  assert.deepEqual(
    bars(4, (x, y) => rows[y]?.[x] === "#"),
    [
      { x: 0, y: 0, width: 2 },
      { x: 3, y: 0, width: 1 },
      { x: 0, y: 2, width: 4 },
      { x: 1, y: 3, width: 1 },
    ],
  );
});

test("the bars of an encoded code cover exactly its dark modules", () => {
  const code = encode(`bitcoin:?lightning=${INVOICE}`);
  const covered = new Set(
    bars(code.size, (x, y) => code.getModule(x, y)).flatMap((bar) =>
      Array.from({ length: bar.width }, (_, offset) => `${bar.x + offset},${bar.y}`),
    ),
  );
  const dark = Array.from({ length: code.size * code.size }, (_, index) => [index % code.size, Math.floor(index / code.size)] as const)
    .filter(([x, y]) => code.getModule(x, y))
    .map(([x, y]) => `${x},${y}`);
  assert.deepEqual([...covered].sort(), dark.sort());
});
