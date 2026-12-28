// Spec 01, The web bridge: the page's shell. It takes a code from its form, holds the
// session it opens, routes to a page, and reads again on events, focus and Refresh.

import { Client, type Deps, keep, kept } from "./api.js";
import { EVENT_NAMES } from "./event-names.js";
import { Events } from "./events.js";
import { type Page, type Shell, node, page } from "./pages.js";
import { route } from "./routes.js";
import { codeOf, exchange } from "./session.js";
import { el } from "./views.js";

const ENDED =
  "This session has ended. If tender web still runs, press Enter there for a new code; " +
  "otherwise run tender web again, open the address it prints and enter the code there.";
const LAGGED = "Some updates were missed, so the page read everything again.";
const LAGGING = "Some updates were missed; reading everything again.";
const LIVE = "Live.";
const MALFORMED = "That is not a code: enter the 64 characters tender web prints after \"Code:\".";
const NO_SESSION = "Enter a code tender web prints to start a session.";
const NOT_LIVE =
  "This code is not live: a code opens one session within 60 s of being printed. " +
  "Press Enter in tender web for a new one.";
const OPENING = "Opening the session.";
const UNAVAILABLE = "Live updates unavailable; trying again.";
const UNREACHABLE = "tender web does not answer. Run it, and open the address it prints.";
const USED = "This code was already used, and the session it opened is now closed. Press Enter in tender web for a new code.";

const deps: Deps = {
  fetch: (input, init) => fetch(input, init),
  subtle: crypto.subtle,
  random: (bytes) => crypto.getRandomValues(bytes),
  sleep: (millis) => new Promise((resolve) => setTimeout(resolve, millis)),
};

function element(id: string): HTMLElement {
  const found = document.getElementById(id);
  if (found === null) {
    throw new Error(`index.html has no #${id}`);
  }
  return found;
}

const nodeLine = element("node");
const statusLine = element("status");
const banner = element("banner");
const refresh = element("refresh");
const sendLink = element("send");
const content = element("content");

interface Current {
  readonly client: Client;
  readonly events: Events;
  /** The shell of the session's own read, the node's; each page gets a shell of its own. */
  readonly shell: Shell;
  page: Page;
  lagged: boolean;
}

let current: Current | null = null;
let takes = 0;
let shown = 0;
let rereading = false;
/** The stream's state, or why there is no session. */
let stream = "";
/** What each read's source last came to while it is a failure, the latest last. */
const failures = new Map<string, string>();

function showStatus(): void {
  statusLine.textContent = [...failures.values()].at(-1) ?? stream;
}

function fail(source: string, message: string | null): void {
  failures.delete(source);
  if (message !== null) {
    failures.set(source, message);
  }
  showStatus();
}

function say(message: string): void {
  stream = message;
  failures.clear();
  showStatus();
}

function clear(): void {
  current?.events.stop();
  current?.client.retire();
  current?.page.leave();
  current = null;
  sendLink.hidden = true;
  nodeLine.textContent = "";
  banner.textContent = "";
  content.replaceChildren();
}

const NOTHING: Page = { refresh: () => undefined, named: () => undefined, leave: () => undefined };

function readNode(shell: Shell): void {
  void node(shell).then((line) => {
    if (line !== null && current?.shell === shell) {
      nodeLine.textContent = line;
    }
  });
}

function everything(): void {
  if (current !== null) {
    readNode(current.shell);
    current.page.refresh();
  }
}

/** Reads everything again once, however many reads ask for it in this task. */
function everythingSoon(): void {
  if (!rereading) {
    rereading = true;
    queueMicrotask(() => {
      rereading = false;
      everything();
    });
  }
}

const NODE = "/api/node";
const STREAM = "stream";

