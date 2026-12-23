// Spec 01, The web bridge: each route's page: what it reads, what makes it read again, and what
// it shows. A page shows only what a signed read or request gave it.

import { type Answer, type Client, type Problem, mayHaveBeenMade } from "./api.js";
import { MAX_SATS, type SatsRefusal, formatted } from "./amount.js";
import type { Entry } from "./activity.js";
import * as decode from "./decode.js";
import type { Msat } from "./domain.js";
import { type Refusal, invoiceRequest } from "./receive.js";
import { type Route, fragmentOf, resource } from "./routes.js";
import * as text from "./text.js";
import * as views from "./views.js";

export interface Shell {
  readonly client: Client;
  /** Says what the last read of `source` came to while it is a failure; null once one succeeds. */
  problem(source: string, message: string | null): void;
  /** Reads everything again, as events are not replayed. */
  everything(): void;
  /** The resources events have named since the page opened, newest first. */
  activity(): readonly Entry[];
}

export interface Page {
  /** Reads again all it shows. */
  refresh(): void;
  /** Reads again what it shows of `path`, a resource an event names. */
  named(path: string): void;
  /** Leaves the page: what its reads still in flight give is dropped. */
  leave(): void;
}

function said(problem: Problem): string {
  return `${problem.title}: ${problem.detail}`;
}

/** What an answer came to: a value, something to say, or nothing, as a session's end says it. */
type Outcome<T> =
  | { readonly kind: "said"; readonly message: string }
  | { readonly kind: "silent" }
  | { readonly kind: "value"; readonly value: T };

/** What `answer` gives through `decoder`; after a `POST`, a daemon failure may have made it. */
function outcome<T>(answer: Answer, decoder: (value: unknown) => T, posted: boolean): Outcome<T> {
  switch (answer.kind) {
    case "aborted":
    case "ended":
      return { kind: "silent" };
    case "broken":
      return { kind: "said", message: answer.error.message };
    case "ok":
      try {
        return { kind: "value", value: decoder(answer.body) };
      } catch (error) {
        if (!(error instanceof decode.DecodeError)) {
          throw error;
        }
        return { kind: "said", message: error.message };
      }
    case "problem":
      return {
        kind: "said",
        message:
          posted && mayHaveBeenMade(answer.problem)
            ? `${said(answer.problem)} The request may have been made.`
            : said(answer.problem),
      };
  }
}

async function get<T>(shell: Shell, path: string, decoder: (value: unknown) => T): Promise<T | null> {
  const { answer, retried } = await shell.client.read(path, (problem) => shell.problem(path, said(problem)));
  if (retried) {
    shell.everything();
  }
  const read = outcome(answer, decoder, false);
  if (read.kind !== "silent") {
    shell.problem(path, read.kind === "said" ? read.message : null);
  }
  return read.kind === "value" ? read.value : null;
}

function failure(error: unknown): string {
  return `The page failed: ${error instanceof Error ? error.message : String(error)}`;
}

function failed(shell: Shell, error: unknown): void {
  shell.problem("page", failure(error));
}

/** A page that shows one read's nodes, replaced by each newer read's and never by an older one's. */
function reading(
  container: HTMLElement,
  shell: Shell,
  read: () => Promise<Node[] | null>,
  names: (path: string) => boolean,
): Page {
  let left = false;
  let latest = 0;
  const refresh = (): void => {
    const generation = ++latest;
    read().then(
      (nodes) => {
        if (!left && generation === latest && nodes !== null) {
          container.replaceChildren(...nodes);
          shell.problem("page", null);
        }
      },
      (error: unknown) => failed(shell, error),
    );
  };
  return {
    refresh,
    named: (path) => {
      if (names(path)) {
        refresh();
      }
    },
    leave: () => {
      left = true;
    },
  };
}

