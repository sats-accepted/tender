// Spec 01, The web bridge: the channels page: what it lists, and each channel's close, which a
// read never interrupts.

import { type Answer, mayHaveBeenMade } from "./api.js";
import * as decode from "./decode.js";
import type {
  ActivityClosingType,
  ActivityPage,
  Balance,
  Channel,
  CloseMode,
  StreamEvent,
} from "./domain.js";
import { said } from "./outcome.js";
import { closeProblem } from "./text.js";

export type CloseState =
  | { readonly kind: "idle" }
  /** The cooperative close's second step is open. */
  | { readonly kind: "confirming" }
  | { readonly kind: "submitting"; readonly mode: CloseMode; readonly prior: CloseState }
  /** `already` where the close was under way before this page asked. */
  | { readonly kind: "closing"; readonly mode: CloseMode; readonly already: boolean }
  /** The close may have started. */
  | { readonly kind: "ambiguous"; readonly mode: CloseMode; readonly message: string }
  /** `asked` is null where this page asked for no close; `type` while nothing says how it closed. */
  | { readonly kind: "closed"; readonly asked: CloseMode | null; readonly type: ActivityClosingType | null };

export interface Refusal {
  readonly message: string;
  /** A cooperative close the LSP cannot serve now, which a force-close does not need. */
  readonly pointToForce: boolean;
}

export interface Card {
  readonly id: string;
  /** Null once the channel is no longer listed. */
  readonly channel: Channel | null;
  readonly close: CloseState;
  readonly refusal: Refusal | null;
  /** The force-close's checkbox. */
  readonly acknowledged: boolean;
}

export interface View {
  readonly cards: readonly Card[];
  readonly balance: Balance;
}

export interface Source {
  /** The page's reads, each null where it said why it gave nothing. */
  channels(): Promise<readonly Channel[] | null>;
  balance(): Promise<Balance | null>;
  activity(): Promise<ActivityPage | null>;
  close(id: string, mode: CloseMode): Promise<Answer>;
  show(view: View): void;
  failed(error: unknown): void;
}

const LSP_CANNOT: ReadonlySet<string> = new Set([
  "/problems/peer-disconnected",
  "/problems/splice-starting",
  "/problems/splice-unlocked",
]);
const ALREADY_CLOSING = "/problems/channel-already-closing";

function asked(close: CloseState): CloseMode | null {
  switch (close.kind) {
    case "ambiguous":
    case "closing":
    case "submitting":
      return close.mode;
    case "closed":
      return close.asked;
    case "confirming":
    case "idle":
      return null;
  }
}

/** Whether a card stays while its channel is no longer listed. */
function followed(close: CloseState): boolean {
  return close.kind !== "idle" && close.kind !== "confirming";
}

function recorded(page: ActivityPage, id: string): ActivityClosingType | null {
  const found = page.entries.flatMap((item) =>
    item.kind === "entry" && item.entry.kind.kind === "channel_close" && item.entry.kind.channel === id
      ? [item.entry.kind.close.type]
      : [],
  );
  return found[0] ?? null;
}

/** Whether a cooperative close of `card` may be asked for. */
export function cooperable(card: Card): boolean {
  const { kind } = card.close;
  return (kind === "idle" || kind === "ambiguous") && card.channel !== null && card.channel.state !== "closing";
}

/** Whether a force-close of `card` may be asked for. */
export function forceable(card: Card): boolean {
  const { close } = card;
  switch (close.kind) {
    case "ambiguous":
    case "confirming":
    case "idle":
      return card.channel !== null;
    case "closing":
      return card.channel !== null && close.mode === "cooperative";
    case "closed":
    case "submitting":
      return false;
  }
}

/** The page's state. What arrives after `leave` is dropped. */
export class ChannelsFlow {
  readonly #cards = new Map<string, Card>();
  #balance: Balance | null = null;
  #generation = 0;
  #left = false;

  constructor(private readonly source: Source) {}

  refresh(): void {
    const generation = ++this.#generation;
    this.#read(generation).catch((error: unknown) => this.#failed(error));
  }

  event(event: StreamEvent): void {
    if (event.kind === "changed" && event.closed !== null) {
      const card = this.#cards.get(event.closed.channel);
      if (card !== undefined) {
        this.#set(card, { close: { kind: "closed", asked: asked(card.close), type: event.closed.type }, refusal: null });
        this.#show();
      }
    }
    this.refresh();
  }

  leave(): void {
    this.#left = true;
  }

  ask(id: string): void {
    const card = this.#cards.get(id);
    if (card !== undefined && cooperable(card)) {
      this.#set(card, { close: { kind: "confirming" }, refusal: null });
      this.#show();
    }
  }

