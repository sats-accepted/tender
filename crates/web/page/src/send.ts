// Spec 01, The web bridge: a send from the page: checked, confirmed, then posted once a press.

import { type SatsRefusal, MAX_SATS, sats } from "./amount.js";
import { type Answer, mayHaveBeenMade } from "./api.js";
import * as decode from "./decode.js";
import type { Msat, PaymentPreflight } from "./domain.js";
import { outcome } from "./outcome.js";
import * as text from "./text.js";

/** The body of `POST /api/payments`, its preflight and its estimate. */
export interface NewPayment {
  readonly bolt11: string;
  readonly amount_msat?: string;
  readonly all?: boolean;
  readonly max_routing_fee_msat?: string;
}

/** The body of `POST /api/lnurl-invoices`. */
export interface NewLnurlInvoice {
  readonly target: string;
  readonly amount_msat?: string;
  readonly all?: boolean;
  readonly max_routing_fee_msat?: string;
}

export type PostBody = NewLnurlInvoice | NewPayment;

export interface LnurlContext {
  readonly target: string;
  readonly invoice: string;
  readonly clamped: boolean;
  readonly description: string;
}

export interface SendAllContext {
  readonly maxFee: Msat | null;
}

export interface Fields {
  readonly invoice: string;
  readonly maxFee: string;
}

export type Refusal =
  | { readonly field: "amount" | "maxFee"; readonly reason: SatsRefusal }
  | { readonly field: "invoice"; readonly reason: "bip353" | "empty" };

export type Request = { readonly kind: "ok"; readonly body: NewPayment } | ({ readonly kind: "refused" } & Refusal);

export type LnurlRequest =
  | { readonly kind: "ok"; readonly body: NewLnurlInvoice }
  | ({ readonly kind: "refused" } & Refusal);

function stripLightningScheme(raw: string): string {
  const trimmed = raw.trim();
  return trimmed.toLowerCase().startsWith("lightning:") ? trimmed.slice("lightning:".length) : trimmed;
}

export function isBip353(raw: string): boolean {
  const stripped = stripLightningScheme(raw);
  return stripped.startsWith("\u20bf") && !/\s/.test(stripped);
}

/** Whether `raw` is a Lightning Address (including `@domain`) or `lnurl1...`, excluding `bitcoin:` URIs. */
export function isLnurlTarget(raw: string): boolean {
  const stripped = stripLightningScheme(raw);
  if (stripped === "" || /\s/.test(stripped) || stripped.toLowerCase().startsWith("bitcoin:")) {
    return false;
  }
  if (stripped.toLowerCase().startsWith("lnurl1")) {
    return true;
  }
  const at = stripped.indexOf("@");
  return at >= 0 && at < stripped.length - 1 && stripped.indexOf("@", at + 1) === -1;
}

/** The send the form describes; an empty fee limit leaves the daemon's default. */
export function sendRequest(fields: Fields): Request {
  const bolt11 = fields.invoice.trim();
  if (bolt11 === "") {
    return { kind: "refused", field: "invoice", reason: "empty" };
  }
  if (isBip353(bolt11)) {
    return { kind: "refused", field: "invoice", reason: "bip353" };
  }
  if (fields.maxFee === "") {
    return { kind: "ok", body: { bolt11 } };
  }
  const maxFee = sats(fields.maxFee);
  return maxFee.kind === "refused"
    ? { kind: "refused", field: "maxFee", reason: maxFee.reason }
    : { kind: "ok", body: { bolt11, max_routing_fee_msat: maxFee.amount.toString() } };
}

/** `body` with the amount typed for an invoice that names none. */
export function withAmount(body: NewPayment, typed: string): Request {
  const amount = sats(typed);
  return amount.kind === "refused"
    ? { kind: "refused", field: "amount", reason: amount.reason }
    : { kind: "ok", body: { ...body, amount_msat: amount.amount.toString() } };
}

export function lnurlRequest(
  target: string,
  typed: string,
  all: boolean,
  maxFeeMsat?: string,
): LnurlRequest {
  const fee = maxFeeMsat === undefined ? {} : { max_routing_fee_msat: maxFeeMsat };
  if (all) {
    return { kind: "ok", body: { target, all: true, ...fee } };
  }
  const amount = sats(typed);
  return amount.kind === "refused"
    ? { kind: "refused", field: "amount", reason: amount.reason }
    : { kind: "ok", body: { target, amount_msat: amount.amount.toString(), ...fee } };
}

const SATS: Record<SatsRefusal, string> = {
  empty: "is missing",
  notWholeSats: "is whole sats: digits only, with no point or sign",
  tooLarge: `is at most ${MAX_SATS} sats`,
};

