// Spec 01, The web bridge: an on-chain send from the page: checked, confirmed, and retried under
// one id for as long as it may exist.

import { type SatsRefusal, decimalRate, sats } from "./amount.js";
import { type Answer, DAEMON_UNREACHABLE, hex } from "./api.js";
import * as decode from "./decode.js";
import type {
  FeePriority,
  OnchainPayment,
  OnchainPaymentPreflight,
  OnchainTierPreflight,
  SatPerKvb,
  TierQuote,
} from "./domain.js";
import { outcome } from "./outcome.js";
import * as text from "./text.js";

export interface Fields {
  readonly address: string;
  readonly amount: string;
  readonly all: boolean;
}

/** Where a send goes and what it carries; its fee is chosen at the confirmation. */
export type BaseRequest = {
  readonly address: string;
} & ({ readonly all: true; readonly amount_msat?: never } | { readonly all?: never; readonly amount_msat: string });

/** The body of `POST /api/onchain-payments/preflight-tiers`. */
export type PreflightOnchainTiers = BaseRequest & { readonly send_anyway?: true };

/** The body of `POST /api/onchain-payments/preflight`, for a custom rate. */
export type PreflightOnchainPayment = PreflightOnchainTiers & {
  readonly fee_rate_sat_per_kvb: SatPerKvb;
  readonly below_estimate?: true;
};

/** The body of `POST /api/onchain-payments`. */
export type NewOnchainPayment = PreflightOnchainTiers & {
  readonly id: string;
  readonly below_estimate?: true;
} & (
    | { readonly fee_priority: FeePriority; readonly fee_rate_sat_per_kvb?: never }
    | { readonly fee_priority?: never; readonly fee_rate_sat_per_kvb: SatPerKvb }
  );

export type Refusal =
  | { readonly field: "address"; readonly reason: "empty" }
  | { readonly field: "amount"; readonly reason: SatsRefusal | "zero" };

export type Request = { readonly kind: "ok"; readonly body: BaseRequest } | ({ readonly kind: "refused" } & Refusal);

/** The send the form describes; `all` ignores the amount. */
export function onchainRequest(fields: Fields): Request {
  const address = fields.address.trim();
  if (address === "") {
    return { kind: "refused", field: "address", reason: "empty" };
  }
  if (fields.all) {
    return { kind: "ok", body: { address, all: true } };
  }
  const amount = sats(fields.amount.trim());
  if (amount.kind === "refused") {
    return { kind: "refused", field: "amount", reason: amount.reason };
  }
  return amount.amount === 0n
    ? { kind: "refused", field: "amount", reason: "zero" }
    : { kind: "ok", body: { address, amount_msat: amount.amount.toString() } };
}

export const ENTER_A_RATE = "Enter at least 0.1 sat/vB.";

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
  | { readonly kind: "belowEstimate"; readonly rate: SatPerKvb }
  /** The id is another request's; a new one only once a read shows that send failed. */
  | { readonly kind: "idConflict"; readonly failed: boolean }
  | { readonly kind: "none" }
  | { readonly kind: "sendAnyway" };

/** The fee chosen at the confirmation. */
export type Fee =
  | { readonly kind: "priority"; readonly priority: FeePriority }
  /** A custom rate, with the check that priced it. */
  | { readonly kind: "rate"; readonly rate: SatPerKvb; readonly quote: OnchainPaymentPreflight };

/** The one send a confirmation may post. */
export interface Pending {
  readonly id: string;
  readonly base: BaseRequest;
  /** Null while no priority can be sent and no custom rate is chosen. */
  readonly fee: Fee | null;
  readonly belowEstimate: boolean;
  readonly sendAnyway: boolean;
  /** A send under `id` may exist, so the id is not to be dropped. Only a proof clears it. */
  readonly mayExist: boolean;
}

export function selectable(tier: TierQuote): boolean {
  return !tier.overLimit && tier.outcome.kind === "available";
}

/** `medium`, else `low`, else nothing: `high` is only ever chosen by hand. */
export function defaultFee({ tiers: [low, medium] }: OnchainTierPreflight): Fee | null {
  const found = [medium, low].find(selectable);
  return found === undefined ? null : { kind: "priority", priority: found.priority };
}

