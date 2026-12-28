// Spec 01, The web bridge: an on-chain send from the page: checked, confirmed, and retried under
// one id for as long as it may exist.

import { type SatsRefusal, sats } from "./amount.js";
import { type Answer, DAEMON_UNREACHABLE, hex } from "./api.js";
import * as decode from "./decode.js";
import type { OnchainPayment } from "./domain.js";
import { outcome } from "./outcome.js";
import * as text from "./text.js";

export interface Fields {
  readonly address: string;
  readonly amount: string;
  readonly all: boolean;
  readonly feeRate: string;
}

/** What one confirmation sends, apart from its id and the overrides a refusal offers. */
export type BaseRequest = {
  readonly address: string;
  readonly fee_rate_sat_per_vb?: number;
} & ({ readonly all: true; readonly amount_msat?: never } | { readonly all?: never; readonly amount_msat: string });

/** The body of `POST /api/onchain-payments`. */
export type NewOnchainPayment = BaseRequest & {
  readonly id: string;
  readonly below_estimate?: true;
  readonly send_anyway?: true;
};

export type Refusal =
  | { readonly field: "address"; readonly reason: "empty" }
  | { readonly field: "amount"; readonly reason: SatsRefusal | "zero" }
  | { readonly field: "feeRate"; readonly reason: "notWholeRate" };

export type Request = { readonly kind: "ok"; readonly body: BaseRequest } | ({ readonly kind: "refused" } & Refusal);

/** The send the form describes; `all` ignores the amount, and an empty rate leaves the daemon's. */
export function onchainRequest(fields: Fields): Request {
  const address = fields.address.trim();
  if (address === "") {
    return { kind: "refused", field: "address", reason: "empty" };
  }
  const typedRate = fields.feeRate.trim();
  const rate = Number(typedRate);
  if (typedRate !== "" && !(/^[0-9]+$/.test(typedRate) && Number.isSafeInteger(rate) && rate >= 1)) {
    return { kind: "refused", field: "feeRate", reason: "notWholeRate" };
  }
  const named = typedRate === "" ? {} : { fee_rate_sat_per_vb: rate };
  if (fields.all) {
    return { kind: "ok", body: { address, all: true, ...named } };
  }
  const amount = sats(fields.amount.trim());
  if (amount.kind === "refused") {
    return { kind: "refused", field: "amount", reason: amount.reason };
  }
  return amount.amount === 0n
    ? { kind: "refused", field: "amount", reason: "zero" }
    : { kind: "ok", body: { address, amount_msat: amount.amount.toString(), ...named } };
}

const SATS: Record<SatsRefusal | "zero", string> = {
  empty: "is missing",
  notWholeSats: "is whole sats: digits only, with no point or sign",
  tooLarge: "is too large",
  zero: "is more than zero",
};

export function refused(refusal: Refusal): string {
  switch (refusal.field) {
    case "address":
      return "Enter an address.";
    case "amount":
      return `The amount ${SATS[refusal.reason]}.`;
    case "feeRate":
      return "The fee rate is a whole number of sat/vB, at least 1, or empty.";
  }
}

/**
 * What an answer to the `POST` proves about the send under its id. `absent`: the daemon looked
 * the id up and there is no send that may pay. `silent`: nothing about an earlier attempt.
 * `unsure`: the send may exist.
 */
export type Proof = "absent" | "silent" | "unsure";

export function proof(answer: Answer): Proof {
  if (answer.kind !== "problem") {
    return "unsure";
  }
  const { status, problem } = answer;
  const is = (code: number, type: string): boolean => status === code && problem.type === type;
  if (
    status === 422 ||
    is(409, "/problems/onchain-payment-duplicate") ||
    is(409, "/problems/splice-unlocked") ||
    is(503, "/problems/channel-unusable")
  ) {
    return "absent";
  }
  return status === 400 ||
    is(409, "/problems/onchain-payment-exists") ||
    is(409, "/problems/onchain-payment-id-conflict") ||
    is(502, DAEMON_UNREACHABLE) ||
    is(503, "/problems/splice-starting")
    ? "silent"
    : "unsure";
}