export function refused(refusal: Refusal): string {
  switch (refusal.field) {
    case "amount":
      return `The amount ${SATS[refusal.reason]}.`;
    case "invoice":
      return refusal.reason === "bip353"
        ? "Bitcoin DNS payment addresses (\u20bfname@domain) are not supported yet; use a Lightning Address or invoice."
        : "Enter an invoice or Lightning Address.";
    case "maxFee":
      return `The max routing fee ${SATS[refusal.reason]}.`;
  }
}

/** Something to say, with the payment it is about where one is known. */
export interface Note {
  readonly message: string;
  readonly payment: string | null;
}

export type SendView =
  | { readonly step: "enter"; readonly busy: boolean; readonly note: Note | null }
  | { readonly step: "lnurlAmount"; readonly target: string; readonly busy: boolean; readonly note: Note | null }
  | { readonly step: "amount"; readonly preflight: PaymentPreflight; readonly busy: boolean; readonly note: Note | null }
  | {
      readonly step: "confirm";
      readonly preflight: PaymentPreflight;
      readonly lnurl: LnurlContext | null;
      readonly sendAll: SendAllContext | null;
      readonly estimate: string;
      readonly busy: boolean;
      /** The send may have been made, so this confirmation posts no other. */
      readonly unsure: boolean;
      readonly note: Note | null;
    };

export interface Source {
  post(path: string, body: PostBody): Promise<Answer>;
  show(view: SendView): void;
  paid(paymentHash: string): void;
  failed(error: unknown): void;
}

const ESTIMATING = "Estimating routing fee...";
const UNSURE = "The request may have been made.";
const LNURL_UNSURE =
  "Check the payment status first; starting over with the Lightning Address asks for a new invoice and could pay twice. Copy this invoice before leaving or reloading if you need to check or retry it.";

function note(message: string, payment: string | null = null): Note {
  return { message, payment };
}

/** The send's steps. An answer to a step since left, by another action or `leave`, is dropped. */
export class SendFlow {
  #view: SendView = { step: "enter", busy: false, note: null };
  /** What the last check asked, which `amount` and `pay` build on. */
  #body: NewPayment | null = null;
  #lnurlMaxFee: string | undefined = undefined;
  #generation = 0;
  #paying = false;

  constructor(private readonly source: Source) {}

  /** Starts over at the invoice or Lightning Address. */
  back(): void {
    if (this.#paying || (this.#view.step === "confirm" && this.#view.unsure && this.#view.lnurl !== null)) {
      return;
    }
    this.#generation += 1;
    this.#body = null;
    this.#lnurlMaxFee = undefined;
    this.#show({ step: "enter", busy: false, note: null });
  }

  check(fields: Fields): void {
    if (this.#paying) {
      return;
    }
    const request = sendRequest(fields);
    if (request.kind === "refused") {
      this.#generation += 1;
      this.#show({ step: "enter", busy: false, note: note(refused(request)) });
      return;
    }
    if (isLnurlTarget(request.body.bolt11)) {
      this.#generation += 1;
      this.#body = null;
      this.#lnurlMaxFee = request.body.max_routing_fee_msat;
      this.#show({ step: "lnurlAmount", target: request.body.bolt11, busy: false, note: null });
      return;
    }
    this.#preflight(request.body, { step: "enter", busy: false, note: null }, null);
  }

