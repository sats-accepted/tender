// Spec 01, The web bridge: a text split into QR segments by bit cost alone (ISO/IEC 18004
// modes as qrcodegen encodes them), so an invoice in uppercase is alphanumeric.

import { qrcodegen } from "./vendor/qrcodegen.js";

/** The widths of a version range's character count fields, in bits. */
export interface CountWidths {
  readonly alphanumeric: number;
  readonly byte: number;
}

/** Versions 1-9, 10-26 and 27-40, as `QrSegment.Mode` gives them. */
export const SMALL: CountWidths = { alphanumeric: 9, byte: 8 };
export const MIDDLE: CountWidths = { alphanumeric: 11, byte: 16 };
export const LARGE: CountWidths = { alphanumeric: 13, byte: 16 };

export interface Run {
  readonly mode: "alphanumeric" | "byte";
  readonly text: string;
}

const MODE_BITS = 4;
const UTF8 = new TextEncoder();

function bytes(text: string): number {
  return UTF8.encode(text).length;
}

/** The maximal runs of characters inside and outside the alphanumeric set. */
function runs(text: string): Run[] {
  return Array.from(text).reduce<Run[]>((found, character) => {
    const mode = qrcodegen.QrSegment.isAlphanumeric(character) ? "alphanumeric" : "byte";
    const last = found.at(-1);
    if (last?.mode === mode) {
      found[found.length - 1] = { mode, text: last.text + character };
    } else {
      found.push({ mode, text: character });
    }
    return found;
  }, []);
}

/**
 * The segments `text` encodes in: an alphanumeric run keeps a segment of its own unless
 * folding it, as bytes, into the byte runs beside it costs fewer bits. Each run is judged
 * against its original neighbours, and the folds are applied after.
 */
export function split(text: string, widths: CountWidths): Run[] {
  const found = runs(text);
  const folded = found.map((run, index) => {
    const before = found[index - 1];
    const after = found[index + 1];
    if (run.mode === "byte" || (before === undefined && after === undefined)) {
      return false;
    }
    const n = run.text.length;
    const own = MODE_BITS + widths.alphanumeric + 11 * Math.floor(n / 2) + 6 * (n % 2);
    const splitsBytes = before !== undefined && after !== undefined;
    const cost = own + (splitsBytes ? MODE_BITS + widths.byte : 0);
    return 8 * bytes(run.text) < cost;
  });
  return found.reduce<Run[]>((merged, run, index) => {
    const mode = folded[index] === true ? "byte" : run.mode;
    const last = merged.at(-1);
    if (last?.mode === "byte" && mode === "byte") {
      merged[merged.length - 1] = { mode, text: last.text + run.text };
    } else {
      merged.push({ mode, text: run.text });
    }
    return merged;
  }, []);
}

export function segments(runs: readonly Run[]): qrcodegen.QrSegment[] {
  return runs.map((run) =>
    run.mode === "alphanumeric"
      ? qrcodegen.QrSegment.makeAlphanumeric(run.text)
      : qrcodegen.QrSegment.makeBytes(Array.from(UTF8.encode(run.text))),
  );
}

/** `text` as a QR code at error correction level medium, split for versions 10-26. */
export function encode(text: string): qrcodegen.QrCode {
  return qrcodegen.QrCode.encodeSegments(segments(split(text, MIDDLE)), qrcodegen.QrCode.Ecc.MEDIUM);
}

/** A run of dark modules in one row, `width` modules from column `x`. */
export interface Bar {
  readonly x: number;
  readonly y: number;
  readonly width: number;
}

/** The dark modules of a `size` by `size` code, row by row, each run of them one bar. */
export function bars(size: number, dark: (x: number, y: number) => boolean): Bar[] {
  const indices = Array.from({ length: size }, (_, index) => index);
  return indices.flatMap((y) =>
    indices.reduce<Bar[]>((row, x) => {
      if (!dark(x, y)) {
        return row;
      }
      const last = row.at(-1);
      return last !== undefined && last.x + last.width === x
        ? [...row.slice(0, -1), { x: last.x, y, width: last.width + 1 }]
        : [...row, { x, y, width: 1 }];
    }, []),
  );
}