/** The step a refusal offers beyond posting the same body again. */
export type Offer =
  | { readonly kind: "belowEstimate"; readonly rate: number }
  /** The id is another request's; a new one only once a read shows that send failed. */
  | { readonly kind: "idConflict"; readonly failed: boolean }
  | { readonly kind: "none" }
  | { readonly kind: "sendAnyway" };

/** The one send a confirmation may post. */
export interface Pending {
  readonly id: string;
  readonly base: BaseRequest;
  readonly belowEstimate: boolean;
  readonly sendAnyway: boolean;
  /** A send under `id` may exist, so the id is not to be dropped. Only a proof clears it. */
  readonly mayExist: boolean;
}

export function body(pending: Pending): NewOnchainPayment {
  return {
    id: pending.id,
    ...pending.base,
    ...(pending.belowEstimate ? { below_estimate: true as const } : {}),
    ...(pending.sendAnyway ? { send_anyway: true as const } : {}),
  };
}

function offered(pending: Pending, answer: Answer): Offer {
  if (answer.kind !== "problem") {
    return { kind: "none" };
  }
  const rate = pending.base.fee_rate_sat_per_vb;
  switch (answer.problem.type) {
    case "/problems/fee-rate-below-estimate":
      return answer.status === 422 && rate !== undefined && !pending.belowEstimate
        ? { kind: "belowEstimate", rate }
        : { kind: "none" };
    case "/problems/onchain-payment-duplicate":
      return answer.status === 409 && !pending.sendAnyway ? { kind: "sendAnyway" } : { kind: "none" };
    case "/problems/onchain-payment-id-conflict":
      return answer.status === 409 ? { kind: "idConflict", failed: false } : { kind: "none" };
    default:
      return { kind: "none" };
  }
}

export type View =
  | { readonly step: "enter"; readonly note: string | null }
  | {
      readonly step: "confirm";
      readonly pending: Pending;
      readonly offer: Offer;
      readonly busy: boolean;
      readonly note: string | null;
      /** The send's id to link: this one's while it may exist, else what the refusal named. */
      readonly link: string | null;
    };

/** Whether leaving the confirmation, by Back or the mode switch, is refused. */
export function locked(view: View, posting: boolean): boolean {
  return view.step === "confirm" && (posting || view.pending.mayExist);
}

export interface Source {
  post(path: string, body: NewOnchainPayment): Promise<Answer>;
  get(path: string): Promise<Answer>;
  random(bytes: Uint8Array<ArrayBuffer>): Uint8Array<ArrayBuffer>;
  show(view: View, locked: boolean): void;
  sent(id: string): void;
  failed(error: unknown): void;
}

const UNSURE = "The request may have been made.";

/** The send's steps. An answer to a step since left, by `back` or `leave`, is dropped. */
export class OnchainSendFlow {
  #view: View = { step: "enter", note: null };
  #generation = 0;
  #posting = false;

  constructor(private readonly source: Source) {}