  cancel(id: string): void {
    const card = this.#cards.get(id);
    if (card !== undefined) {
      this.#set(card, {
        close: card.close.kind === "confirming" ? { kind: "idle" } : card.close,
        acknowledged: false,
      });
      this.#show();
    }
  }

  acknowledge(id: string, acknowledged: boolean): void {
    const card = this.#cards.get(id);
    if (card !== undefined) {
      this.#set(card, { acknowledged });
      this.#show();
    }
  }

  async confirm(id: string): Promise<void> {
    const card = this.#cards.get(id);
    if (card?.close.kind === "confirming") {
      await this.#post(card, "cooperative");
    }
  }

  async force(id: string): Promise<void> {
    const card = this.#cards.get(id);
    if (card !== undefined && card.acknowledged && forceable(card)) {
      await this.#post(card, "force");
    }
  }

  /** Posts a close once; nothing here posts it again. */
  async #post(card: Card, mode: CloseMode): Promise<void> {
    const { id } = card;
    const prior: CloseState = card.close.kind === "confirming" ? { kind: "idle" } : card.close;
    const submitting: CloseState = { kind: "submitting", mode, prior };
    this.#set(card, { close: submitting, refusal: null, acknowledged: false });
    this.#show();
    try {
      const answer = await this.source.close(id, mode);
      const now = this.#cards.get(id);
      // `channel_closed` may have overtaken the answer.
      if (this.#left || now === undefined || now.close !== submitting) {
        return;
      }
      this.#set(now, answered(id, mode, prior, answer));
      this.#show();
      this.refresh();
    } catch (error) {
      this.#failed(error);
    }
  }

  async #read(generation: number): Promise<void> {
    const [channels, balance] = await Promise.all([this.source.channels(), this.source.balance()]);
    if (this.#left || generation !== this.#generation || channels === null || balance === null) {
      return;
    }
    this.#balance = balance;
    this.#list(channels);
    this.#show();
    // The event may have been missed, so the feed says how a followed channel closed.
    const unexplained = [...this.#cards.values()].filter(
      (card) => card.channel === null && (card.close.kind !== "closed" || card.close.type === null),
    );
    if (unexplained.length === 0) {
      return;
    }
    const page = await this.source.activity();
    if (this.#left || generation !== this.#generation) {
      return;
    }
    unexplained.forEach(({ id }) => {
      const card = this.#cards.get(id);
      if (card !== undefined && card.channel === null) {
        const known = card.close.kind === "closed" ? card.close.type : null;
        const type = known ?? (page === null ? null : recorded(page, id));
        this.#set(card, { close: { kind: "closed", asked: asked(card.close), type }, refusal: null });
      }
    });
    this.#show();
  }

  /** Takes a read's channels, keeping each card's place and what was asked of it. */
  #list(channels: readonly Channel[]): void {
    const listed = new Map(channels.map((channel) => [channel.id, channel]));
    for (const card of [...this.#cards.values()]) {
      const channel = listed.get(card.id) ?? null;
      if (channel === null && !followed(card.close)) {
        this.#cards.delete(card.id);
      } else {
        this.#set(card, { channel });
      }
    }
    for (const channel of channels) {
      if (!this.#cards.has(channel.id)) {
        this.#cards.set(channel.id, {
          id: channel.id,
          channel,
          close: { kind: "idle" },
          refusal: null,
          acknowledged: false,
        });
      }
    }
  }

  #set(card: Card, changes: Partial<Card>): void {
    this.#cards.set(card.id, { ...card, ...changes });
  }

  #show(): void {
    if (!this.#left && this.#balance !== null) {
      this.source.show({ cards: [...this.#cards.values()], balance: this.#balance });
    }
  }

  #failed(error: unknown): void {
    if (!this.#left) {
      this.source.failed(error);
    }
  }
}

/** What the answer to a close's `POST` leaves its card in. */
function answered(id: string, mode: CloseMode, prior: CloseState, answer: Answer): Pick<Card, "close" | "refusal"> {
  const unsure = (message: string): Pick<Card, "close" | "refusal"> => ({
    close: { kind: "ambiguous", mode, message },
    refusal: null,
  });
  switch (answer.kind) {
    case "aborted":
    case "ended":
      return unsure("The request was interrupted.");
    case "broken":
      return unsure(answer.error.message);
    case "ok":
      try {
        const accepted = decode.closeChannel(answer.body);
        return accepted.channelId === id && accepted.requestedMode === mode
          ? { close: { kind: "closing", mode, already: false }, refusal: null }
          : unsure("The answer named another close.");
      } catch (error) {
        if (!(error instanceof decode.DecodeError)) {
          throw error;
        }
        return unsure(error.message);
      }
    case "problem": {
      const { problem } = answer;
      if (mode === "cooperative" && problem.type === ALREADY_CLOSING) {
        return { close: { kind: "closing", mode, already: true }, refusal: null };
      }
      if (mayHaveBeenMade(problem)) {
        return unsure(said(problem));
      }
      return {
        close: prior,
        refusal: {
          message: closeProblem(problem, mode),
          pointToForce: mode === "cooperative" && LSP_CANNOT.has(problem.type),
        },
      };
    }
  }
}
