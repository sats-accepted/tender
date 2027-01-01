// Spec 01, The web bridge: an on-chain send's page: its state, and the fee bump posted from it.

import { decimalRate } from "./amount.js";
import { type Answer, DAEMON_UNREACHABLE } from "./api.js";
import * as decode from "./decode.js";
import type { Failure, OnchainPayment, SatPerKvb, StreamEvent } from "./domain.js";
import { ENTER_A_RATE } from "./onchain_send.js";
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
  post(path: string, body: { readonly fee_rate_sat_per_kvb: SatPerKvb }): Promise<Answer>;
  show(view: View): void;
  failed(error: unknown): void;
}

/** Which `onchain_payment_bump_failed` events are about the bump being waited for. */
interface Bump {
  /** Its id, once an answer or a read has given it. */
  active: string | null;
  /** The id the send showed before the press, which is not this bump's. */
  readonly stale: string | null;
}

interface Report {
  readonly failure: Failure;
  readonly bumpId: string | null;
}

/** `before` is the txid the bump set out to replace. */
interface Waited {
  readonly before: string;
  readonly bump: Bump;
}

type Phase =
  | { readonly kind: "idle" }
  | ({ readonly kind: "negotiating" } & Waited)
  /** What the stream said since the press, which the post's answer does not repeat. */
  | {
      readonly kind: "submitting";
      readonly reports: readonly Report[];
      readonly interrupted: boolean;
      /** The unknown bump this press retries. */
      readonly prior: Waited | null;
      readonly stale: string | null;
    }
  | ({ readonly kind: "unknown" } & Waited);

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

