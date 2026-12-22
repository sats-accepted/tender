// Spec 01, The web bridge: the page's event stream, held only while the page is visible,
// opened with a ticket, and after a failure opened again only once a signed read says how.

import { type Client, type Deps, type Problem, RETRY_MILLIS } from "./api.js";
import { DecodeError, streamEvent } from "./decode.js";
import type { StreamEvent } from "./domain.js";

/** The parts of `EventSource` the page uses. */
export interface Source {
  addEventListener(type: string, listener: (event: Event) => void): void;
  close(): void;
}

export interface Watcher {
  /** The stream opened: what it would have named since the last read is read again. */
  opened(): void;
  event(event: StreamEvent): void;
  broken(error: DecodeError): void;
  /** No live updates for now, as `problem` says when the daemon failed. */
  unavailable(problem: Problem | null): void;
}

export interface EventDeps {
  readonly client: Client;
  readonly sleep: Deps["sleep"];
  readonly open: (url: string) => Source;
  readonly hidden: () => boolean;
  readonly names: readonly string[];
  readonly watcher: Watcher;
}

function ticket(body: unknown): string | null {
  if (typeof body !== "object" || body === null) {
    return null;
  }
  const value = (body as { ticket?: unknown }).ticket;
  return typeof value === "string" && /^[0-9a-f]{64}$/.test(value) ? value : null;
}

/**
 * The stream of one session. Each connection is a generation: closing the stream starts a new
 * one, and what an older one still awaits acts on nothing.
 */
export class Events {
  #source: Source | null = null;
  #generation = 0;
  #failed: { readonly opened: boolean } | null = null;

  constructor(private readonly deps: EventDeps) {
    deps.client.onEnd(() => this.stop());
  }

  /** Opens the stream, unless the page is hidden or it is open; after a failure, as `#recover` does. */
  start(): void {
    if (this.deps.hidden() || this.#source !== null || this.deps.client.ended) {
      return;
    }
    const generation = ++this.#generation;
    void (this.#failed === null ? this.#connect(generation) : this.#recover(generation, this.#failed.opened));
  }

  stop(): void {
    this.#generation += 1;
    this.#source?.close();
    this.#source = null;
  }

  /** Follows the page's visibility: closed while hidden, opened again once visible. */
  visibility(): void {
    if (this.deps.hidden()) {
      this.stop();
    } else {
      this.start();
    }
  }

  #current(generation: number): boolean {
    return generation === this.#generation && !this.deps.client.ended;
  }

  async #connect(generation: number): Promise<void> {
    const { client, watcher } = this.deps;
    const answer = await client.send("POST", "/api/events/ticket");
    if (!this.#current(generation)) {
      return;
    }
    if (answer.kind === "problem") {
      watcher.unavailable(answer.problem);
      return;
    }
    if (answer.kind === "broken") {
      watcher.broken(answer.error);
      return;
    }
    const taken = answer.kind === "ok" ? ticket(answer.body) : null;
    if (taken === null) {
      if (answer.kind === "ok") {
        watcher.broken(new DecodeError("Malformed", "the answer to a ticket names no ticket"));
      }
      return;
    }
    const source = this.deps.open(`/api/events?ticket=${taken}`);
    this.#source = source;
    let opened = false;
    source.addEventListener("open", () => {
      if (this.#current(generation)) {
        opened = true;
        this.#failed = null;
        watcher.opened();
      }
    });
    source.addEventListener("error", () => {
      source.close();
      if (this.#current(generation)) {
        this.#source = null;
        this.#failed = { opened };
        void this.#recover(++this.#generation, opened);
      }
    });
    this.deps.names.forEach((name) =>
      source.addEventListener(name, (event) => {
        if (this.#current(generation)) {
          this.#received(name, event);
        }
      }),
    );
  }

  #received(name: string, event: Event): void {
    const data = (event as MessageEvent<unknown>).data;
    let read: StreamEvent;
    try {
      read = streamEvent(name, typeof data === "string" ? data : "");
    } catch (error) {
      if (error instanceof DecodeError) {
        this.deps.watcher.broken(error);
        return;
      }
      throw error;
    }
    this.deps.watcher.event(read);
    if (read.kind === "lagged") {
      this.stop();
      this.start();
    }
  }

  /** After a failed stream: `/api/node` first, then a ticket, a second later if it never opened. */
  async #recover(generation: number, opened: boolean): Promise<void> {
    const { client, watcher } = this.deps;
    const { answer } = await client.read("/api/node", (problem) => watcher.unavailable(problem));
    if (!this.#current(generation)) {
      return;
    }
    if (answer.kind !== "ok") {
      client.end();
      return;
    }
    if (!opened) {
      watcher.unavailable(null);
      await this.deps.sleep(RETRY_MILLIS);
      if (!this.#current(generation)) {
        return;
      }
    }
    if (!this.deps.hidden()) {
      void this.#connect(generation);
    }
  }
}