/** What the chosen fee would send and cost. */
export function chosenQuote(fee: Fee | null, tiers: OnchainTierPreflight): OnchainPaymentPreflight | null {
  if (fee === null) {
    return null;
  }
  if (fee.kind === "rate") {
    return fee.quote;
  }
  const tier = tiers.tiers.find((each) => each.priority === fee.priority);
  if (tier === undefined || tier.outcome.kind !== "available") {
    return null;
  }
  const { amount, fee: paid } = tier.outcome;
  const read = { amount, fee: paid, feeRate: tier.rate, estimate: tier.rate };
  return tiers.source === "direct"
    ? { ...read, source: tiers.source, leftOut: tiers.leftOut }
    : { ...read, source: tiers.source, leftOut: null };
}

export function body(pending: Pending & { readonly fee: Fee }): NewOnchainPayment {
  const { fee } = pending;
  return {
    id: pending.id,
    ...pending.base,
    ...(fee.kind === "priority" ? { fee_priority: fee.priority } : { fee_rate_sat_per_kvb: fee.rate }),
    ...(pending.belowEstimate ? { below_estimate: true as const } : {}),
    ...(pending.sendAnyway ? { send_anyway: true as const } : {}),
  };
}

function offered(pending: Pending, answer: Answer): Offer {
  if (answer.kind !== "problem") {
    return { kind: "none" };
  }
  switch (answer.problem.type) {
    case "/problems/fee-rate-below-estimate":
      return answer.status === 422 && pending.fee?.kind === "rate" && !pending.belowEstimate
        ? { kind: "belowEstimate", rate: pending.fee.rate }
        : { kind: "none" };
    case "/problems/onchain-payment-duplicate":
      return answer.status === 409 && !pending.sendAnyway ? { kind: "sendAnyway" } : { kind: "none" };
    case "/problems/onchain-payment-id-conflict":
      return answer.status === 409 ? { kind: "idConflict", failed: false } : { kind: "none" };
    default:
      return { kind: "none" };
  }
}

/** The override a check refused as a duplicate offers, which an edit of the form drops. */
export interface EnterOverride {
  readonly base: BaseRequest;
  /** The open send the override passes, if the refusal named it. */
  readonly link: string | null;
}

export type View =
  | {
      readonly step: "enter";
      readonly note: string | null;
      /** The send the refusal named. */
      readonly link: string | null;
      readonly override: EnterOverride | null;
    }
  | { readonly step: "checking"; readonly base: BaseRequest }
  | {
      readonly step: "confirm";
      readonly pending: Pending;
      readonly tiers: OnchainTierPreflight;
      /** A custom rate refused as below the estimate, which can be taken anyway. */
      readonly belowRate: SatPerKvb | null;
      readonly duplicateLink: string | null;
      readonly offer: Offer;
      readonly busy: boolean;
      readonly note: string | null;
      /** The send's id to link: this one's while it may exist, else what the refusal named. */
      readonly link: string | null;
    };

type Confirm = Extract<View, { step: "confirm" }>;

/** Whether leaving the confirmation, by Back or the mode switch, is refused. */
export function locked(view: View, posting: boolean): boolean {
  return view.step === "confirm" && (posting || view.pending.mayExist);
}

/** Whether the fee can be chosen again: a new choice takes a new id, so none may be in use. */
export function repriceable(view: Confirm): boolean {
  return !view.busy && !view.pending.mayExist && view.offer.kind !== "idConflict";
}

export interface Source {
  post(path: string, body: PreflightOnchainTiers | PreflightOnchainPayment | NewOnchainPayment): Promise<Answer>;
  get(path: string): Promise<Answer>;
  random(bytes: Uint8Array<ArrayBuffer>): Uint8Array<ArrayBuffer>;
  show(view: View, locked: boolean): void;
  sent(id: string): void;
  failed(error: unknown): void;
}

const UNSURE = "The request may have been made.";

function entering(note: string | null): View {
  return { step: "enter", note, link: null, override: null };
}

