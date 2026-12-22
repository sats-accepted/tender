// Spec 01, The web bridge: the page's shell. It takes a link from the fragment, holds the
// session it opens, routes to a page, and reads again on events, focus and Refresh.

import { type Entry, noted } from "./activity.js";
import { Client, type Deps, keep, kept } from "./api.js";
import { EVENT_NAMES } from "./event-names.js";
import { Events } from "./events.js";
import { type Page, type Shell, node, page } from "./pages.js";
import { route } from "./routes.js";
import { codeOf, exchange } from "./session.js";

const ENDED =
  "This session has ended. If tender web still runs, press Enter there for a new link; " +
  "otherwise run tender web again and open the link it prints.";
const LAGGED = "Some updates were missed, so the page read everything again.";
const LAGGING = "Some updates were missed; reading everything again.";
const LIVE = "Live.";
const MALFORMED = "This link is malformed: open the link tender web prints, whole.";
const NO_SESSION = "Open a link tender web prints to start a session.";
const NOT_LIVE =
  "This link is not live: links open one session within 60 s of being printed. " +
  "Press Enter in tender web for a new one.";
const UNAVAILABLE = "Live updates unavailable; trying again.";
const UNREACHABLE = "tender web does not answer. Run it, and open the link it prints.";
const USED = "This link was already used, and the session it opened is now closed. Press Enter in tender web for a new link.";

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
const content = element("content");

interface Current {
  readonly client: Client;
  readonly events: Events;
  /** The shell of the session's own read, the node's; each page gets a shell of its own. */
  readonly shell: Shell;
  page: Page;
  entries: readonly Entry[];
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

function begin(client: Client): void {
  const shell: Shell = {
    client,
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
    activity: () => (current?.client === client ? current.entries : []),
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
        current.entries = noted(current.entries, event.path, event.name);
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
    }
  });
  current = { client, events, shell, page: NOTHING, entries: [], lagged: false };
  say("Connecting.");
  show(location.hash);
  readNode(shell);
  events.start();
}

/**
 * Opens a session from a `#code=` fragment, which replaces any session the tab holds. A
 * fragment that is no code changes no session. Only the newest take keeps what it opens.
 */
async function take(fragment: string): Promise<boolean> {
  if (!fragment.startsWith("#code=")) {
    return false;
  }
  history.replaceState(null, "", location.pathname + location.search);
  const code = codeOf(fragment);
  if (code === null) {
    say(MALFORMED);
    return true;
  }
  const take = ++takes;
  clear();
  const exchanged = await exchange(deps, sessionStorage, code);
  if (take !== takes) {
    return true;
  }
  switch (exchanged.kind) {
    case "notLive":
      say(NOT_LIVE);
      break;
    case "opened":
      keep(sessionStorage, exchanged.session.token, exchanged.keyHex);
      begin(new Client(deps, sessionStorage, exchanged.session));
      break;
    case "unreachable":
      say(UNREACHABLE);
      break;
    case "used":
      say(USED);
      break;
  }
  return true;
}

async function boot(): Promise<void> {
  window.addEventListener("hashchange", () => {
    if (location.hash.startsWith("#code=")) {
      void take(location.hash);
    } else {
      show(location.hash);
    }
  });
  document.addEventListener("visibilitychange", () => current?.events.visibility());
  window.addEventListener("focus", everything);
  refresh.addEventListener("click", () => {
    banner.textContent = "";
    everything();
  });
  if (await take(location.hash)) {
    return;
  }
  const session = await kept(sessionStorage, deps.subtle);
  if (takes !== 0) {
    return;
  }
  if (session === null) {
    say(NO_SESSION);
  } else {
    begin(new Client(deps, sessionStorage, session));
  }
}

void boot();