function show(fragment: string): void {
  if (current === null) {
    return;
  }
  const { client, shell } = current;
  const generation = ++shown;
  current.page.leave();
  content.replaceChildren();
  [...failures.keys()].filter((source) => source !== NODE && source !== STREAM).forEach((source) => failures.delete(source));
  showStatus();
  const scoped: Shell = {
    ...shell,
    problem: (source, message) => {
      if (generation === shown && current?.client === client) {
        fail(source, message);
      }
    },
  };
  current.page = page(route(fragment), content, scoped);
  current.page.refresh();
}

function begin(client: Client, canSend: boolean): void {
  sendLink.hidden = !canSend;
  const shell: Shell = {
    canSend,
    client,
    random: deps.random,
    problem: (source, message) => {
      if (current?.client === client) {
        fail(source, message);
      }
    },
    everything: () => {
      if (current?.client === client) {
        everythingSoon();
      }
    },
  };
  const events = new Events({
    client,
    sleep: deps.sleep,
    open: (url) => new EventSource(url),
    hidden: () => document.hidden,
    names: EVENT_NAMES,
    watcher: {
      opened: () => {
        if (current?.client !== client) {
          return;
        }
        stream = LIVE;
        fail(STREAM, null);
        if (current.lagged) {
          current.lagged = false;
          banner.textContent = LAGGED;
        }
        everything();
      },
      event: (event) => {
        if (current?.client !== client) {
          return;
        }
        if (event.kind === "lagged") {
          current.lagged = true;
          banner.textContent = LAGGING;
          return;
        }
        current.page.named(event.path);
      },
      broken: (error) => shell.problem(STREAM, error.message),
      unavailable: (refusal) => {
        if (current?.client === client) {
          stream = refusal === null ? UNAVAILABLE : `${refusal.title}: ${refusal.detail}`;
          showStatus();
        }
      },
    },
  });
  client.onEnd(() => {
    if (current?.client === client) {
      clear();
      say(ENDED);
      ask();
    }
  });
  current = { client, events, shell, page: NOTHING, lagged: false };
  say("Connecting.");
  show(location.hash);
  readNode(shell);
  events.start();
}

/** Shows the form a code is entered in, which a page without a session has. */
function ask(): void {
  const input = el("input");
  input.type = "text";
  input.autocomplete = "off";
  // Some browsers' spell checkers send a field's text to a server.
  input.spellcheck = false;
  const submit = el("button", "Open session");
  submit.type = "submit";
  const form = el("form", el("label", "Code ", input), submit);
  form.addEventListener("submit", (event) => {
    event.preventDefault();
    const entered = input.value;
    input.value = "";
    void take(entered);
  });
  content.replaceChildren(form);
}

/** Opens a session from the code entered. Only the newest take keeps what it opens. */
async function take(entered: string): Promise<void> {
  const code = codeOf(entered);
  if (code === null) {
    say(MALFORMED);
    return;
  }
  const take = ++takes;
  say(OPENING);
  const exchanged = await exchange(deps, sessionStorage, location.origin, code);
  if (take !== takes) {
    return;
  }
  switch (exchanged.kind) {
    case "notLive":
      say(NOT_LIVE);
      break;
    case "opened":
      keep(sessionStorage, exchanged.session.token, exchanged.keyHex, exchanged.session.canSend);
      begin(new Client(deps, sessionStorage, exchanged.session), exchanged.session.canSend);
      break;
    case "unreachable":
      say(UNREACHABLE);
      break;
    case "used":
      say(USED);
      break;
  }
}

async function boot(): Promise<void> {
  window.addEventListener("hashchange", () => show(location.hash));
  document.addEventListener("visibilitychange", () => current?.events.visibility());
  window.addEventListener("focus", everything);
  refresh.addEventListener("click", () => {
    banner.textContent = "";
    everything();
  });
  const session = await kept(sessionStorage, deps.subtle);
  if (session === null) {
    say(NO_SESSION);
    ask();
  } else {
    begin(new Client(deps, sessionStorage, session), session.canSend);
  }
}

void boot();
