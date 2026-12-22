// Spec 01, The web bridge: the page's shell. It takes a link from the fragment, holds the
// session it opens, and shows the node and whether its updates are live.

import { Client, type Deps, keep, kept } from "./api.js";
import { DecodeError, node } from "./decode.js";
import { EVENT_NAMES } from "./event-names.js";
import { Events } from "./events.js";
import { codeOf, exchange } from "./session.js";

const ENDED =
  "This session has ended. If tender web still runs, press Enter there for a new link; " +
  "otherwise run tender web again and open the link it prints.";
const NO_SESSION = "Open a link tender web prints to start a session.";
const NOT_LIVE =
  "This link is not live: links open one session within 60 s of being printed. " +
  "Press Enter in tender web for a new one.";
const MALFORMED = "This link is malformed: open the link tender web prints, whole.";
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
const content = element("content");

let current: { readonly client: Client; readonly events: Events } | null = null;
let takes = 0;

function clear(): void {
  current?.events.stop();
  current?.client.retire();
  current = null;
  nodeLine.textContent = "";
  content.replaceChildren();
}

async function readAll(client: Client): Promise<void> {
  const { answer } = await client.read("/api/node", (problem) => {
    statusLine.textContent = `${problem.title}: ${problem.detail}`;
  });
  if (answer.kind === "broken") {
    statusLine.textContent = answer.error.message;
  } else if (answer.kind === "problem") {
    statusLine.textContent = `${answer.problem.title}: ${answer.problem.detail}`;
  } else if (answer.kind === "ok") {
    try {
      nodeLine.textContent = `Node ${node(answer.body).id}`;
    } catch (error) {
      if (!(error instanceof DecodeError)) {
        throw error;
      }
      statusLine.textContent = error.message;
    }
  }
}

function begin(client: Client): void {
  const events = new Events({
    client,
    sleep: deps.sleep,
    open: (url) => new EventSource(url),
    hidden: () => document.hidden,
    names: EVENT_NAMES,
    watcher: {
      opened: () => {
        statusLine.textContent = "Live.";
        void readAll(client);
      },
      event: (event) => {
        if (event.kind === "changed") {
          void readAll(client);
        }
      },
      broken: (error) => {
        statusLine.textContent = error.message;
      },
      unavailable: (problem) => {
        statusLine.textContent =
          problem === null ? "Live updates unavailable; trying again." : `${problem.title}: ${problem.detail}`;
      },
    },
  });
  client.onEnd(() => {
    if (current?.client === client) {
      clear();
      statusLine.textContent = ENDED;
    }
  });
  current = { client, events };
  statusLine.textContent = "Connecting.";
  void readAll(client);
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
    statusLine.textContent = MALFORMED;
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
      statusLine.textContent = NOT_LIVE;
      break;
    case "opened":
      keep(sessionStorage, exchanged.session.token, exchanged.keyHex);
      begin(new Client(deps, sessionStorage, exchanged.session));
      break;
    case "unreachable":
      statusLine.textContent = UNREACHABLE;
      break;
    case "used":
      statusLine.textContent = USED;
      break;
  }
  return true;
}

async function boot(): Promise<void> {
  window.addEventListener("hashchange", () => void take(location.hash));
  document.addEventListener("visibilitychange", () => current?.events.visibility());
  window.addEventListener("focus", () => {
    if (current !== null) {
      void readAll(current.client);
    }
  });
  if (await take(location.hash)) {
    return;
  }
  const session = await kept(sessionStorage, deps.subtle);
  if (takes !== 0) {
    return;
  }
  if (session === null) {
    statusLine.textContent = NO_SESSION;
  } else {
    begin(new Client(deps, sessionStorage, session));
  }
}

void boot();
