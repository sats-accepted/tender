// Spec 01, The web bridge: the activity feed as far as the page has read it.

import type { ActivityPage } from "./domain.js";

/** The path of the first page, or of the one after `cursor`. */
export function pathOf(cursor: string | null): string {
  return cursor === null ? "/api/activity" : `/api/activity?cursor=${encodeURIComponent(cursor)}`;
}

export function appended(feed: ActivityPage, older: ActivityPage): ActivityPage {
  return { entries: [...feed.entries, ...older.entries], checkpoint: older.checkpoint, next: older.next };
}

export interface View {
  readonly feed: ActivityPage;
  /** A read is in flight, so no other page is asked for. */
  readonly busy: boolean;
  /** The ids of the entries the user has expanded. */
  readonly expanded: ReadonlySet<string>;
}

export interface Source {
  /** A page, or null where the read came to nothing to show. */
  read(path: string): Promise<ActivityPage | null>;
  show(view: View): void;
  failed(error: unknown): void;
}

/** Reads the feed: from the first page on `refresh`, one page further on `more`. */
export class Feed {
  readonly #expanded = new Set<string>();
  #feed: ActivityPage | null = null;
  #generation = 0;
  #busy = false;

  constructor(private readonly source: Source) {}

  refresh(): void {
    this.#read(pathOf(null), (_, first) => first);
  }

  more(): void {
    const next = this.#feed?.next ?? null;
    if (!this.#busy && next !== null) {
      this.#read(pathOf(next), appended);
    }
  }

  toggle(id: string, open: boolean): void {
    if (open) {
      this.#expanded.add(id);
    } else {
      this.#expanded.delete(id);
    }
  }

  /** Drops what reads still in flight give. */
  leave(): void {
    this.#generation += 1;
  }

  #read(path: string, merge: (feed: ActivityPage, page: ActivityPage) => ActivityPage): void {
    const generation = ++this.#generation;
    this.#busy = true;
    this.#show();
    const done = (page: ActivityPage | null): void => {
      if (generation !== this.#generation) {
        return;
      }
      this.#busy = false;
      if (page !== null) {
        this.#feed = this.#feed === null ? page : merge(this.#feed, page);
      }
      this.#show();
    };
    this.source
      .read(path)
      .then(done, (error: unknown) => {
        if (generation !== this.#generation) {
          return;
        }
        done(null);
        this.source.failed(error);
      })
      .catch((error: unknown) => {
        if (generation === this.#generation) {
          this.source.failed(error);
        }
      });
  }

  #show(): void {
    if (this.#feed !== null) {
      this.source.show({ feed: this.#feed, busy: this.#busy, expanded: this.#expanded });
    }
  }
}