/** Whether `report` is about `bump`; null where only a read of the send can tell. */
function about(bump: Bump, report: Report): boolean | null {
  // An older daemon names no bump.
  if (report.bumpId === null) {
    return true;
  }
  if (bump.active !== null) {
    return report.bumpId === bump.active;
  }
  return report.bumpId === bump.stale ? false : null;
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
      this.#failedEvent({ failure: event.failure, bumpId: event.bumpId });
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
    const rate = decimalRate(typed.trim());
    if (rate === null) {
      this.#note = ENTER_A_RATE;
      this.#show();
      return;
    }
    const prior = this.#phase.kind === "unknown" ? this.#phase : null;
    const stale = this.#payment.bumpId;
    this.#phase = { kind: "submitting", reports: [], interrupted: false, prior, stale };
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
      const { state, bumpId } = this.#payment ?? first.value;
      this.#restale(bumpId);
      if (state.kind !== "confirming") {
        this.#idle(this.#withFailure(`Nothing was posted: the send is ${state.kind}.`, prior?.bump ?? this.#posted()));
        return;
      }
      if (prior !== null && bumpId !== prior.bump.stale) {
        prior.bump.active ??= bumpId;
      }
      before = state.txid;
      const answer = await this.source.post(`/api/onchain-payments/${this.source.id}/bump`, {
        fee_rate_sat_per_kvb: rate,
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
        this.#unknown(before, UNSURE, this.#posted());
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
          this.#unknown(before, UNSURE, this.#posted());
        }
        return;
      case "said":
        if (refusedBump(answer)) {
          this.#stopOrUnknown(posted.message);
        } else if (answer.kind === "problem" && answer.status === 409) {
          // The bump that refused this one may be the one the send showed before the press.
          this.#unknown(before, posted.message, { active: null, stale: null });
        } else {
          this.#unknown(before, `${posted.message} ${UNSURE}`, this.#posted());
        }
        return;
      case "value":
        await this.#accepted(before, posted.value);
    }
  }

  async #accepted(before: string, accepted: OnchainPayment): Promise<void> {
    if (this.#phase.kind !== "submitting") {
      return;
    }
    this.#take(++this.#asked, accepted);
    const { stale } = this.#phase;
    // An answer repeating the id shown before the press names an earlier bump, not this one.
    const active = accepted.bumpId === stale ? null : accepted.bumpId;
    const bump: Bump = { active, stale };
    // A splice handover with a new bump id names its own confirming baseline (spec 01).
    const baseline = active !== null && accepted.state.kind === "confirming" ? accepted.state.txid : before;
    let after: Outcome<OnchainPayment>;
    try {
      after = await this.#get();
    } catch (error) {
      if (!this.#left && this.#phase.kind === "submitting") {
        this.#unknown(baseline, ACCEPTED, bump);
        this.source.failed(error);
      }
      return;
    }
    if (this.#left || this.#phase.kind !== "submitting") {
      return;
    }
    const { reports, interrupted } = this.#phase;
    if (after.kind !== "value") {
      this.#unknown(baseline, after.kind === "said" ? `${ACCEPTED} ${after.message}` : ACCEPTED, bump);
      return;
    }
    const failed = reports.find((report) => about(bump, report) !== false);
    const done = over(this.#payment ?? after.value, baseline);
    if (done !== null) {
      this.#idle(done);
    } else if (failed !== undefined) {
      this.#idle(bumpFailed(failed.failure));
    } else if (interrupted) {
      this.#unknown(baseline, INTERRUPTED, bump);
    } else {
      this.#phase = { kind: "negotiating", before: baseline, bump };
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
      const note = read.kind === "said" ? `${INTERRUPTED} ${read.message}` : INTERRUPTED;
      this.#unknown(waiting.before, note, waiting.bump);
    } catch (error) {
      if (!this.#left && this.#phase === waiting && waiting.kind === "negotiating") {
        this.#unknown(waiting.before, INTERRUPTED, waiting.bump);
        this.source.failed(error);
      }
    }
  }

  #failedEvent(report: Report): void {
    switch (this.#phase.kind) {
      case "idle":
        return;
      case "negotiating":
      case "unknown": {
        const verdict = about(this.#phase.bump, report);
        if (verdict === true) {
          this.#idle(bumpFailed(report.failure));
        } else if (verdict === null) {
          void this.#learn(this.#phase, [report]);
        }
        return;
      }
      case "submitting":
        this.#phase = { ...this.#phase, reports: [...this.#phase.reports, report] };
    }
  }

  /** Reads the send for the id of `waiting`'s bump, then ends that wait if one of `reports` is about it. */
  async #learn(waiting: Waited, reports: readonly Report[]): Promise<void> {
    try {
      const read = await this.#get();
      if (this.#left || read.kind !== "value" || this.#phase !== waiting) {
        return;
      }
      const { bumpId } = this.#payment ?? read.value;
      // A daemon whose send names no bump leaves only the path to match on (spec 01).
      if (bumpId !== null) {
        if (bumpId === waiting.bump.stale) {
          return;
        }
        waiting.bump.active = bumpId;
      }
      const ours = reports.find((report) => bumpId === null || report.bumpId === bumpId);
      if (ours !== undefined) {
        this.#idle(bumpFailed(ours.failure));
      }
    } catch (error) {
      if (!this.#left) {
        this.source.failed(error);
      }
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

  /** What the stream reported during this press, if it is or may be about `bump`. */
  #reports(bump: Bump): readonly Report[] {
    return this.#phase.kind === "submitting"
      ? this.#phase.reports.filter((report) => about(bump, report) !== false)
      : [];
  }

  /** `message`, with a failure the stream reported meanwhile that may be about `bump`. */
  #withFailure(message: string, bump: Bump): string {
    const [report] = this.#reports(bump);
    return report === undefined ? message : `${message} ${bumpFailed(report.failure)}`;
  }

  /** This press's bump while its answer has not named it. */
  #posted(): Bump {
    return { active: null, stale: this.#phase.kind === "submitting" ? this.#phase.stale : null };
  }

  #restale(stale: string | null): void {
    if (this.#phase.kind === "submitting") {
      this.#phase = { ...this.#phase, stale };
    }
  }

  /** Ends a press that started no bump; one that was retrying an unknown bump leaves it unknown. */
  #stopOrUnknown(note: string | null): void {
    const prior = this.#phase.kind === "submitting" ? this.#phase.prior : null;
    const bump = prior?.bump ?? this.#posted();
    const failed = this.#reports(bump).find((report) => prior === null || about(bump, report) === true);
    if (failed !== undefined) {
      const said = bumpFailed(failed.failure);
      this.#idle(note === null ? said : `${note} ${said}`);
    } else if (prior !== null) {
      this.#unknown(prior.before, note === null ? UNSURE : `${note} ${EARLIER}`, prior.bump);
    } else {
      this.#idle(note);
    }
  }

  #idle(note: string | null): void {
    this.#phase = { kind: "idle" };
    this.#note = note;
    this.#show();
  }

  #unknown(before: string, note: string, bump: Bump): void {
    const reports = this.#reports(bump);
    const ours = reports.find((report) => about(bump, report) === true);
    this.#note = ours === undefined ? note : `${note} ${bumpFailed(ours.failure)}`;
    this.#phase = { kind: "unknown", before, bump };
    this.#settle();
    this.#show();
    if (ours === undefined && reports.length > 0 && this.#phase.kind === "unknown") {
      void this.#learn(this.#phase, reports);
    }
  }

  #show(): void {
    this.source.show({ payment: this.#payment, phase: this.#phase.kind, note: this.#note });
  }
}
