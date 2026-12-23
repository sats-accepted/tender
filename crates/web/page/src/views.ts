// Spec 01, The web bridge: the page's DOM, built from text nodes and elements only, so no text
// of the API's becomes markup.

import { formatted } from "./amount.js";
import type { Balance, Channel, Invoice, Msat, Payment } from "./domain.js";
import { bars, encode } from "./qr.js";
import * as text from "./text.js";

const SVG = "http://www.w3.org/2000/svg";
/** Modules of light margin around a code: the quiet zone ISO/IEC 18004 asks for. */
const QUIET = 4;

type Child = Node | string;

export function el<K extends keyof HTMLElementTagNameMap>(tag: K, ...children: Child[]): HTMLElementTagNameMap[K] {
  const made = document.createElement(tag);
  made.append(...children);
  return made;
}

function svg<K extends keyof SVGElementTagNameMap>(tag: K, attributes: Record<string, string>): SVGElementTagNameMap[K] {
  const made = document.createElementNS(SVG, tag);
  Object.entries(attributes).forEach(([name, value]) => made.setAttribute(name, value));
  return made;
}

/** `qr` drawn as a QR code: one rect per run of dark modules, on a light square. */
export function qrCode(qr: string, label: string): SVGSVGElement {
  const code = encode(qr);
  const side = String(code.size + 2 * QUIET);
  const drawn = svg("svg", {
    viewBox: `0 0 ${side} ${side}`,
    role: "img",
    "aria-label": label,
    "shape-rendering": "crispEdges",
    class: "qr",
  });
  drawn.append(
    svg("rect", { width: side, height: side, fill: "#fff" }),
    ...bars(code.size, (x, y) => code.getModule(x, y)).map((bar) =>
      svg("rect", {
        x: String(bar.x + QUIET),
        y: String(bar.y + QUIET),
        width: String(bar.width),
        height: "1",
        fill: "#000",
      }),
    ),
  );
  return drawn;
}

/** A value to copy, as text the page never interprets. */
export function copyable(value: string): HTMLElement {
  const shown = el("code", value);
  shown.className = "copy";
  return shown;
}

export function balance(read: Balance): Node[] {
  const parts = read.parts.map((part) => el("li", text.pending(part)));
  return [
    el("h2", "Balance"),
    el("p", `${formatted(read.spendable)} spendable, ${formatted(read.pending)} pending.`),
    ...(parts.length === 0 ? [] : [el("ul", ...parts)]),
    ...(read.uncounted ? [el("p", "Some funds are counted in neither number.")] : []),
    el(
      "p",
      `Lightning ${text.synced(read.lightningSyncedAt)}; on chain ${text.synced(read.onchainSyncedAt)}; ` +
        `the balance ${text.synced(read.syncedAt)}.`,
    ),
  ];
}

export function channels(read: readonly Channel[], balance: Balance): Node[] {
  const splices = balance.parts.flatMap((part) => (part.reason === "splicing" ? [el("li", text.pending(part))] : []));
  return [
    el("h2", "Channels"),
    ...(read.length === 0
      ? [el("p", "No channel yet: the first receive opens one.")]
      : read.map((open) => el("section", el("h3", open.id), ...text.channel(open).map((line) => el("p", line))))),
    el("h2", "Splices"),
    splices.length === 0 ? el("p", "No splice in progress.") : el("ul", ...splices),
  ];
}

/** An invoice: what to pay, as text and as a QR code, then its state. */
export function invoice(read: Invoice, lspFee: Msat | null): Node[] {
  return [
    el("h2", "Invoice"),
    el("p", read.amount === null ? "Any amount." : `For ${formatted(read.amount)}.`),
    ...(read.description === "" ? [] : [el("p", read.description)]),
    ...(lspFee === null ? [] : [el("p", `The LSP may withhold up to ${formatted(lspFee)} of it.`)]),
    copyable(read.bolt11),
    qrCode(read.qr, "The invoice as a QR code"),
    ...(read.expiresAt === null ? [] : [el("p", `Payable until ${text.time(read.expiresAt)}.`)]),
    el("p", text.invoiceState(read.state)),
  ];
}

export function payment(read: Payment): Node[] {
  return [
    el("h2", "Payment"),
    el("p", read.paymentHash),
    el("p", read.amount === null ? "The amount is not known." : `For ${formatted(read.amount)}.`),
    el("p", text.paymentState(read.state)),
  ];
}

export function link(fragment: string, label: string): HTMLAnchorElement {
  const made = el("a", label);
  made.href = fragment;
  return made;
}