async function state(shell: Shell, path: string): Promise<string> {
  const named = resource(path);
  switch (named?.kind) {
    case "balance": {
      const read = await get(shell, "/api/balance", decode.balance);
      return read === null ? "Not read." : `${formatted(read.spendable)} spendable, ${formatted(read.pending)} pending.`;
    }
    case "invoice": {
      const read = await get(shell, `/api/invoices/${named.hash}`, decode.invoice);
      return read === null ? "Not read." : text.invoiceState(read.state);
    }
    case "payment": {
      const read = await get(shell, `/api/payments/${named.hash}`, decode.payment);
      return read === null ? "Not read." : text.paymentState(read.state);
    }
    case undefined:
      return "Not a resource this page reads.";
  }
}

/** The activity: every entry read on a refresh, and only the one an event names after it. */
function activity(container: HTMLElement, shell: Shell): Page {
  const states = new Map<string, string>();
  const latest = new Map<string, number>();
  let left = false;
  const render = (): void => {
    const items = shell.activity().map((entry) => {
      const fragment = fragmentOf(entry.path);
      const label = text.event(entry.name);
      return views.el("li", fragment === null ? label : views.link(fragment, label), ": ", states.get(entry.path) ?? "Reading.");
    });
    container.replaceChildren(
      views.el("h2", "Activity since this page opened"),
      items.length === 0 ? views.el("p", "Nothing has happened since this page opened.") : views.el("ul", ...items),
    );
  };
  const readOne = (path: string): void => {
    const generation = (latest.get(path) ?? 0) + 1;
    latest.set(path, generation);
    state(shell, path).then(
      (read) => {
        if (!left && latest.get(path) === generation) {
          states.set(path, read);
          render();
          shell.problem("page", null);
        }
      },
      (error: unknown) => failed(shell, error),
    );
  };
  return {
    refresh: () => {
      render();
      shell.activity().forEach((entry) => readOne(entry.path));
    },
    named: (path) => {
      render();
      readOne(path);
    },
    leave: () => {
      left = true;
    },
  };
}

const AMOUNT: Record<SatsRefusal, string> = {
  empty: "Enter an amount in whole sats.",
  notWholeSats: "The amount is whole sats: digits only, with no point or sign.",
  tooLarge: `The amount is at most ${MAX_SATS} sats.`,
};

const EXPIRY: Record<Extract<Refusal, { field: "expiry" }>["reason"], string> = {
  notWholeSeconds: "The expiry is whole seconds, or empty for the daemon's default.",
  tooLarge: "The expiry is at most 4294967295 seconds.",
};

function refused(refusal: Refusal): string {
  return refusal.field === "amount" ? AMOUNT[refusal.reason] : EXPIRY[refusal.reason];
}

function field(label: string, input: HTMLInputElement): HTMLLabelElement {
  return views.el("label", label, input);
}

function textInput(name: string): HTMLInputElement {
  const input = views.el("input");
  input.name = name;
  input.autocomplete = "off";
  return input;
}

function receive(container: HTMLElement, shell: Shell): Page {
  const amount = textInput("amount");
  amount.inputMode = "numeric";
  const description = textInput("description");
  const expiry = textInput("expiry");
  expiry.inputMode = "numeric";
  const submit = views.el("button", "Make the invoice");
  submit.type = "submit";
  const note = views.el("p");
  note.setAttribute("role", "alert");
  const result = views.el("section");
  const form = views.el(
    "form",
    field("Amount, in sats ", amount),
    field("Description ", description),
    field("Expiry, in seconds (empty for the daemon's default) ", expiry),
    submit,
  );
  let made: { readonly hash: string; readonly lspFee: Msat } | null = null;
  let left = false;
  const shown = reading(
    result,
    shell,
    async () => {
      const showing = made;
      if (showing === null) {
        return null;
      }
      const read = await get(shell, `/api/invoices/${showing.hash}`, decode.invoice);
      return read === null || made !== showing ? null : views.invoice(read, showing.lspFee);
    },
    (path) => made !== null && path === `/invoices/${made.hash}`,
  );
  form.addEventListener("submit", (event) => {
    event.preventDefault();
    const request = invoiceRequest({ amount: amount.value, description: description.value, expiry: expiry.value });
    if (request.kind === "refused") {
      note.textContent = refused(request);
      return;
    }
    note.textContent = "";
    submit.disabled = true;
    void shell.client
      .send("POST", "/api/invoices", request.body)
      .then((answer) => {
        if (left) {
          return;
        }
        const opened = outcome(answer, decode.made, true);
        if (opened.kind !== "value") {
          note.textContent = opened.kind === "said" ? opened.message : "";
          return;
        }
        const shown = views.invoice(opened.value.invoice, opened.value.lspFee);
        made = { hash: opened.value.invoice.paymentHash, lspFee: opened.value.lspFee };
        result.replaceChildren(...shown);
      })
      .catch((error: unknown) => {
        note.textContent = failure(error);
      })
      .finally(() => {
        submit.disabled = false;
      });
  });
  container.replaceChildren(views.el("h2", "Receive"), form, note, result);
  return {
    refresh: shown.refresh,
    named: shown.named,
    leave: () => {
      left = true;
      shown.leave();
    },
  };
}

