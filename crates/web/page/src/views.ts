// Spec 01, The web bridge: the page's DOM, built from text nodes and elements only, so no text
// of the API's becomes markup.

import type { View } from "./activity.js";
import { formatSatPerKvb, formatted } from "./amount.js";
import type {
  ActivityEntry,
  Balance,
  CloseFundingNeeded,
  FeePriority,
  Invoice,
  Msat,
  OnchainPayment,
  Payment,
} from "./domain.js";
import { type Card, type View as ChannelsView, cooperable, forceable } from "./channels.js";
import type { View as DetailView } from "./onchain_detail.js";
import {
  type Fields as OnchainFields,
  type View as OnchainView,
  chosenQuote,
  repriceable,
  selectable,
} from "./onchain_send.js";
import { bars, encode } from "./qr.js";
import type { Fields, Note, SendView } from "./send.js";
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

/** The banner of a close that waits for on-chain coins. */
function closeFunding(needed: CloseFundingNeeded): HTMLElement {
  const covered = text.coveredByUnconfirmed(needed);
  const banner = el("div", el("p", text.closeFunding(needed)));
  banner.className = covered ? "notice" : "notice alert";
  banner.setAttribute("role", covered ? "status" : "alert");
  if (!covered) {
    banner.append(el("p", link("#/address", "Get deposit address")));
  }
  return banner;
}

