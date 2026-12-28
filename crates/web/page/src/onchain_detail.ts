// Spec 01, The web bridge: an on-chain send's page: its state, and the fee bump posted from it.

import { wholeRate } from "./amount.js";
import { type Answer, DAEMON_UNREACHABLE } from "./api.js";
import * as decode from "./decode.js";
import type { Failure, OnchainPayment, StreamEvent } from "./domain.js";
import { type Outcome, outcome } from "./outcome.js";
import * as text from "./text.js";

export interface View {
  readonly payment: OnchainPayment | null;
  readonly phase: "idle" | "negotiating" | "submitting" | "unknown";
  readonly note: string | null;
}

export interface Source {
  readonly id: string;
  readonly canSend: boolean;
  /** The page's read, repeated while the daemon fails; null where it said why it gave nothing. */
  read(): Promise<OnchainPayment | null>;
  /** One request, answered as the daemon is now. */
  get(path: string): Promise<Answer>;
  post(path: string, body: { readonly fee_rate_sat_per_vb: number }): Promise<Answer>;
  show(view: View): void;
  failed(error: unknown): void;
}

type Phase =
  | { readonly kind: "idle" }
  /** `before` is the txid the bump set out to replace. */
  | { readonly kind: "negotiating"; readonly before: string }
  /** What the stream said since the press, which the post's answer does not repeat. */
  | {
      readonly kind: "submitting";
      readonly failed: Failure | null;
      readonly interrupted: boolean;
      /** The `before` of the unknown bump this press retries. */
      readonly prior: string | null;
    }
  | { readonly kind: "unknown"; readonly before: string };

const ACCEPTED = "The bump request was accepted, but reading the send failed; outcome unknown.";
const EARLIER = "Earlier bump outcome is still unknown.";
const INTERRUPTED = "Stream interrupted while waiting for bump; outcome unknown. You can check again or retry.";
const NEGOTIATING = "Fee bump negotiating…";
const UNSURE = "The bump request may have been made; outcome unknown. Check again or retry.";

const BUSY_503: ReadonlySet<string> = new Set([
  "/problems/bump-refused",
  "/problems/channel-unusable",
  "/problems/lsp-unavailable",
  "/problems/onchain-payment-busy",
  "/problems/splice-starting",
]);

/** Whether the answer to a bump's `POST` proves that it started no bump. */
export function refusedBump(answer: Answer): boolean {
  if (answer.kind !== "problem") {
    return false;
  }
  const { status, problem } = answer;
  switch (status) {
    case 400:
    case 422:
      return true;
    case 409:
      // Another bump of this send is running, and its failure is still to be shown.
      return problem.type !== "/problems/onchain-payment-bump-in-progress";
    case 502:
      return problem.type === DAEMON_UNREACHABLE;
    case 503:
      return BUSY_503.has(problem.type);
    default:
      return false;
  }
}

/** What to say once `read` shows the bump of `before` is over; null while it may still be running. */
function over(read: OnchainPayment, before: string): string | null {
  const { state } = read;
  switch (state.kind) {
    case "confirmed":
    case "conflicted":
      return state.txid === before
        ? `The send is ${state.kind}.`
        : `Replaced with txid ${state.txid}; the send is ${state.kind}.`;
    case "confirming":
      return state.txid === before ? null : `Replaced with txid ${state.txid}.`;
    case "failed":
      return `The send failed: ${text.failure(state.failure)}.`;
    case "negotiating":
      return null;
  }
}

function bumpFailed(failed: Failure): string {
  return `Bump failed: ${text.failure(failed)}.`;
}

/** The page's state. An answer that arrives after `leave` is dropped. */
export class OnchainDetailFlow {
  #phase: Phase = { kind: "idle" };
  #payment: OnchainPayment | null = null;
  #note: string | null = null;
  /** Reads are numbered as they are made, so an older one never replaces a newer one. */
  #asked = 0;
  #shown = 0;
  #left = false;

  constructor(private readonly source: Source) {}

  refresh(): void {
    const read = ++this.#asked;
    this.source.read().then(
      (payment) => {
        if (this.#left || payment === null) {
          return;
        }
        this.#take(read, payment);
        this.#settle();
        this.#show();
      },
      (error: unknown) => {
        if (!this.#left) {
          this.source.failed(error);
        }
      },
    );
  }

  event(event: StreamEvent): void {
    if (event.kind === "lagged") {
      this.streamOpened();
      return;
    }
    if (event.path !== `/onchain-payments/${this.source.id}`) {
      return;
    }
    if (event.name === "onchain_payment_bump_failed" && event.failure !== null) {
      this.#failedEvent(event.failure);
    }
    this.refresh();
  }

  /** Events may have been missed: the stream opened, or lagged. */
  streamOpened(): void {
    if (this.#phase.kind === "submitting") {
      this.#phase = { ...this.#phase, interrupted: true };
    } else if (this.#phase.kind === "negotiating") {
      void this.#interrupted(this.#phase);
    }
  }