function address(container: HTMLElement, shell: Shell): Page {
  const press = views.el("button", "New address");
  const note = views.el("p");
  note.setAttribute("role", "alert");
  const result = views.el("section");
  let left = false;
  press.addEventListener("click", () => {
    press.disabled = true;
    void shell.client
      .send("POST", "/api/addresses")
      .then((answer) => {
        if (left) {
          return;
        }
        const made = outcome(answer, decode.address, true);
        if (made.kind !== "value") {
          note.textContent = made.kind === "said" ? made.message : "";
          return;
        }
        note.textContent = "";
        result.replaceChildren(views.copyable(made.value.address), views.qrCode(made.value.qr, "The address as a QR code"));
      })
      .catch((error: unknown) => {
        note.textContent = failure(error);
      })
      .finally(() => {
        press.disabled = false;
      });
  });
  container.replaceChildren(
    views.el("h2", "Deposit address"),
    views.el("p", "Coins sent to it are spliced into the channel once they can be. Each press makes a new address."),
    press,
    note,
    result,
  );
  return {
    refresh: () => undefined,
    named: () => undefined,
    leave: () => {
      left = true;
    },
  };
}

export async function node(shell: Shell): Promise<string | null> {
  const read = await get(shell, "/api/node", decode.node);
  return read === null ? null : `Node ${read.id}`;
}

/** A payment to the wallet or from it moves the balance, and its event names only the payment. */
const everyEvent = (): boolean => true;

/** The page `route` names, shown in `container`. */
export function page(route: Route, container: HTMLElement, shell: Shell): Page {
  switch (route.kind) {
    case "activity":
      return activity(container, shell);
    case "address":
      return address(container, shell);
    case "balance":
      return reading(
        container,
        shell,
        async () => {
          const read = await get(shell, "/api/balance", decode.balance);
          return read === null ? null : views.balance(read);
        },
        everyEvent,
      );
    case "channels":
      return reading(
        container,
        shell,
        async () => {
          const [open, balance] = await Promise.all([
            get(shell, "/api/channels", decode.channels),
            get(shell, "/api/balance", decode.balance),
          ]);
          return open === null || balance === null ? null : views.channels(open, balance);
        },
        everyEvent,
      );
    case "invoice":
      return reading(
        container,
        shell,
        async () => {
          const read = await get(shell, `/api/invoices/${route.hash}`, decode.invoice);
          return read === null ? null : views.invoice(read, null);
        },
        (path) => path === `/invoices/${route.hash}`,
      );
    case "payment":
      return reading(
        container,
        shell,
        async () => {
          const read = await get(shell, `/api/payments/${route.hash}`, decode.payment);
          return read === null ? null : views.payment(read);
        },
        (path) => path === `/payments/${route.hash}`,
      );
    case "receive":
      return receive(container, shell);
    case "unknown":
      container.replaceChildren(views.el("h2", "No such page"), views.el("p", "The page has nothing at this address."));
      return { refresh: () => undefined, named: () => undefined, leave: () => undefined };
  }
}