export function balance(read: Balance): Node[] {
  const parts = read.parts.map((part) => el("li", text.pending(part)));
  return [
    el("h2", "Balance"),
    ...(read.closeNeedsCoins === null ? [] : [closeFunding(read.closeNeedsCoins)]),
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

export interface CloseActions {
  ask(id: string): void;
  cancel(id: string): void;
  acknowledge(id: string, acknowledged: boolean): void;
  confirm(id: string): void;
  force(id: string): void;
}

function classed<E extends HTMLElement>(made: E, name: string): E {
  made.className = name;
  return made;
}

/** One channel's card, made once and updated in place, so a read moves no button. */
function channelCard(
  id: string,
  canSend: boolean,
  actions: CloseActions,
): { readonly root: HTMLElement; show(card: Card): void } {
  const lines = [el("p"), el("p"), el("p"), el("p")];
  const status = classed(el("p"), "close-status");
  status.setAttribute("role", "status");
  const root = classed(el("section", el("h3", id), ...lines, status), "channel");
  const showLines = (card: Card): void => {
    const said = card.channel === null ? [] : text.channel(card.channel);
    lines.forEach((each, index) => {
      each.textContent = said[index] ?? "";
      each.hidden = said[index] === undefined;
    });
    status.textContent = card.refusal === null ? text.closeStatus(card.close) : card.refusal.message;
    status.hidden = status.textContent === "";
    status.classList.toggle("alert", card.refusal !== null || text.escalated(card.close));
  };
  if (!canSend) {
    return { root, show: showLines };
  }
  const start = button("Close cooperatively", "button", () => actions.ask(id));
  const cancel = classed(button("Cancel", "button", () => actions.cancel(id)), "primary");
  const confirm = classed(button("Confirm cooperative close", "button", () => actions.confirm(id)), "demoted");
  const confirmation = el(
    "div",
    el("p", "Your LSP must be online. The LSP pays the closing fee, and your funds return on chain once the close confirms."),
    classed(el("p", cancel, confirm), "close-actions"),
  );
  const closing = el("p", "This channel is already closing with your LSP.");
  const acknowledged = el("input");
  acknowledged.type = "checkbox";
  acknowledged.addEventListener("change", () => actions.acknowledge(id, acknowledged.checked));
  const force = classed(button("Force-close channel", "button", () => actions.force(id)), "danger");
  const keep = classed(
    button("Cancel", "button", () => {
      emergency.open = false;
      actions.cancel(id);
    }),
    "primary",
  );
  const emergency = el(
    "details",
    el("summary", "Emergency force-close (only if LSP is unreachable)"),
    el(
      "p",
      "Use only if your LSP cannot be reached or will not finish closing. Your funds stay locked on chain " +
        "until the channel timelock expires, and you may need confirmed on-chain coins to pay the mining fee " +
        "to broadcast the close.",
    ),
    el("label", acknowledged, " I understand my funds will be timelocked and may need on-chain coins to broadcast"),
    classed(el("p", keep, force), "close-actions"),
  );
  const close = classed(
    el(
      "details",
      el("summary", "Close channel"),
      el(
        "p",
        "To withdraw to an on-chain address while keeping your channel open, use Send → On-chain. ",
        link("#/send", "Go to Send"),
      ),
      start,
      confirmation,
      closing,
      emergency,
    ),
    "close",
  );
  root.append(close);
  let pointed = false;
  return {
    root,
    show: (card) => {
      showLines(card);
      const { kind } = card.close;
      const already = card.channel?.state === "closing";
      close.hidden = card.channel === null || kind === "closed";
      start.hidden = !cooperable(card);
      confirmation.hidden = kind !== "confirming";
      closing.hidden = !(kind === "idle" && already);
      acknowledged.checked = card.acknowledged;
      acknowledged.disabled = !forceable(card);
      force.disabled = !(card.acknowledged && forceable(card));
      const pointing = card.refusal?.pointToForce === true;
      // Opened once, so a later read does not undo the user's collapsing it.
      if (pointing && !pointed) {
        emergency.open = true;
      }
      pointed = pointing;
      emergency.classList.toggle("pointed", pointing);
    },
  };
}

/** The channels page, its cards kept across reads. */
export function channelsPage(
  canSend: boolean,
  actions: CloseActions,
): { readonly root: HTMLElement; show(view: ChannelsView): void } {
  const banner = el("div");
  const none = el("p", "No channel yet: the first receive opens one.");
  none.hidden = true;
  const list = el("div");
  const splicing = el("div");
  const cards = new Map<string, ReturnType<typeof channelCard>>();
  let funding = "";
  return {
    root: el("div", el("h2", "Channels"), banner, none, list, el("h2", "Splices"), splicing),
    show: (view) => {
      const needed = view.balance.closeNeedsCoins;
      // Made again only when it says something else, so an alert is not announced on every read.
      const said = needed === null ? "" : text.closeFunding(needed);
      if (said !== funding) {
        funding = said;
        banner.replaceChildren(...(needed === null ? [] : [closeFunding(needed)]));
      }
      for (const [id, made] of cards) {
        if (!view.cards.some((card) => card.id === id)) {
          made.root.remove();
          cards.delete(id);
        }
      }
      view.cards.forEach((card) => {
        let made = cards.get(card.id);
        if (made === undefined) {
          made = channelCard(card.id, canSend, actions);
          cards.set(card.id, made);
          list.append(made.root);
        }
        made.show(card);
      });
      none.hidden = view.cards.length > 0;
      const splices = view.balance.parts.flatMap((part) =>
        part.reason === "splicing" ? [el("li", text.pending(part))] : [],
      );
      splicing.replaceChildren(splices.length === 0 ? el("p", "No splice in progress.") : el("ul", ...splices));
    },
  };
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

function definitions(lines: readonly text.Line[]): HTMLDListElement {
  return el(
    "dl",
    ...lines.flatMap((line) => [el("dt", line.label), el("dd", line.copy ? copyable(line.value) : line.value)]),
  );
}

export function onchainPayment(read: OnchainPayment): Node[] {
  const hint = text.subOneHint(read);
  return [
    el("h2", "On-chain payment"),
    definitions(text.onchainLines(read)),
    ...(hint === null ? [] : [el("p", hint)]),
  ];
}

export interface DetailActions {
  bump(rate: string): void;
  check(): void;
}

/** An on-chain send with its fee bump; the form is made once, so a read keeps what was typed. */
export function onchainDetail(
  actions: DetailActions,
): { readonly root: HTMLElement; show(view: DetailView, canSend: boolean): void } {
  const read = el("section", el("h2", "On-chain payment"));
  const rate = rateInput("fee-rate");
  const bump = button("Bump fee", "submit");
  const form = submitted(el("form", el("label", "New fee rate, in sat/vB ", rate), bump), () => actions.bump(rate.value));
  form.hidden = true;
  const note = el("p");
  note.setAttribute("role", "alert");
  const check = button("Check again", "button", () => actions.check());
  check.hidden = true;
  return {
    root: el("div", read, form, note, check),
    show: (view, canSend) => {
      if (view.payment !== null) {
        read.replaceChildren(...onchainPayment(view.payment));
      }
      form.hidden = !(canSend && view.payment?.state.kind === "confirming");
      bump.disabled = view.phase === "negotiating" || view.phase === "submitting";
      note.textContent = view.note;
      check.hidden = view.phase !== "unknown";
    },
  };
}

export function link(fragment: string, label: string): HTMLAnchorElement {
  const made = el("a", label);
  made.href = fragment;
  return made;
}

export interface ActivityActions {
  more(): void;
  toggle(id: string, open: boolean): void;
}

function activityEntry(entry: ActivityEntry, open: boolean, nowMs: number, actions: ActivityActions): HTMLDetailsElement {
  const when = el("time", text.relativeTime(entry.createdAt, nowMs));
  when.dateTime = text.time(entry.createdAt);
  when.title = text.time(entry.createdAt);
  const fee = text.summaryFee(entry.kind);
  const summary = el(
    "summary",
    el("strong", text.delta(entry)),
    ` · ${text.activityKind(entry.kind.kind)}${fee === null ? "" : ` · ${fee}`} · ${text.activityStatus(entry.status)} · `,
    when,
  );
  const { kind } = entry;
  // In the summary, so a send is one click away; a link's click does not toggle the row.
  if (kind.kind === "onchain_send") {
    summary.append(" · ", link(`#/onchain-payments/${kind.paymentId}`, "Show the on-chain payment"));
  }
  const related =
    kind.kind === "ln_receive"
      ? link(`#/invoices/${kind.paymentHash}`, "Show the invoice")
      : kind.kind === "ln_send"
        ? link(`#/payments/${kind.paymentHash}`, "Show the payment")
        : null;
  const made = el("details", summary, definitions(text.activityLines(entry)), ...(related === null ? [] : [el("p", related)]));
  made.open = open;
  made.addEventListener("toggle", () => actions.toggle(entry.id, made.open));
  return made;
}

export function activity(view: View, nowMs: number, actions: ActivityActions): Node[] {
  const { feed, busy, expanded } = view;
  const items = feed.entries.map((item) => {
    if (item.kind === "problem") {
      const row = el("li", text.activityProblem(item));
      row.className = "problem";
      return row;
    }
    return el("li", activityEntry(item.entry, expanded.has(item.entry.id), nowMs, actions));
  });
  const list = el("ul", ...items);
  list.className = "activity";
  const more = el("button", "Load more");
  more.type = "button";
  more.disabled = busy;
  more.addEventListener("click", () => actions.more());
  const folded = feed.checkpoint;
  return [
    el("h2", "Activity"),
    ...(items.length > 0 ? [list] : feed.next === null ? [el("p", "No activity to list.")] : []),
    ...(feed.next === null ? [] : [more]),
    ...(folded === null || folded.count === 0 ? [] : [el("p", text.checkpoint(folded))]),
  ];
}

export interface SendActions {
  check(fields: Fields): void;
  lnurlAmount(typed: string, all: boolean): void;
  amount(typed: string, all: boolean): void;
  back(): void;
  pay(): void;
}

function input(name: string, numeric: boolean): HTMLInputElement {
  const made = el("input");
  made.name = name;
  made.autocomplete = "off";
  made.spellcheck = false;
  if (numeric) {
    made.inputMode = "numeric";
  }
  return made;
}

function rateInput(name: string): HTMLInputElement {
  const made = input(name, false);
  made.inputMode = "decimal";
  return made;
}

function button(label: string, type: "button" | "submit", press?: () => void): HTMLButtonElement {
  const made = el("button", label);
  made.type = type;
  if (press !== undefined) {
    made.addEventListener("click", press);
  }
  return made;
}

function submitted(made: HTMLFormElement, run: () => void): HTMLFormElement {
  made.addEventListener("submit", (event) => {
    event.preventDefault();
    run();
  });
  return made;
}

function noted(note: Note | null): Child[] {
  if (note === null) {
    return [];
  }
  return note.payment === null
    ? [note.message]
    : [note.message, " ", link(`#/payments/${note.payment}`, "Show the payment")];
}

/**
 * The send's steps. Each step's elements are made once and updated in place, so what was typed
 * stays and an estimate that arrives never replaces the button under a press.
 */
export function sendForm(actions: SendActions): { readonly root: HTMLElement; show(view: SendView): void } {
  const invoice = input("invoice", false);
  const maxFee = input("max-fee", true);
  const lnurlAmount = input("lnurl-amount", true);
  const lnurlAll = el("input");
  lnurlAll.type = "checkbox";
  lnurlAll.addEventListener("change", () => {
    lnurlAmount.disabled = lnurlAll.checked;
  });
  const amount = input("amount", true);
  const amountAll = el("input");
  amountAll.type = "checkbox";
  amountAll.addEventListener("change", () => {
    amount.disabled = amountAll.checked;
  });
  const check = button("Continue", "submit");
  const lnurlProceed = button("Continue", "submit");
  const proceed = button("Continue", "submit");
  const pay = button("Pay", "button", () => actions.pay());
  const backFromLnurl = button("Back", "button", () => actions.back());
  const backFromAmount = button("Back", "button", () => actions.back());
  const backFromConfirm = button("Back", "button", () => actions.back());
  const enter = submitted(
    el(
      "form",
      el("label", "Invoice or Lightning Address ", invoice),
      el("label", "Max routing fee, in sats (optional) ", maxFee),
      check,
    ),
    () => actions.check({ invoice: invoice.value, maxFee: maxFee.value }),
  );
  const lnurlTarget = el("p");
  const lnurlForm = submitted(
    el(
      "form",
      lnurlTarget,
      el("label", "Amount, in sats ", lnurlAmount),
      el("label", lnurlAll, " Send all"),
      lnurlProceed,
      " ",
      backFromLnurl,
    ),
    () => actions.lnurlAmount(lnurlAmount.value, lnurlAll.checked),
  );
  const quoted = el("section");
  const amountForm = submitted(
    el(
      "form",
      el("label", "Amount, in sats ", amount),
      el("label", amountAll, " Send all"),
      proceed,
      " ",
      backFromAmount,
    ),
    () => actions.amount(amount.value, amountAll.checked),
  );
  const estimateLine = el("p");
  const retryInvoiceCode = copyable("");
  const retryInvoice = el("details", el("summary", "Fetched invoice"), retryInvoiceCode);
  retryInvoice.hidden = true;
  const confirm = el("section", estimateLine, pay, " ", backFromConfirm, retryInvoice);
  const note = el("p");
  note.setAttribute("role", "alert");
  const steps = el("div");
  let step: SendView["step"] | null = null;
  return {
    root: el("div", steps, note),
    show: (view) => {
      if (view.step !== step) {
        step = view.step;
        if (view.step === "enter") {
          amount.value = "";
          amountAll.checked = false;
          amount.disabled = false;
          lnurlAmount.value = "";
          lnurlAll.checked = false;
          lnurlAmount.disabled = false;
          retryInvoice.hidden = true;
          retryInvoice.open = false;
          retryInvoiceCode.textContent = "";
          steps.replaceChildren(enter);
        } else if (view.step === "lnurlAmount") {
          lnurlTarget.textContent = `To ${view.target}.`;
          steps.replaceChildren(lnurlForm);
        } else if (view.step === "amount") {
          quoted.replaceChildren(...text.preflight(view.preflight).map((line) => el("p", line)));
          steps.replaceChildren(quoted, amountForm);
        } else {
          quoted.replaceChildren(
            ...text.preflight(view.preflight, { lnurl: view.lnurl, sendAll: view.sendAll }).map((line) => el("p", line)),
          );
          if (view.lnurl !== null) {
            retryInvoiceCode.textContent = view.lnurl.invoice;
            retryInvoice.hidden = false;
            retryInvoice.open = view.unsure;
          } else {
            retryInvoice.hidden = true;
            retryInvoice.open = false;
            retryInvoiceCode.textContent = "";
          }
          steps.replaceChildren(quoted, confirm);
        }
      }
      note.replaceChildren(...noted(view.note));
      switch (view.step) {
        case "amount":
          proceed.disabled = view.busy;
          amountAll.disabled = view.busy;
          amount.disabled = view.busy || amountAll.checked;
          break;
        case "confirm":
          estimateLine.textContent = view.estimate;
          estimateLine.hidden = view.estimate === "";
          pay.disabled = view.busy || view.unsure;
          backFromConfirm.disabled = view.busy || (view.unsure && view.lnurl !== null);
          if (view.unsure && view.lnurl !== null) {
            retryInvoice.open = true;
          }
          break;
        case "enter":
          check.disabled = view.busy;
          break;
        case "lnurlAmount":
          lnurlProceed.disabled = view.busy;
          lnurlAll.disabled = view.busy;
          lnurlAmount.disabled = view.busy || lnurlAll.checked;
          break;
      }
    },
  };
}

export interface OnchainActions {
  review(fields: OnchainFields): void;
  edited(): void;
  takeOverride(): void;
  choose(priority: FeePriority): void;
  custom(typed: string): void;
  useBelowEstimate(): void;
  back(): void;
  send(): void;
  sendAnyway(): void;
  sendBelowEstimate(): void;
  sendUnderNewId(): void;
  check(): void;
}

/** The on-chain send's steps, made once and updated in place as `sendForm`'s are. */
export function onchainForm(actions: OnchainActions): { readonly root: HTMLElement; show(view: OnchainView): void } {
  const address = input("address", false);
  const amount = input("amount", true);
  const all = el("input");
  all.type = "checkbox";
  all.addEventListener("change", () => {
    amount.disabled = all.checked;
  });
  const review = button("Review", "submit");
  const taken = button("", "button", () => actions.takeOverride());
  const enter = submitted(
    el(
      "form",
      el("label", "Address ", address),
      el("label", "Amount, in sats ", amount),
      el("label", all, " Send all"),
      review,
      " ",
      taken,
    ),
    () => actions.review({ address: address.value, amount: amount.value, all: all.checked }),
  );
  [address, amount].forEach((each) => each.addEventListener("input", () => actions.edited()));
  all.addEventListener("change", () => actions.edited());
  const lines = el("section");
  const send = button("Send", "button", () => actions.send());
  const anyway = button("Send again anyway", "button", () => actions.sendAnyway());
  const below = button("", "button", () => actions.sendBelowEstimate());
  const renewed = button("Send under a new id", "button", () => actions.sendUnderNewId());
  const check = button("Check the send", "button", () => actions.check());
  const back = button("Back", "button", () => actions.back());
  const notice = el("p");
  const cards = el("div");
  cards.className = "speeds";
  const rate = rateInput("custom-fee-rate");
  const useRate = button("Use this rate", "submit");
  const useBelow = button("", "button", () => actions.useBelowEstimate());
  const custom = el(
    "details",
    el("summary", "Custom rate"),
    submitted(el("form", el("label", "Fee rate, in sat/vB ", rate), useRate, " ", useBelow), () =>
      actions.custom(rate.value),
    ),
  );
  const confirm = el("div", notice, cards, custom, lines, send, anyway, below, renewed, " ", check, " ", back);
  const note = el("p");
  note.setAttribute("role", "alert");
  const steps = el("div");
  let shown: HTMLElement | null = null;
  return {
    root: el("div", steps, note),
    show: (view) => {
      const form = view.step === "confirm" ? confirm : enter;
      const entered = form !== shown;
      if (entered) {
        shown = form;
        steps.replaceChildren(form);
      }
      const checking = view.step === "checking";
      [address, all, review, taken].forEach((each) => (each.disabled = checking));
      amount.disabled = checking || all.checked;
      const named = (id: string | null, label: string): Node[] =>
        id === null ? [] : [link(`#/onchain-payments/${id}`, label)];
      if (view.step === "checking") {
        taken.hidden = true;
        note.replaceChildren("Checking the send.");
        return;
      }
      const said = [
        ...(view.note === null ? [] : [view.note, " "]),
        ...named(view.link, "Show the on-chain payment"),
      ];
      if (view.step === "enter") {
        const { override } = view;
        taken.hidden = override === null;
        taken.textContent = "Review anyway";
        note.replaceChildren(...said);
        return;
      }
      const { offer, pending, busy, tiers, belowRate } = view;
      const open = repriceable(view);
      const noticed = text.speedsNotice(tiers);
      notice.textContent = noticed ?? "";
      notice.hidden = noticed === null;
      cards.hidden = text.oneSpeed(tiers);
      cards.replaceChildren(
        ...tiers.tiers.map((tier) => {
          const card = button(text.speed(tier.priority), "button", () => actions.choose(tier.priority));
          card.append(...text.speedCard(tier, tiers, pending.base.all === true).map((line) => el("span", line)));
          card.ariaPressed = String(pending.fee?.kind === "priority" && pending.fee.priority === tier.priority);
          card.disabled = !open || !selectable(tier);
          return card;
        }),
      );
      if (entered) {
        rate.value = "";
        custom.open = !text.oneSpeed(tiers) || pending.fee === null;
      }
      [rate, useRate].forEach((each) => (each.disabled = !open));
      useBelow.hidden = belowRate === null;
      useBelow.disabled = !open;
      useBelow.textContent = belowRate === null ? "" : `Use ${formatSatPerKvb(belowRate)} anyway`;
      lines.replaceChildren(
        ...text.onchainConfirmation(pending, tiers).map((line) => el("p", line)),
        ...named(view.duplicateLink, "Show the earlier send"),
      );
      note.replaceChildren(...said);
      send.hidden = offer.kind !== "none" || chosenQuote(pending.fee, tiers) === null;
      send.textContent = pending.mayExist ? "Try again" : "Send";
      anyway.hidden = offer.kind !== "sendAnyway";
      below.hidden = offer.kind !== "belowEstimate";
      below.textContent = offer.kind === "belowEstimate" ? `Send at ${formatSatPerKvb(offer.rate)} anyway` : "";
      renewed.hidden = !(offer.kind === "idConflict" && offer.failed);
      check.hidden = !(pending.mayExist || offer.kind === "idConflict");
      [send, anyway, below, renewed, check].forEach((each) => (each.disabled = busy));
      back.disabled = busy || pending.mayExist;
    },
  };
}

export type SendMode = "lightning" | "onchain";

/** The `Lightning | On-chain` switch: both forms stay made, so a switch loses nothing typed. */
export function modeSwitch(
  forms: Record<SendMode, HTMLElement>,
): { readonly root: HTMLElement; lock(locked: boolean): void } {
  const body = el("div");
  const choose = (mode: SendMode): void => {
    body.replaceChildren(forms[mode]);
    lightning.ariaPressed = String(mode === "lightning");
    onchain.ariaPressed = String(mode === "onchain");
  };
  const lightning = button("Lightning", "button", () => choose("lightning"));
  const onchain = button("On-chain", "button", () => choose("onchain"));
  const tabs = el("p", lightning, " ", onchain);
  tabs.className = "modes";
  choose("lightning");
  return {
    root: el("div", tabs, body),
    lock: (locked) => {
      lightning.disabled = locked;
      onchain.disabled = locked;
    },
  };
}