  /** Reads the send, posts the bump once, and reads it again. It never posts again by itself. */
  async bump(typed: string): Promise<void> {
    const busy = this.#phase.kind === "submitting" || this.#phase.kind === "negotiating";
    if (busy || !this.source.canSend || this.#payment?.state.kind !== "confirming") {
      return;
    }
    const rate = wholeRate(typed.trim());
    if (rate === null) {
      this.#note = "The fee rate is a whole number of sat/vB, at least 1.";
      this.#show();
      return;
    }
    const prior = this.#phase.kind === "unknown" ? this.#phase.before : null;
    this.#phase = { kind: "submitting", failed: null, interrupted: false, prior };
    this.#note = null;
    this.#show();
    let before: string | null = null;
    try {
      const first = await this.#get();
      if (this.#left) {
        return;
      }
      if (first.kind !== "value") {
        this.#stopOrUnknown(first.kind === "said" ? `Nothing was posted: ${first.message}` : null);
        return;
      }
      const { state } = this.#payment ?? first.value;
      if (state.kind !== "confirming") {
        this.#idle(this.#withFailure(`Nothing was posted: the send is ${state.kind}.`));
        return;
      }
      before = state.txid;
      const answer = await this.source.post(`/api/onchain-payments/${this.source.id}/bump`, {
        fee_rate_sat_per_vb: rate,
      });
      if (!this.#left) {
        await this.#answered(before, answer);
      }
    } catch (error) {
      if (this.#left) {
        return;
      }
      if (before === null) {
        this.#stopOrUnknown("Nothing was posted.");
      } else {
        this.#unknown(before, UNSURE);
      }
      this.source.failed(error);
    }
  }

  leave(): void {
    this.#left = true;
  }

  async #answered(before: string, answer: Answer): Promise<void> {
    const posted = outcome(answer, decode.onchainPayment, false);
    switch (posted.kind) {
      case "silent":
        // The session's end replaces the page; an aborted request may still have arrived.
        if (answer.kind === "aborted") {
          this.#unknown(before, UNSURE);
        }
        return;
      case "said":
        if (refusedBump(answer)) {
          this.#stopOrUnknown(posted.message);
        } else if (answer.kind === "problem" && answer.status === 409) {
          this.#unknown(before, posted.message);
        } else {
          this.#unknown(before, `${posted.message} ${UNSURE}`);
        }
        return;
      case "value":
        await this.#accepted(before);
    }
  }

  async #accepted(before: string): Promise<void> {
    const after = await this.#get();
    if (this.#left || this.#phase.kind !== "submitting") {
      return;
    }
    const { failed, interrupted } = this.#phase;
    if (after.kind !== "value") {
      this.#unknown(before, after.kind === "said" ? `${ACCEPTED} ${after.message}` : ACCEPTED);
      return;
    }
    const done = over(this.#payment ?? after.value, before);
    if (done !== null) {
      this.#idle(done);
    } else if (failed !== null) {
      this.#idle(bumpFailed(failed));
    } else if (interrupted) {
      this.#unknown(before, INTERRUPTED);
    } else {
      this.#phase = { kind: "negotiating", before };
      this.#note = NEGOTIATING;
      this.#show();
    }
  }

  async #interrupted(waiting: Phase): Promise<void> {
    try {
      const read = await this.#get();
      if (this.#left || this.#phase !== waiting || waiting.kind !== "negotiating") {
        return;
      }
      this.#unknown(waiting.before, read.kind === "said" ? `${INTERRUPTED} ${read.message}` : INTERRUPTED);
    } catch (error) {
      if (!this.#left && this.#phase === waiting && waiting.kind === "negotiating") {
        this.#unknown(waiting.before, INTERRUPTED);
        this.source.failed(error);
      }
    }
  }

  #failedEvent(failed: Failure): void {
    switch (this.#phase.kind) {
      case "idle":
        return;
      case "negotiating":
      case "unknown":
        this.#idle(bumpFailed(failed));
        return;
      case "submitting":
        this.#phase = { ...this.#phase, failed };
    }
  }

  async #get(): Promise<Outcome<OnchainPayment>> {
    const asked = ++this.#asked;
    const read = outcome(await this.source.get(`/api/onchain-payments/${this.source.id}`), decode.onchainPayment, false);
    if (!this.#left && read.kind === "value") {
      this.#take(asked, read.value);
      this.#settle();
      this.#show();
    }
    return read;
  }

  #take(read: number, payment: OnchainPayment): void {
    if (read > this.#shown) {
      this.#shown = read;
      this.#payment = payment;
    }
  }

  /** Ends the wait for a bump that the newest read shows is over. */
  #settle(): void {
    if ((this.#phase.kind === "negotiating" || this.#phase.kind === "unknown") && this.#payment !== null) {
      const done = over(this.#payment, this.#phase.before);
      if (done !== null) {
        this.#phase = { kind: "idle" };
        this.#note = done;
      }
    }
  }

  /** `message`, with a failure the stream reported meanwhile. */
  #withFailure(message: string): string {
    return this.#phase.kind === "submitting" && this.#phase.failed !== null
      ? `${message} ${bumpFailed(this.#phase.failed)}`
      : message;
  }

  /** Ends a press that started no bump; one that was retrying an unknown bump leaves it unknown. */
  #stopOrUnknown(note: string | null): void {
    const failed = this.#phase.kind === "submitting" ? this.#phase.failed : null;
    if (failed !== null) {
      this.#idle(note === null ? bumpFailed(failed) : this.#withFailure(note));
    } else if (this.#phase.kind === "submitting" && this.#phase.prior !== null) {
      this.#unknown(this.#phase.prior, note === null ? UNSURE : `${note} ${EARLIER}`);
    } else {
      this.#idle(note);
    }
  }

  #idle(note: string | null): void {
    this.#phase = { kind: "idle" };
    this.#note = note;
    this.#show();
  }

  #unknown(before: string, note: string): void {
    this.#note = this.#withFailure(note);
    this.#phase = { kind: "unknown", before };
    this.#settle();
    this.#show();
  }

  #show(): void {
    this.source.show({ payment: this.#payment, phase: this.#phase.kind, note: this.#note });
  }
}