function override(base: BaseRequest, sendAnyway: boolean, answer: Answer): EnterOverride | null {
  return !sendAnyway &&
    answer.kind === "problem" &&
    answer.status === 409 &&
    answer.problem.type === "/problems/onchain-payment-duplicate"
    ? { base, link: answer.onchainPayment }
    : null;
}

/** The send's steps. An answer to a step since left, by `back` or `leave`, is dropped. */
export class OnchainSendFlow {
  #view: View = entering(null);
  #generation = 0;
  #posting = false;

  constructor(private readonly source: Source) {}

  /** Starts over at the form, unless the send is in flight or may exist. */
  back(): void {
    if (locked(this.#view, this.#posting)) {
      return;
    }
    this.#generation += 1;
    this.#show(entering(null));
  }

  /** The form changed, so what a refusal offered is for a request it no longer describes. */
  edited(): void {
    if (this.#view.step === "enter" && this.#view.override !== null) {
      this.#show({ ...this.#view, override: null });
    }
  }

  review(fields: Fields): void {
    if (this.#view.step !== "enter") {
      return;
    }
    const request = onchainRequest(fields);
    if (request.kind === "refused") {
      this.#show(entering(refused(request)));
      return;
    }
    void this.#preflight(request.body, null);
  }

  /** Checks the refused request again with the override its refusal offered. */
  takeOverride(): void {
    if (this.#view.step !== "enter" || this.#view.override === null) {
      return;
    }
    const { base, link } = this.#view.override;
    void this.#preflight(base, { link });
  }

  /** Chooses a priority's speed at the confirmation. */
  choose(priority: FeePriority): void {
    const view = this.#view;
    if (view.step !== "confirm" || !repriceable(view)) {
      return;
    }
    const tier = view.tiers.tiers.find((each) => each.priority === priority);
    if (tier === undefined || !selectable(tier)) {
      return;
    }
    this.#repriced(view, { kind: "priority", priority }, false);
  }

  /** Checks a custom rate; the choice changes only if the check passes. */
  async custom(typed: string): Promise<void> {
    const view = this.#view;
    if (view.step !== "confirm" || !repriceable(view)) {
      return;
    }
    const rate = decimalRate(typed.trim());
    if (rate === null) {
      this.#show({ ...view, belowRate: null, note: ENTER_A_RATE, link: null });
      return;
    }
    await this.#price(view, rate, false);
  }

  /** Checks the custom rate refused as below the estimate again, allowing it. */
  async useBelowEstimate(): Promise<void> {
    const view = this.#view;
    if (view.step !== "confirm" || !repriceable(view) || view.belowRate === null) {
      return;
    }
    await this.#price(view, view.belowRate, true);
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

  async #preflight(base: BaseRequest, duplicate: { readonly link: string | null } | null): Promise<void> {
    const generation = this.#generation;
    this.#show({ step: "checking", base });
    try {
      const sendAnyway = duplicate !== null;
      const answer = await this.source.post("/api/onchain-payments/preflight-tiers", {
        ...base,
        ...(sendAnyway ? { send_anyway: true as const } : {}),
      });
      if (generation === this.#generation) {
        this.#checked(base, duplicate, answer);
      }
    } catch (error) {
      if (generation === this.#generation) {
        this.#show(entering("The check failed."));
        this.source.failed(error);
      }
    }
  }

  #checked(base: BaseRequest, duplicate: { readonly link: string | null } | null, answer: Answer): void {
    const read = outcome(answer, decode.onchainTiers, false);
    switch (read.kind) {
      case "said":
        this.#show({
          step: "enter",
          note: read.message,
          link: answer.kind === "problem" ? answer.onchainPayment : null,
          override: override(base, duplicate !== null, answer),
        });
        return;
      case "silent":
        this.#show(entering(null));
        return;
      case "value":
        this.#show({
          step: "confirm",
          pending: {
            id: this.#mint(),
            base,
            fee: defaultFee(read.value),
            belowEstimate: false,
            sendAnyway: duplicate !== null,
            mayExist: false,
          },
          tiers: read.value,
          belowRate: null,
          duplicateLink: duplicate?.link ?? null,
          offer: { kind: "none" },
          busy: false,
          note: null,
          link: null,
        });
    }
  }

  async #price(view: Confirm, rate: SatPerKvb, belowEstimate: boolean): Promise<void> {
    const generation = this.#generation;
    const checking = { ...view, belowRate: null, busy: true, note: null, link: null };
    this.#show(checking);
    try {
      const answer = await this.source.post("/api/onchain-payments/preflight", {
        ...view.pending.base,
        fee_rate_sat_per_kvb: rate,
        ...(belowEstimate ? { below_estimate: true as const } : {}),
        ...(view.pending.sendAnyway ? { send_anyway: true as const } : {}),
      });
      if (generation !== this.#generation) {
        return;
      }
      const read = outcome(answer, decode.onchainPreflight, false);
      switch (read.kind) {
        case "said": {
          const type = answer.kind === "problem" ? answer.problem.type : null;
          this.#show({
            ...checking,
            belowRate: !belowEstimate && type === "/problems/fee-rate-below-estimate" ? rate : null,
            busy: false,
            note: read.message,
            link: answer.kind === "problem" ? answer.onchainPayment : null,
          });
          return;
        }
        case "silent":
          this.#show({ ...checking, busy: false });
          return;
        case "value":
          this.#repriced(view, { kind: "rate", rate, quote: read.value }, belowEstimate);
      }
    } catch (error) {
      if (generation === this.#generation) {
        this.#show({ ...checking, busy: false, note: "The check failed." });
        this.source.failed(error);
      }
    }
  }

  /** A new fee is a new confirmation, under a new id. */
  #repriced(view: Confirm, fee: Fee, belowEstimate: boolean): void {
    this.#show({
      ...view,
      pending: { ...view.pending, id: this.#mint(), fee, belowEstimate },
      belowRate: null,
      offer: { kind: "none" },
      busy: false,
      note: null,
      link: null,
    });
  }

  async #post(next: (pending: Pending, offer: Offer) => Pending | null): Promise<void> {
    const view = this.#view;
    if (view.step !== "confirm" || view.busy) {
      return;
    }
    const pending = next(view.pending, view.offer);
    if (pending === null || pending.fee === null) {
      return;
    }
    const request = body({ ...pending, fee: pending.fee });
    const generation = this.#generation;
    const posting = {
      ...view,
      pending,
      belowRate: null,
      offer: { kind: "none" },
      busy: true,
      note: null,
      link: null,
    } as const;
    this.#posting = true;
    this.#show(pending.mayExist ? { ...posting, link: pending.id } : posting);
    try {
      const answer = await this.source.post("/api/onchain-payments", request);
      if (generation === this.#generation) {
        this.#posting = false;
        this.#answered(view, pending, answer);
      }
    } catch (error) {
      if (generation === this.#generation) {
        this.#posting = false;
        this.#unsure(view, pending, UNSURE);
        this.source.failed(error);
      }
    }
  }

  #answered(view: Confirm, pending: Pending, answer: Answer): void {
    const made = outcome(answer, decode.onchainPayment, false);
    if (made.kind === "value") {
      this.source.sent(made.value.id);
      return;
    }
    // The session's end replaces the page; an aborted request may still have arrived.
    if (made.kind === "silent") {
      if (answer.kind === "aborted") {
        this.#unsure(view, pending, UNSURE);
      }
      return;
    }
    const proven = proof(answer);
    if (proven === "unsure") {
      this.#unsure(view, pending, `${made.message} ${UNSURE}`);
      return;
    }
    const mayExist = proven === "silent" && pending.mayExist;
    const named = answer.kind === "problem" ? answer.onchainPayment : null;
    this.#show({
      ...view,
      pending: { ...pending, mayExist },
      offer: offered(pending, answer),
      busy: false,
      note: mayExist ? `${made.message} ${UNSURE}` : made.message,
      link: mayExist ? pending.id : named,
    });
  }

  #unsure(view: Confirm, pending: Pending, note: string): void {
    this.#show({
      ...view,
      pending: { ...pending, mayExist: true },
      offer: { kind: "none" },
      busy: false,
      note,
      link: pending.id,
    });
  }

  #read(view: Confirm, read: ReturnType<typeof outcome<OnchainPayment>>): void {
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