  lnurlAmount(typed: string, all = false): void {
    const view = this.#view;
    if (view.step !== "lnurlAmount" || this.#paying) {
      return;
    }
    const request = lnurlRequest(view.target, typed, all, this.#lnurlMaxFee);
    if (request.kind === "refused") {
      this.#generation += 1;
      this.#show({ ...view, busy: false, note: note(refused(request)) });
      return;
    }
    const generation = ++this.#generation;
    this.#show({ ...view, busy: true, note: null });
    this.source
      .post("/api/lnurl-invoices", request.body)
      .then((answer) => {
        if (generation !== this.#generation) {
          return;
        }
        const fetched = outcome(answer, decode.lnurlInvoice, false);
        if (fetched.kind !== "value") {
          const payment = answer.kind === "problem" ? answer.payment : null;
          this.#show({
            ...view,
            busy: false,
            note: fetched.kind === "said" ? note(fetched.message, payment) : null,
          });
          return;
        }
        const { invoice, maxRoutingFee, clamped, description } = fetched.value;
        const paymentBody: NewPayment = {
          bolt11: invoice,
          max_routing_fee_msat: maxRoutingFee.toString(),
        };
        this.#preflight(paymentBody, view, { target: view.target, invoice, clamped, description });
      })
      .catch((error: unknown) => {
        if (generation === this.#generation) {
          this.source.failed(error);
        }
      });
  }

  amount(typed: string, all = false): void {
    const view = this.#view;
    const body = this.#body;
    if (view.step !== "amount" || body === null) {
      return;
    }
    if (all) {
      this.#generation += 1;
      const maxFee =
        body.max_routing_fee_msat === undefined ? null : decode.msat(body.max_routing_fee_msat, "max_routing_fee_msat");
      const fee = body.max_routing_fee_msat === undefined ? {} : { max_routing_fee_msat: body.max_routing_fee_msat };
      this.#body = { bolt11: body.bolt11, all: true, ...fee };
      // Only POST /payments takes `all`; /preflight and /estimate-fee reject it.
      this.#show({
        step: "confirm",
        preflight: view.preflight,
        lnurl: null,
        sendAll: { maxFee },
        estimate: "",
        busy: false,
        unsure: false,
        note: null,
      });
      return;
    }
    const request = withAmount(body, typed);
    if (request.kind === "refused") {
      this.#generation += 1;
      this.#show({ ...view, busy: false, note: note(refused(request)) });
      return;
    }
    this.#preflight(request.body, view, null);
  }

  /** Posts the confirmed send. It never posts again by itself. */
  async pay(): Promise<void> {
    const view = this.#view;
    const body = this.#body;
    if (view.step !== "confirm" || view.unsure || body === null || this.#paying) {
      return;
    }
    const generation = this.#generation;
    this.#paying = true;
    this.#show({ ...view, busy: true, note: null });
    try {
      const answer = await this.source.post("/api/payments", body);
      if (generation !== this.#generation) {
        return;
      }
      this.#paying = false;
      this.#paid(answer, view.preflight.paymentHash);
    } catch (error) {
      if (generation === this.#generation) {
        this.source.failed(error);
      }
    }
  }

  leave(): void {
    this.#generation += 1;
  }

  #paid(answer: Answer, hash: string): void {
    const view = this.#view;
    const made = outcome(answer, decode.payment, true);
    if (view.step !== "confirm" || made.kind === "silent") {
      return;
    }
    if (made.kind === "value") {
      this.source.paid(made.value.paymentHash);
      return;
    }
    // A success that cannot be read was still a success to the daemon.
    const unreadable = answer.kind === "ok" || answer.kind === "broken";
    const unsure = unreadable || (answer.kind === "problem" && mayHaveBeenMade(answer.problem));
    const payment = answer.kind === "problem" ? answer.payment : null;
    const base = unreadable ? `${made.message} ${UNSURE}` : made.message;
    const message = unsure && view.lnurl !== null ? `${base} ${LNURL_UNSURE}` : base;
    this.#show({
      ...view,
      busy: false,
      unsure,
      note: note(message, payment ?? (unsure ? hash : null)),
    });
  }

  /** Checks `body`, showing `from` as busy meanwhile and again if it is refused. */
  #preflight(
    body: NewPayment,
    from: Extract<SendView, { step: "amount" | "enter" | "lnurlAmount" }>,
    lnurl: LnurlContext | null,
  ): void {
    const generation = ++this.#generation;
    this.#show({ ...from, busy: true, note: null });
    this.source
      .post("/api/payments/preflight", body)
      .then((answer) => {
        if (generation !== this.#generation) {
          return;
        }
        const checked = outcome(answer, decode.preflight, false);
        if (checked.kind !== "value") {
          const payment = answer.kind === "problem" ? answer.payment : null;
          this.#show({ ...from, busy: false, note: checked.kind === "said" ? note(checked.message, payment) : null });
          return;
        }
        this.#checked(body, checked.value, lnurl);
      })
      .catch((error: unknown) => {
        if (generation === this.#generation) {
          this.source.failed(error);
        }
      });
  }

  #checked(body: NewPayment, preflight: PaymentPreflight, lnurl: LnurlContext | null): void {
    this.#body = body;
    if (preflight.quote === null) {
      this.#show({ step: "amount", preflight, busy: false, note: null });
      return;
    }
    this.#show({
      step: "confirm",
      preflight,
      lnurl,
      sendAll: null,
      estimate: ESTIMATING,
      busy: false,
      unsure: false,
      note: null,
    });
    this.#estimate(body);
  }

  /** Estimates beside the confirmation, which does not wait for it. */
  #estimate(body: NewPayment): void {
    const generation = this.#generation;
    const say = (line: string): void => {
      if (generation === this.#generation && this.#view.step === "confirm") {
        this.#show({ ...this.#view, estimate: line });
      }
    };
    this.source
      .post("/api/payments/estimate-fee", body)
      .then((answer) => {
        const read = outcome(answer, decode.estimate, false);
        if (read.kind !== "silent") {
          say(read.kind === "value" ? text.estimate(read.value) : `Est. fee not known: ${read.message}`);
        }
      })
      .catch((error: unknown) => {
        if (generation === this.#generation) {
          this.source.failed(error);
        }
      });
  }

  #show(view: SendView): void {
    this.#view = view;
    this.source.show(view);
  }
}
