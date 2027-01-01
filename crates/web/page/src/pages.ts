// Spec 01, The web bridge: each route's page: what it reads, what makes it read again, and what
// it shows. A page shows only what a signed read or request gave it.

import type { Client, Deps } from "./api.js";
import { MAX_SATS, type SatsRefusal, formatted } from "./amount.js";
import { Feed } from "./activity.js";
import { ChannelsFlow } from "./channels.js";
import * as decode from "./decode.js";
import { OnchainDetailFlow } from "./onchain_detail.js";
import { OnchainSendFlow } from "./onchain_send.js";
import { outcome, said } from "./outcome.js";
import type { Msat, StreamEvent } from "./domain.js";
import { type Refusal, invoiceRequest } from "./receive.js";
import type { Route } from "./routes.js";
import { SendFlow } from "./send.js";
import * as text from "./text.js";
import * as views from "./views.js";

export interface Shell {
  /** Whether the bridge forwards this session's sends. */
  readonly canSend: boolean;
  readonly client: Client;
  /** The source of the ids the page mints. */
  readonly random: Deps["random"];
  /** Says what the last read of `source` came to while it is a failure; null once one succeeds. */
  problem(source: string, message: string | null): void;
  /** Reads everything again, as events are not replayed. */
  everything(): void;
}

export interface Page {
  /** Reads again all it shows. */
  refresh(): void;
  /** An event of the stream: a cue to read again what it names. */
  event(event: StreamEvent): void;
  /** The stream opened, so events may have been missed; `refresh` follows. */
  streamOpened(): void;
  /** Leaves the page: what its reads still in flight give is dropped. */
  leave(): void;
}

const nothing = (): void => undefined;
/** A page with nothing to read. */
export const IDLE: Page = { refresh: nothing, event: nothing, streamOpened: nothing, leave: nothing };

/** A read of `path`, its failure said as `source`'s. */
async function get<T>(
  shell: Shell,
  path: string,
  decoder: (value: unknown) => T,
  source: string = path,
): Promise<T | null> {
  const { answer, retried } = await shell.client.read(path, (problem) => shell.problem(source, said(problem)));
  if (retried) {
    shell.everything();
  }
  const read = outcome(answer, decoder, false);
  if (read.kind !== "silent") {
    shell.problem(source, read.kind === "said" ? read.message : null);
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
    event: (event) => {
      if (event.kind === "changed" && names(event.path)) {
        refresh();
      }
    },
    streamOpened: nothing,
    leave: () => {
      left = true;
    },
  };
}

function activity(container: HTMLElement, shell: Shell): Page {
  const feed: Feed = new Feed({
    read: (path) => get(shell, path, decode.activityPage, "/api/activity"),
    show: (view) => {
      container.replaceChildren(...views.activity(view, Date.now(), actions));
      shell.problem("page", null);
    },
    failed: (error) => failed(shell, error),
  });
  const actions: views.ActivityActions = {
    more: () => feed.more(),
    toggle: (id, open) => feed.toggle(id, open),
  };
  container.replaceChildren(views.el("h2", "Activity"));
  return {
    refresh: () => feed.refresh(),
    event: (event) => {
      if (event.kind === "changed") {
        feed.refresh();
      }
    },
    streamOpened: nothing,
    leave: () => feed.leave(),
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
    event: shown.event,
    streamOpened: shown.streamOpened,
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
    ...IDLE,
    leave: () => {
      left = true;
    },
  };
}

function channels(container: HTMLElement, shell: Shell): Page {
  const shown = views.channelsPage(shell.canSend, {
    ask: (id) => flow.ask(id),
    cancel: (id) => flow.cancel(id),
    acknowledge: (id, acknowledged) => flow.acknowledge(id, acknowledged),
    confirm: (id) => void flow.confirm(id),
    force: (id) => void flow.force(id),
  });
  const flow: ChannelsFlow = new ChannelsFlow({
    channels: () => get(shell, "/api/channels", decode.channels),
    balance: () => get(shell, "/api/balance", decode.balance),
    activity: () => get(shell, "/api/activity", decode.activityPage),
    close: (id, mode) => shell.client.closeChannel(id, mode),
    show: (view) => {
      shown.show(view);
      shell.problem("page", null);
    },
    failed: (error) => failed(shell, error),
  });
  container.replaceChildren(shown.root);
  return {
    refresh: () => flow.refresh(),
    event: (event) => flow.event(event),
    streamOpened: nothing,
    leave: () => flow.leave(),
  };
}