  /** Starts over at the form, unless the send is in flight or may exist. */
  back(): void {
    if (locked(this.#view, this.#posting)) {
      return;
    }
    this.#generation += 1;
    this.#show({ step: "enter", note: null });
  }

  review(fields: Fields): void {
    if (this.#view.step !== "enter") {
      return;
    }
    const request = onchainRequest(fields);
    if (request.kind === "refused") {
      this.#show({ step: "enter", note: refused(request) });
      return;
    }
    const pending = { id: this.#mint(), base: request.body, belowEstimate: false, sendAnyway: false, mayExist: false };
    this.#show({ step: "confirm", pending, offer: { kind: "none" }, busy: false, note: null, link: null });
  }

  /** Posts the pending send under its id. It never posts again by itself. */
  async send(): Promise<void> {
    await this.#post((pending, offer) => (offer.kind === "idConflict" ? null : pending));
  }

  /** Sends although an open send matches, under one new id however often it is pressed. */
  async sendAnyway(): Promise<void> {
    await this.#post((pending, offer) => {
      if (offer.kind === "idConflict") {
        return null;
      }
      return pending.sendAnyway
        ? pending
        : offer.kind === "sendAnyway"
          ? { ...pending, id: this.#mint(), sendAnyway: true }
          : null;
    });
  }

  async sendBelowEstimate(): Promise<void> {
    await this.#post((pending, offer) => {
      if (offer.kind === "idConflict") {
        return null;
      }
      return pending.belowEstimate || offer.kind === "belowEstimate" ? { ...pending, belowEstimate: true } : null;
    });
  }

  /** Sends under a new id, once a read showed that the send holding this one failed. */
  async sendUnderNewId(): Promise<void> {
    await this.#post((pending, offer) =>
      offer.kind === "idConflict" && offer.failed ? { ...pending, id: this.#mint(), mayExist: false } : null,
    );
  }

  /** Reads the send under the pending id; only a failed one proves anything. */
  async check(): Promise<void> {
    const view = this.#view;
    if (view.step !== "confirm" || view.busy) {
      return;
    }
    const generation = this.#generation;
    this.#show({ ...view, busy: true });
    try {
      const answer = await this.source.get(`/api/onchain-payments/${view.pending.id}`);
      if (generation === this.#generation) {
        this.#read(view, outcome(answer, decode.onchainPayment, false));
      }
    } catch (error) {
      if (generation === this.#generation) {
        this.#show({ ...view, busy: false });
        this.source.failed(error);
      }
    }
  }

  leave(): void {
    this.#generation += 1;
  }

  async #post(next: (pending: Pending, offer: Offer) => Pending | null): Promise<void> {
    const view = this.#view;
    if (view.step !== "confirm" || view.busy) {
      return;
    }
    const pending = next(view.pending, view.offer);
    if (pending === null) {
      return;
    }
    const generation = this.#generation;
    const posting = { step: "confirm", pending, offer: { kind: "none" }, busy: true, note: null, link: null } as const;
    this.#posting = true;
    this.#show(pending.mayExist ? { ...posting, link: pending.id } : posting);
    try {
      const answer = await this.source.post("/api/onchain-payments", body(pending));
      if (generation === this.#generation) {
        this.#posting = false;
        this.#answered(pending, answer);
      }
    } catch (error) {
      if (generation === this.#generation) {
        this.#posting = false;
        this.#unsure(pending, UNSURE);
        this.source.failed(error);
      }
    }
  }

  #answered(pending: Pending, answer: Answer): void {
    const made = outcome(answer, decode.onchainPayment, false);
    if (made.kind === "value") {
      this.source.sent(made.value.id);
      return;
    }
    // The session's end replaces the page; an aborted request may still have arrived.
    if (made.kind === "silent") {
      if (answer.kind === "aborted") {
        this.#unsure(pending, UNSURE);
      }
      return;
    }
    const proven = proof(answer);
    if (proven === "unsure") {
      this.#unsure(pending, `${made.message} ${UNSURE}`);
      return;
    }
    const mayExist = proven === "silent" && pending.mayExist;
    const named = answer.kind === "problem" ? answer.onchainPayment : null;
    this.#show({
      step: "confirm",
      pending: { ...pending, mayExist },
      offer: offered(pending, answer),
      busy: false,
      note: mayExist ? `${made.message} ${UNSURE}` : made.message,
      link: mayExist ? pending.id : named,
    });
  }

  #unsure(pending: Pending, note: string): void {
    this.#show({
      step: "confirm",
      pending: { ...pending, mayExist: true },
      offer: { kind: "none" },
      busy: false,
      note,
      link: pending.id,
    });
  }

  #read(view: Extract<View, { step: "confirm" }>, read: ReturnType<typeof outcome<OnchainPayment>>): void {
    switch (read.kind) {
      case "said":
        this.#show({ ...view, busy: false, note: read.message });
        return;
      case "silent":
        this.#show({ ...view, busy: false });
        return;
      case "value": {
        const { state } = read.value;
        if (state.kind !== "failed") {
          this.#show({ ...view, busy: false, note: `The send under this id is ${state.kind}.` });
          return;
        }
        this.#show({
          ...view,
          pending: { ...view.pending, mayExist: false },
          offer: view.offer.kind === "idConflict" ? { kind: "idConflict", failed: true } : view.offer,
          busy: false,
          note: `The send under this id failed: ${text.failure(state.failure)}.`,
        });
      }
    }
  }

  #mint(): string {
    return hex(this.source.random(new Uint8Array(32)));
  }

  #show(view: View): void {
    this.#view = view;
    this.source.show(view, locked(view, this.#posting));
  }
}