function send(container: HTMLElement, shell: Shell): Page {
  if (!shell.canSend) {
    container.replaceChildren(
      views.el("h2", "Send"),
      views.el("p", "Sending is disabled: run `tender web --allow-send` to enable it."),
    );
    return IDLE;
  }
  const form = views.sendForm({
    check: (fields) => flow.check(fields),
    lnurlAmount: (typed, all) => flow.lnurlAmount(typed, all),
    amount: (typed, all) => flow.amount(typed, all),
    back: () => flow.back(),
    pay: () => void flow.pay(),
  });
  let lightningLocked = false;
  let onchainLocked = false;
  const syncModeLock = (): void => modes.lock(lightningLocked || onchainLocked);
  const flow: SendFlow = new SendFlow({
    post: (path, body) => shell.client.send("POST", path, body),
    show: (view) => {
      form.show(view);
      lightningLocked = view.step === "confirm" && view.busy;
      syncModeLock();
    },
    paid: (hash) => {
      location.hash = `#/payments/${hash}`;
    },
    failed: (error) => failed(shell, error),
  });
  const onchainForm = views.onchainForm({
    review: (fields) => onchain.review(fields),
    edited: () => onchain.edited(),
    takeOverride: () => onchain.takeOverride(),
    choose: (priority) => onchain.choose(priority),
    custom: (typed) => void onchain.custom(typed),
    useBelowEstimate: () => void onchain.useBelowEstimate(),
    back: () => onchain.back(),
    send: () => void onchain.send(),
    sendAnyway: () => void onchain.sendAnyway(),
    sendBelowEstimate: () => void onchain.sendBelowEstimate(),
    sendUnderNewId: () => void onchain.sendUnderNewId(),
    check: () => void onchain.check(),
  });
  const modes = views.modeSwitch({ lightning: form.root, onchain: onchainForm.root });
  const onchain: OnchainSendFlow = new OnchainSendFlow({
    post: (path, body) => shell.client.send("POST", path, body),
    get: (path) => shell.client.send("GET", path),
    random: shell.random,
    show: (view, locked) => {
      onchainForm.show(view);
      onchainLocked = locked;
      syncModeLock();
    },
    sent: (id) => {
      location.hash = `#/onchain-payments/${id}`;
    },
    failed: (error) => failed(shell, error),
  });
  container.replaceChildren(views.el("h2", "Send"), modes.root);
  flow.back();
  onchain.back();
  return {
    ...IDLE,
    leave: () => {
      flow.leave();
      onchain.leave();
    },
  };
}

function onchainDetail(container: HTMLElement, shell: Shell, id: string): Page {
  const shown = views.onchainDetail({ bump: (rate) => void flow.bump(rate), check: () => flow.refresh() });
  const flow: OnchainDetailFlow = new OnchainDetailFlow({
    id,
    canSend: shell.canSend,
    read: () => get(shell, `/api/onchain-payments/${id}`, decode.onchainPayment),
    get: (path) => shell.client.send("GET", path),
    post: (path, body) => shell.client.send("POST", path, body),
    show: (view) => {
      shown.show(view, shell.canSend);
      shell.problem("page", null);
    },
    failed: (error) => failed(shell, error),
  });
  container.replaceChildren(shown.root);
  return {
    refresh: () => flow.refresh(),
    event: (event) => flow.event(event),
    streamOpened: () => flow.streamOpened(),
    leave: () => flow.leave(),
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
      return channels(container, shell);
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
    case "onchainPayment":
      return onchainDetail(container, shell, route.id);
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
    case "send":
      return send(container, shell);
    case "unknown":
      container.replaceChildren(views.el("h2", "No such page"), views.el("p", "The page has nothing at this address."));
      return IDLE;
  }
}
