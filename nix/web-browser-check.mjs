#!/usr/bin/env node

import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { createHash, createHmac, randomBytes } from "node:crypto";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { createServer } from "node:http";
import { join, resolve } from "node:path";
import { after, before, describe, test } from "node:test";

const pageDir = process.env.WEB_PAGE_DIR;
const chromium = process.env.CHROMIUM;
if (!pageDir || !chromium) {
  console.error("error: WEB_PAGE_DIR and CHROMIUM must be set (run via `just web-browser-check`)");
  process.exit(2);
}

const readJson = (name) => JSON.parse(readFileSync(join(pageDir, "fixtures", name), "utf8"));
const BALANCES = readJson("balance.json");
const CHANNELS = readJson("channels.json");
const CLOSE_CHANNEL = readJson("close-channel.json");
const ACTIVITY = readJson("activity.json");
const ADDRESS = readJson("address.json");
const ESTIMATE = readJson("estimate.json");
const INVOICES = readJson("invoices.json");
const LNURL_INVOICES = readJson("lnurl-invoices.json");
const MADE = readJson("made.json");
const NODE = readJson("node.json");
const ONCHAIN_PAYMENTS = readJson("onchain-payments.json");
const ONCHAIN_TIERS = readJson("onchain-tiers.json");
const PAYMENTS = readJson("payments.json");
const PREFLIGHT = readJson("preflight.json");

function sign(key, nonceHex, status, body) {
  const nonce = Buffer.from(nonceHex || "", "hex");
  const header = Buffer.alloc(nonce.length + 2);
  nonce.copy(header, 0);
  header.writeUInt16BE(status, nonce.length);
  return createHmac("sha256", key).update(header).update(body).digest("hex");
}

function linkId(origin, code) {
  return createHash("sha256")
    .update("tender-web/id\0")
    .update(`${origin}\0`)
    .update(code)
    .digest("hex");
}

async function readBody(req) {
  const chunks = [];
  for await (const chunk of req) {
    chunks.push(chunk);
  }
  return Buffer.concat(chunks).toString("utf8");
}

function sendSigned(req, res, key, status, value) {
  const body = Buffer.from(JSON.stringify(value));
  res.writeHead(status, {
    "content-type": "application/json",
    "tender-mac": sign(key, req.headers["tender-nonce"], status, body),
  });
  res.end(body);
}

async function startBridge(options = {}) {
  const code = randomBytes(32);
  const token = randomBytes(32).toString("hex");
  const key = randomBytes(32);
  const state = {
    canSend: options.canSend ?? true,
    balance: options.balance ?? BALANCES[0],
    channels: options.channels ?? CHANNELS,
    activity: options.activity ?? ACTIVITY[0],
    invoices: new Map([[INVOICES[1].payment_hash, INVOICES[1]]]),
    payments: new Map([[PAYMENTS[3].payment_hash, PAYMENTS[3]]]),
    onchainPayments: new Map([[ONCHAIN_PAYMENTS[1].id, ONCHAIN_PAYMENTS[1]]]),
  };
  const requests = [];
  const serverErrors = [];
  const validTickets = new Set();
  const activeStreams = new Set();
  const streamOpens = [];
  const streamWaiters = [];
  let balanceCount = 0;
  const balanceWaiters = [];

  const notifyStream = (ticket) => {
    streamOpens.push(ticket);
    while (streamWaiters.length > 0) {
      streamWaiters.shift()(ticket);
    }
  };

  const notifyBalance = () => {
    balanceCount += 1;
    while (balanceWaiters.length > 0) {
      balanceWaiters.shift()(balanceCount);
    }
  };

  let origin = "";

  const server = createServer(async (req, res) => {
    try {
      const url = new URL(req.url || "/", "http://127.0.0.1");
      if (req.method === "POST" && url.pathname === "/session") {
        const raw = await readBody(req);
        const parsed = JSON.parse(raw);
        requests.push({ method: "POST", pathname: url.pathname, body: parsed, nonce: req.headers["tender-nonce"] });
        assert.equal(parsed.id, linkId(origin, code), "POST /session id must match origin-bound linkId");
        assert.match(req.headers["tender-nonce"] ?? "", /^[0-9a-f]{32}$/, "POST /session must send 16-byte hex nonce");
        return sendSigned(req, res, code, 200, {
          can_send: state.canSend,
          token,
          key: key.toString("hex"),
        });
      }

      if (req.method === "GET" && url.pathname === "/api/events") {
        const ticket = url.searchParams.get("ticket") ?? "";
        requests.push({ method: "GET", pathname: url.pathname, ticket });
        if (!validTickets.delete(ticket)) {
          res.writeHead(401);
          return res.end("invalid ticket");
        }
        res.writeHead(200, {
          "content-type": "text/event-stream",
          "cache-control": "no-cache",
          connection: "keep-alive",
        });
        res.write(":\n\n");
        activeStreams.add(res);
        req.on("close", () => activeStreams.delete(res));
        notifyStream(ticket);
        return;
      }

      if (url.pathname.startsWith("/api/")) {
        const auth = req.headers.authorization;
        const nonce = req.headers["tender-nonce"] ?? "";
        if (auth !== `Bearer ${token}` || !/^[0-9a-f]{32}$/.test(nonce)) {
          res.writeHead(401);
          return res.end("unauthorized");
        }
        const raw = req.method === "POST" ? await readBody(req) : "";
        const body = raw === "" ? null : JSON.parse(raw);
        requests.push({ method: req.method, pathname: url.pathname, search: url.search, body });

        if (req.method === "POST" && url.pathname === "/api/events/ticket") {
          const ticket = randomBytes(32).toString("hex");
          validTickets.add(ticket);
          return sendSigned(req, res, key, 200, { ticket });
        }
        if (req.method === "GET" && url.pathname === "/api/node") {
          return sendSigned(req, res, key, 200, NODE);
        }
        if (req.method === "GET" && url.pathname === "/api/balance") {
          sendSigned(req, res, key, 200, state.balance);
          notifyBalance();
          return;
        }
        if (req.method === "GET" && url.pathname === "/api/channels") {
          return sendSigned(req, res, key, 200, state.channels);
        }
        if (req.method === "GET" && url.pathname === "/api/activity") {
          return sendSigned(req, res, key, 200, state.activity);
        }
        if (req.method === "GET" && url.pathname === "/api/address") {
          return sendSigned(req, res, key, 200, ADDRESS);
        }
        if (req.method === "POST" && url.pathname === "/api/invoices") {
          state.invoices.set(MADE.payment_hash, {
            payment_hash: MADE.payment_hash,
            bolt11: MADE.bolt11,
            qr: MADE.qr,
            amount_msat: MADE.amount_msat,
            description: MADE.description,
            expires_at: MADE.expires_at,
            state: MADE.state,
          });
          return sendSigned(req, res, key, 200, MADE);
        }
        if (req.method === "GET" && url.pathname.startsWith("/api/invoices/")) {
          const hash = url.pathname.slice("/api/invoices/".length);
          const found = state.invoices.get(hash);
          if (found) {
            return sendSigned(req, res, key, 200, found);
          }
        }
        if (req.method === "POST" && url.pathname === "/api/lnurl-invoices") {
          return sendSigned(req, res, key, 200, LNURL_INVOICES[0]);
        }
        if (req.method === "POST" && url.pathname === "/api/payments/preflight") {
          return sendSigned(req, res, key, 200, PREFLIGHT[0]);
        }
        if (req.method === "POST" && url.pathname === "/api/payments/estimate-fee") {
          return sendSigned(req, res, key, 200, ESTIMATE[1]);
        }
        if (req.method === "POST" && url.pathname === "/api/payments") {
          const paid = PAYMENTS[3];
          state.payments.set(paid.payment_hash, paid);
          return sendSigned(req, res, key, 200, paid);
        }
        if (req.method === "GET" && url.pathname.startsWith("/api/payments/")) {
          const hash = url.pathname.slice("/api/payments/".length);
          const found = state.payments.get(hash);
          if (found) {
            return sendSigned(req, res, key, 200, found);
          }
        }
        if (req.method === "POST" && url.pathname === "/api/onchain-payments/preflight-tiers") {
          return sendSigned(req, res, key, 200, ONCHAIN_TIERS[0]);
        }
        if (req.method === "POST" && url.pathname === "/api/onchain-payments") {
          const created = {
            ...ONCHAIN_PAYMENTS[1],
            id: body.id,
            address: body.address,
            amount_msat: body.amount_msat ?? ONCHAIN_PAYMENTS[1].amount_msat,
          };
          state.onchainPayments.set(created.id, created);
          return sendSigned(req, res, key, 200, created);
        }
        if (req.method === "GET" && url.pathname.startsWith("/api/onchain-payments/")) {
          const id = url.pathname.slice("/api/onchain-payments/".length);
          const found = state.onchainPayments.get(id);
          if (found) {
            return sendSigned(req, res, key, 200, found);
          }
        }
        const closeMatch = /^\/api\/channels\/([0-9a-f]{64})\/close$/.exec(url.pathname);
        if (req.method === "POST" && closeMatch) {
          const channelId = closeMatch[1];
          const mode = body?.mode;
          const base = mode === "force" ? CLOSE_CHANNEL[1] : CLOSE_CHANNEL[0];
          return sendSigned(req, res, key, 200, { ...base, channel_id: channelId, requested_mode: mode });
        }
      }

      if (url.pathname === "/" || url.pathname === "/index.html") {
        res.writeHead(200, { "content-type": "text/html; charset=utf-8" });
        return res.end(readFileSync(join(pageDir, "index.html"), "utf8"));
      }
      if (url.pathname === "/favicon.ico") {
        res.writeHead(204);
        return res.end();
      }
      if (url.pathname === "/style.css") {
        res.writeHead(200, { "content-type": "text/css; charset=utf-8" });
        return res.end(readFileSync(join(pageDir, "style.css")));
      }
      if (url.pathname.endsWith(".js") && !url.pathname.includes("..")) {
        const file = resolve(pageDir, "build", url.pathname.slice(1));
        if (file.startsWith(resolve(pageDir, "build") + "/")) {
          res.writeHead(200, { "content-type": "application/javascript; charset=utf-8" });
          return res.end(readFileSync(file));
        }
      }
      res.writeHead(404);
      res.end("not found");
    } catch (err) {
      serverErrors.push(err instanceof Error ? err.stack ?? err.message : String(err));
      if (!res.headersSent) {
        res.writeHead(500, { "content-type": "text/plain; charset=utf-8" });
      }
      if (!res.writableEnded) {
        res.end("internal bridge error");
      }
    }
  });

  await new Promise((resolveListen) => server.listen(0, "127.0.0.1", resolveListen));
  const { port } = server.address();
  origin = `http://127.0.0.1:${port}`;

  return {
    origin,
    codeHex: code.toString("hex"),
    state,
    requests,
    serverErrors,
    streamOpens,
    get balanceCount() {
      return balanceCount;
    },
    assertNoErrors() {
      assert.deepEqual(serverErrors, [], `unexpected bridge handler errors:\n${serverErrors.join("\n")}`);
    },
    waitForStreamCount(expected, timeoutMs = 5_000) {
      if (streamOpens.length >= expected) {
        return Promise.resolve();
      }
      return new Promise((resolveWait, rejectWait) => {
        const timer = setTimeout(
          () => rejectWait(new Error(`timed out waiting for ${expected} SSE streams (got ${streamOpens.length})`)),
          timeoutMs,
        );
        const onStream = () => {
          if (streamOpens.length >= expected) {
            clearTimeout(timer);
            resolveWait();
          } else {
            streamWaiters.push(onStream);
          }
        };
        streamWaiters.push(onStream);
      });
    },
    waitForBalanceCount(expected, timeoutMs = 5_000) {
      if (balanceCount >= expected) {
        return Promise.resolve();
      }
      return new Promise((resolveWait, rejectWait) => {
        const timer = setTimeout(
          () => rejectWait(new Error(`timed out waiting for ${expected} GET /api/balance calls (got ${balanceCount})`)),
          timeoutMs,
        );
        const onBalance = () => {
          if (balanceCount >= expected) {
            clearTimeout(timer);
            resolveWait();
          } else {
            balanceWaiters.push(onBalance);
          }
        };
        balanceWaiters.push(onBalance);
      });
    },
    pushEvent(name, data) {
      const payload = `event: ${name}\ndata: ${JSON.stringify(data)}\n\n`;
      for (const stream of activeStreams) {
        stream.write(payload);
      }
    },
    dropStreams() {
      for (const stream of [...activeStreams]) {
        stream.end();
        activeStreams.delete(stream);
      }
    },
    async close() {
      for (const stream of [...activeStreams]) {
        stream.destroy();
      }
      activeStreams.clear();
      await new Promise((resolveClose) => server.close(resolveClose));
    },
  };
}

async function launchBrowser() {
  // Keep SingletonSocket path well under Unix sun_path's 108-byte limit and isolate Chromium's TMPDIR.
  const profileDir = mkdtempSync(join("/tmp", "twb-"));
  const proc = spawn(
    chromium,
    [
      "--headless=new",
      "--disable-gpu",
      "--no-sandbox",
      "--disable-background-networking",
      "--disable-default-apps",
      "--disable-extensions",
      "--disable-sync",
      "--no-first-run",
      "--remote-debugging-port=0",
      `--user-data-dir=${profileDir}`,
      "about:blank",
    ],
    {
      stdio: ["ignore", "ignore", "pipe"],
      detached: true,
      env: { ...process.env, TMPDIR: profileDir },
    },
  );

  const killProcess = (signal) => {
    if (proc.pid === undefined) {
      return;
    }
    try {
      process.kill(-proc.pid, signal);
    } catch {
      try {
        proc.kill(signal);
      } catch {}
    }
  };

  let cleaned = false;
  const cleanupSync = () => {
    if (cleaned) {
      return;
    }
    cleaned = true;
    killProcess("SIGKILL");
    try {
      rmSync(profileDir, { recursive: true, force: true, maxRetries: 10, retryDelay: 50 });
    } catch {}
  };
  const onSignal = (signal) => {
    cleanupSync();
    process.exit(signal === "SIGINT" ? 130 : 143);
  };
  process.on("exit", cleanupSync);
  process.on("SIGINT", onSignal);
  process.on("SIGTERM", onSignal);

  let ws;
  try {
    const wsUrl = await new Promise((resolveUrl, rejectUrl) => {
      let stderr = "";
      let settled = false;
      const finish = (fn, value) => {
        if (settled) {
          return;
        }
        settled = true;
        clearTimeout(timer);
        fn(value);
      };
      const timer = setTimeout(
        () => finish(rejectUrl, new Error(`chromium timed out starting DevTools:\n${stderr}`)),
        15_000,
      );
      proc.once("error", (err) => {
        finish(rejectUrl, new Error(`failed to spawn chromium (${chromium}): ${err.message}`));
      });
      proc.stderr.setEncoding("utf8");
      proc.stderr.on("data", (chunk) => {
        stderr += chunk;
        const match = /DevTools listening on (ws:\/\/\S+)/.exec(stderr);
        if (match) {
          finish(resolveUrl, match[1]);
        }
      });
      proc.once("exit", (code, signal) => {
        finish(
          rejectUrl,
          new Error(`chromium exited before DevTools started (code=${code}, signal=${signal}):\n${stderr}`),
        );
      });
    });

    ws = new WebSocket(wsUrl);
    await new Promise((resolveOpen, rejectOpen) => {
      let settled = false;
      const finish = (fn, value) => {
        if (settled) {
          return;
        }
        settled = true;
        clearTimeout(timer);
        fn(value);
      };
      const timer = setTimeout(() => finish(rejectOpen, new Error("CDP WebSocket open timed out")), 10_000);
      ws.addEventListener("open", () => finish(resolveOpen), { once: true });
      ws.addEventListener(
        "error",
        (event) => finish(rejectOpen, new Error(`CDP WebSocket error: ${event.message ?? "failed"}`)),
        { once: true },
      );
    });
  } catch (err) {
    process.off("SIGINT", onSignal);
    process.off("SIGTERM", onSignal);
    process.off("exit", cleanupSync);
    try {
      ws?.close();
    } catch {}
    cleanupSync();
    throw err;
  }

  let nextId = 0;
  const pending = new Map();
  const listeners = new Set();

  const rejectAllPending = (reason) => {
    for (const [id, entry] of pending) {
      clearTimeout(entry.timer);
      pending.delete(id);
      entry.reject(new Error(`CDP ${entry.method} failed: ${reason}`));
    }
  };

  ws.addEventListener("close", (event) => {
    rejectAllPending(`WebSocket closed (code=${event.code})`);
  });
  ws.addEventListener("error", (event) => {
    rejectAllPending(`WebSocket error: ${event.message ?? "failed"}`);
  });

  ws.addEventListener("message", (event) => {
    const msg = JSON.parse(String(event.data));
    if (msg.id !== undefined) {
      const entry = pending.get(msg.id);
      if (entry) {
        clearTimeout(entry.timer);
        pending.delete(msg.id);
        if (msg.error) {
          entry.reject(new Error(`CDP ${entry.method} failed: ${msg.error.message}`));
        } else {
          entry.resolve(msg.result);
        }
      }
      return;
    }
    for (const listener of listeners) {
      listener(msg);
    }
  });

  function send(method, params = {}, sessionId, timeoutMs = 10_000) {
    if (ws.readyState !== WebSocket.OPEN) {
      return Promise.reject(new Error(`CDP ${method} failed: WebSocket is not open`));
    }
    const id = ++nextId;
    const payload = sessionId ? { id, method, params, sessionId } : { id, method, params };
    return new Promise((resolveCall, rejectCall) => {
      const timer = setTimeout(() => {
        pending.delete(id);
        rejectCall(new Error(`CDP ${method} timed out after ${timeoutMs}ms`));
      }, timeoutMs);
      pending.set(id, { resolve: resolveCall, reject: rejectCall, method, timer });
      try {
        ws.send(JSON.stringify(payload));
      } catch (err) {
        clearTimeout(timer);
        pending.delete(id);
        rejectCall(err);
      }
    });
  }

  async function newPage() {
    const { browserContextId } = await send("Target.createBrowserContext", { disposeOnDetach: true });
    const { targetId } = await send("Target.createTarget", { url: "about:blank", browserContextId });
    const { sessionId } = await send("Target.attachToTarget", { targetId, flatten: true });

    const errors = [];
    const loadWaiters = [];
    const onMessage = (msg) => {
      if (msg.sessionId !== sessionId) {
        return;
      }
      if (msg.method === "Page.loadEventFired") {
        while (loadWaiters.length > 0) {
          loadWaiters.shift()();
        }
      } else if (msg.method === "Runtime.exceptionThrown") {
        const details = msg.params.exceptionDetails;
        const text = details.exception?.description ?? details.text ?? "uncaught exception";
        errors.push(`pageerror: ${text}`);
      } else if (msg.method === "Runtime.consoleAPICalled" && msg.params.type === "error") {
        const text = (msg.params.args ?? []).map((arg) => arg.description ?? arg.value ?? "").join(" ");
        errors.push(`console.error: ${text}`);
      } else if (msg.method === "Log.entryAdded" && msg.params.entry?.level === "error") {
        errors.push(`log.error (${msg.params.entry.source}): ${msg.params.entry.text}`);
      }
    };
    listeners.add(onMessage);

    await send("Page.enable", {}, sessionId);
    await send("Runtime.enable", {}, sessionId);
    await send("Log.enable", {}, sessionId);

    const evaluate = async (expression) => {
      const result = await send(
        "Runtime.evaluate",
        { expression, awaitPromise: true, returnByValue: true },
        sessionId,
      );
      if (result.exceptionDetails) {
        const detail = result.exceptionDetails.exception?.description ?? result.exceptionDetails.text;
        throw new Error(`evaluate failed: ${detail}`);
      }
      return result.result?.value;
    };

    const waitFor = async (expression, description, timeoutMs = 5_000) => {
      const deadline = Date.now() + timeoutMs;
      for (;;) {
        const value = await evaluate(expression);
        if (value) {
          return value;
        }
        if (Date.now() >= deadline) {
          const snapshot = await evaluate(
            `({ hash: location.hash, status: document.getElementById("status")?.textContent, content: document.getElementById("content")?.textContent?.slice(0, 300) })`,
          );
          throw new Error(`timed out waiting for ${description}: ${JSON.stringify(snapshot)}`);
        }
        await new Promise((r) => setTimeout(r, 25));
      }
    };

    return {
      errors,
      async goto(url, timeoutMs = 10_000) {
        let onLoad;
        let timer;
        const loaded = new Promise((resolveLoad, rejectLoad) => {
          onLoad = () => {
            clearTimeout(timer);
            resolveLoad();
          };
          timer = setTimeout(() => {
            const idx = loadWaiters.indexOf(onLoad);
            if (idx !== -1) {
              loadWaiters.splice(idx, 1);
            }
            rejectLoad(new Error(`timed out waiting for Page.loadEventFired on ${url} after ${timeoutMs}ms`));
          }, timeoutMs);
          loadWaiters.push(onLoad);
        });
        try {
          await send("Page.navigate", { url }, sessionId, timeoutMs);
          await loaded;
        } catch (err) {
          clearTimeout(timer);
          const idx = loadWaiters.indexOf(onLoad);
          if (idx !== -1) {
            loadWaiters.splice(idx, 1);
          }
          throw err;
        }
      },
      evaluate,
      waitFor,
      assertNoErrors() {
        assert.deepEqual(errors, [], `unexpected browser errors:\n${errors.join("\n")}`);
      },
      async close() {
        listeners.delete(onMessage);
        try {
          await send("Target.closeTarget", { targetId });
        } catch {}
        try {
          await send("Target.disposeBrowserContext", { browserContextId });
        } catch {}
      },
    };
  }

  const waitForExit = (timeoutMs) => {
    if (proc.exitCode !== null || proc.signalCode !== null) {
      return Promise.resolve(true);
    }
    return new Promise((resolveExit) => {
      let timer;
      const onExit = () => {
        clearTimeout(timer);
        resolveExit(true);
      };
      timer = setTimeout(() => {
        proc.off("exit", onExit);
        resolveExit(false);
      }, timeoutMs);
      proc.once("exit", onExit);
    });
  };

  async function close() {
    process.off("SIGINT", onSignal);
    process.off("SIGTERM", onSignal);
    if (ws.readyState === WebSocket.OPEN) {
      try {
        await send("Browser.close", {}, undefined, 2_000);
        await waitForExit(2_000);
      } catch {}
    }
    try {
      ws.close();
    } catch {}
    if (proc.exitCode === null && proc.signalCode === null) {
      killProcess("SIGTERM");
      await waitForExit(2_000);
    }
    cleanupSync();
    process.off("exit", cleanupSync);
  }

  return { newPage, close };
}

async function openSession(page, bridge, hash = "") {
  await page.goto(`${bridge.origin}/${hash}`);
  await page.waitFor(
    `document.querySelector('#content form input[type="text"]') !== null`,
    "pairing code form",
  );
  await page.evaluate(`(() => {
    const form = document.querySelector("#content form");
    const input = form.querySelector("input");
    input.value = ${JSON.stringify(bridge.codeHex)};
    form.requestSubmit();
  })()`);
  await page.waitFor(
    `document.getElementById("status")?.textContent === "Live." && document.getElementById("node")?.textContent.startsWith("Node ")`,
    "live session status and node header",
  );
}

describe("web page DOM and event wiring", () => {
  let browser;

  before(async () => {
    browser = await launchBrowser();
  });

  after(async () => {
    if (browser) {
      await browser.close();
    }
  });

  test("session open and --allow-send gating in read-only and send-enabled modes", { timeout: 20_000 }, async () => {
    let roBridge;
    let roPage;
    try {
      roBridge = await startBridge({ canSend: false });
      roPage = await browser.newPage();
      await roPage.goto(`${roBridge.origin}/`);
      await roPage.waitFor(
        `document.getElementById("status")?.textContent === "Enter a code tender web prints to start a session."`,
        "initial no-session status",
      );
      const beforeOpen = await roPage.evaluate(`({
        sendHidden: document.getElementById("send").hidden,
        buttonText: document.querySelector("#content form button")?.textContent,
      })`);
      assert.equal(beforeOpen.sendHidden, true);
      assert.equal(beforeOpen.buttonText, "Open session");

      await roPage.evaluate(`(() => {
        const form = document.querySelector("#content form");
        form.querySelector("input").value = ${JSON.stringify(roBridge.codeHex)};
        form.requestSubmit();
      })()`);
      await roPage.waitFor(`document.getElementById("status")?.textContent === "Live."`, "read-only live status");

      assert.equal(roBridge.requests.filter((r) => r.pathname === "/session").length, 1);
      const roNav = await roPage.evaluate(`({
        sendHidden: document.getElementById("send").hidden,
        node: document.getElementById("node").textContent,
      })`);
      assert.equal(roNav.sendHidden, true);
      assert.equal(roNav.node, `Node ${NODE.id}`);

      await roPage.evaluate(`location.hash = "#/send"`);
      await roPage.waitFor(
        `document.querySelector("#content p")?.textContent?.includes("Sending is disabled")`,
        "read-only send disabled notice",
      );
      const roSend = await roPage.evaluate(`({
        text: document.getElementById("content").textContent,
        forms: document.querySelectorAll("#content form").length,
      })`);
      assert.match(roSend.text, /tender web --allow-send/);
      assert.equal(roSend.forms, 0);
      roPage.assertNoErrors();
      roBridge.assertNoErrors();
    } finally {
      await roPage?.close();
      await roBridge?.close();
    }

    let rwBridge;
    let rwPage;
    try {
      rwBridge = await startBridge({ canSend: true });
      rwPage = await browser.newPage();
      await openSession(rwPage, rwBridge);
      const sendHidden = await rwPage.evaluate(`document.getElementById("send").hidden`);
      assert.equal(sendHidden, false);

      await rwPage.evaluate(`location.hash = "#/send"`);
      await rwPage.waitFor(
        `document.querySelector("#content .modes button")?.textContent === "Lightning"`,
        "send-enabled mode switch",
      );
      const rwForms = await rwPage.evaluate(`document.querySelectorAll("#content form").length`);
      assert.equal(rwForms, 1);
      rwPage.assertNoErrors();
      rwBridge.assertNoErrors();
    } finally {
      await rwPage?.close();
      await rwBridge?.close();
    }
  });

  test("hash routing across balance, activity detail, receive, send, and channels views", { timeout: 20_000 }, async () => {
    let bridge;
    let page;
    try {
      bridge = await startBridge({ canSend: true, balance: BALANCES[0] });
      page = await browser.newPage();
      await openSession(page, bridge);

      await page.waitFor(`document.querySelector("#content h2")?.textContent === "Balance"`, "default balance view");
      const balanceView = await page.evaluate(`({
        alertText: document.querySelector('#content .notice.alert[role="alert"]')?.textContent ?? "",
        depositHref: document.querySelector('#content .notice.alert a')?.getAttribute("href"),
        body: document.getElementById("content").textContent,
      })`);
      assert.match(balanceView.alertText, /coins/i);
      assert.equal(balanceView.depositHref, "#/address");
      assert.match(balanceView.body, /spendable/);

      await page.evaluate(`location.hash = "#/activity"`);
      await page.waitFor(`document.querySelectorAll("#content ul.activity > li").length > 0`, "activity list");
      await page.evaluate(`(() => {
        const link = document.querySelector('#content ul.activity a[href^="#/invoices/"]');
        if (!link) throw new Error("missing invoice link in activity");
        link.closest("details").open = true;
        link.click();
      })()`);
      await page.waitFor(
        `location.hash === "#/invoices/${INVOICES[1].payment_hash}" && document.querySelector("#content h2")?.textContent === "Invoice"`,
        "activity invoice detail route",
      );
      const invoiceDetail = await page.evaluate(`({
        bolt11: document.querySelector("#content code.copy")?.textContent,
        qr: document.querySelector("#content svg.qr")?.getAttribute("aria-label"),
      })`);
      assert.equal(invoiceDetail.bolt11, INVOICES[1].bolt11);
      assert.equal(invoiceDetail.qr, "The invoice as a QR code");

      await page.evaluate(`location.hash = "#/receive"`);
      await page.waitFor(`document.querySelector("#content h2")?.textContent === "Receive"`, "receive route");
      assert.equal(await page.evaluate(`document.querySelector('#content input[name="amount"]') !== null`), true);

      await page.evaluate(`location.hash = "#/send"`);
      await page.waitFor(`document.querySelector("#content h2")?.textContent === "Send"`, "send route");
      assert.equal(await page.evaluate(`document.querySelectorAll("#content .modes button").length`), 2);

      await page.evaluate(`location.hash = "#/channels"`);
      await page.waitFor(
        `document.querySelector("#content h2")?.textContent === "Channels" && document.querySelectorAll("#content section.channel").length === ${CHANNELS.channels.length}`,
        "channels route",
      );
      const channelsView = await page.evaluate(`({
        bannerRole: document.querySelector("#content .notice.alert")?.getAttribute("role"),
        bannerLink: document.querySelector("#content .notice.alert a")?.getAttribute("href"),
        headings: [...document.querySelectorAll("#content h2")].map((h) => h.textContent),
      })`);
      assert.equal(channelsView.bannerRole, "alert");
      assert.equal(channelsView.bannerLink, "#/address");
      assert.deepEqual(channelsView.headings, ["Channels", "Splices"]);

      page.assertNoErrors();
      bridge.assertNoErrors();
    } finally {
      await page?.close();
      await bridge?.close();
    }
  });

  test("EventSource SSE delivery refreshes DOM and reconnects with a fresh ticket after server drop", { timeout: 20_000 }, async () => {
    let bridge;
    let page;
    try {
      bridge = await startBridge({ canSend: true, balance: BALANCES[0] });
      page = await browser.newPage();
      await openSession(page, bridge, "#/balance");
      await bridge.waitForStreamCount(1);
      await bridge.waitForBalanceCount(2);
      assert.equal(bridge.balanceCount, 2, "expected initial load and stream-open reread before first SSE event");
      await page.waitFor(
        `document.getElementById("content").textContent.includes("44783 sat pending")`,
        "initial balance rendered",
      );

      const firstTicket = bridge.streamOpens[0];
      bridge.state.balance = BALANCES[1];
      bridge.pushEvent("onchain_received", { path: "/balance" });

      await page.waitFor(
        `document.getElementById("content").textContent.includes("0 sat spendable, 0 sat pending.")`,
        "balance updated after SSE event",
      );
      assert.equal(bridge.balanceCount, 3, "first SSE event must trigger a GET /api/balance refresh");

      bridge.dropStreams();
      await bridge.waitForStreamCount(2);
      await page.waitFor(`document.getElementById("status")?.textContent === "Live."`, "reconnected live status");
      await bridge.waitForBalanceCount(4);
      assert.equal(bridge.balanceCount, 4, "expected post-reconnect reread before second SSE event");

      const secondTicket = bridge.streamOpens[1];
      assert.notEqual(secondTicket, firstTicket, "reconnect must request a fresh single-use ticket");
      assert.ok(
        bridge.requests.filter((r) => r.method === "POST" && r.pathname === "/api/events/ticket").length >= 2,
        "reconnect must POST /api/events/ticket again",
      );

      bridge.state.balance = BALANCES[2];
      bridge.pushEvent("onchain_received", { path: "/balance" });
      await page.waitFor(
        `document.querySelector('#content .notice[role="status"]') !== null`,
        "DOM updated after SSE event on reconnected stream",
      );
      assert.equal(bridge.balanceCount, 5, "second SSE event must trigger a GET /api/balance refresh");

      page.assertNoErrors();
      bridge.assertNoErrors();
    } finally {
      await page?.close();
      await bridge?.close();
    }
  });

  test("receive form submits signed POST /api/invoices and renders BOLT 11, QR, and copyable text", { timeout: 20_000 }, async () => {
    let bridge;
    let page;
    try {
      bridge = await startBridge({ canSend: true });
      page = await browser.newPage();
      await openSession(page, bridge, "#/receive");
      await page.waitFor(`document.querySelector('#content input[name="amount"]') !== null`, "receive form");

      await page.evaluate(`(() => {
        const form = document.querySelector("#content form");
        form.querySelector('input[name="amount"]').value = "1000";
        form.querySelector('input[name="description"]').value = "coffee";
        form.querySelector('input[name="expiry"]').value = "3600";
        form.requestSubmit();
      })()`);

      await page.waitFor(`document.querySelector("#content code.copy")?.textContent === ${JSON.stringify(MADE.bolt11)}`, "rendered invoice");
      const post = bridge.requests.find((r) => r.method === "POST" && r.pathname === "/api/invoices");
      assert.deepEqual(post?.body, {
        amount_msat: "1000000",
        description: "coffee",
        expiry_secs: 3600,
      });

      const rendered = await page.evaluate(`({
        bolt11: document.querySelector("#content code.copy")?.textContent,
        qrLabel: document.querySelector("#content svg.qr")?.getAttribute("aria-label"),
        qrRects: document.querySelectorAll("#content svg.qr rect").length,
        sectionText: document.querySelector("#content section")?.textContent ?? "",
      })`);
      assert.equal(rendered.bolt11, MADE.bolt11);
      assert.equal(rendered.qrLabel, "The invoice as a QR code");
      assert.ok(rendered.qrRects > 10, "QR SVG should render module bars");
      assert.match(rendered.sectionText, /For 1000 sat\./);
      assert.match(rendered.sectionText, /coffee/);
      assert.match(rendered.sectionText, /LSP may withhold up to 10 sat/);

      page.assertNoErrors();
      bridge.assertNoErrors();
    } finally {
      await page?.close();
      await bridge?.close();
    }
  });

  test("send form wires LNURL-pay Send-All flow and on-chain tier selection flow", { timeout: 20_000 }, async () => {
    let bridge;
    let page;
    try {
      bridge = await startBridge({ canSend: true });
      page = await browser.newPage();
      await openSession(page, bridge, "#/send");
      await page.waitFor(`document.querySelector('#content input[name="invoice"]') !== null`, "lightning send form");

      await page.evaluate(`(() => {
        const form = document.querySelector("#content form");
        form.querySelector('input[name="invoice"]').value = "alice@example.com";
        form.querySelector('input[name="max-fee"]').value = "200";
        form.requestSubmit();
      })()`);
      await page.waitFor(
        `document.querySelector('#content input[name="lnurl-amount"]') !== null`,
        "lnurl amount step",
      );

      const amountDisabledAfterToggle = await page.evaluate(`(() => {
        const form = document.querySelector("#content form");
        const checkbox = form.querySelector('input[type="checkbox"]');
        checkbox.click();
        return form.querySelector('input[name="lnurl-amount"]').disabled;
      })()`);
      assert.equal(amountDisabledAfterToggle, true);

      await page.evaluate(`document.querySelector("#content form").requestSubmit()`);
      await page.waitFor(
        `[...document.querySelectorAll("#content button")].some((b) => b.textContent === "Pay" && !b.disabled)`,
        "lnurl confirm step",
      );

      const lnurlPost = bridge.requests.find((r) => r.method === "POST" && r.pathname === "/api/lnurl-invoices");
      assert.deepEqual(lnurlPost?.body, {
        target: "alice@example.com",
        all: true,
        max_routing_fee_msat: "200000",
      });
      const preflightPost = bridge.requests.find((r) => r.method === "POST" && r.pathname === "/api/payments/preflight");
      assert.deepEqual(preflightPost?.body, {
        bolt11: LNURL_INVOICES[0].invoice,
        max_routing_fee_msat: LNURL_INVOICES[0].max_routing_fee_msat,
      });

      const fetchedInvoice = await page.evaluate(`document.querySelector("#content details code.copy")?.textContent`);
      assert.equal(fetchedInvoice, LNURL_INVOICES[0].invoice);

      await page.evaluate(`[...document.querySelectorAll("#content button")].find((b) => b.textContent === "Pay").click()`);
      await page.waitFor(
        `location.hash === "#/payments/${PAYMENTS[3].payment_hash}" && document.querySelector("#content h2")?.textContent === "Payment"`,
        "navigated to payment detail",
      );
      const payPost = bridge.requests.find((r) => r.method === "POST" && r.pathname === "/api/payments");
      assert.deepEqual(payPost?.body, {
        bolt11: LNURL_INVOICES[0].invoice,
        max_routing_fee_msat: LNURL_INVOICES[0].max_routing_fee_msat,
      });

      await page.evaluate(`location.hash = "#/send"`);
      await page.waitFor(`document.querySelectorAll("#content .modes button").length === 2`, "send mode switch");
      await page.evaluate(`[...document.querySelectorAll("#content .modes button")].find((b) => b.textContent === "On-chain").click()`);
      await page.waitFor(`document.querySelector('#content input[name="address"]') !== null`, "onchain send form");

      await page.evaluate(`(() => {
        const form = document.querySelector("#content form");
        form.querySelector('input[name="address"]').value = "bcrt1qfixtureaddress";
        form.querySelector('input[name="amount"]').value = "50000";
        form.requestSubmit();
      })()`);
      await page.waitFor(`document.querySelectorAll("#content .speeds button").length === 3`, "onchain fee tier cards");

      const tierPost = bridge.requests.find(
        (r) => r.method === "POST" && r.pathname === "/api/onchain-payments/preflight-tiers",
      );
      assert.deepEqual(tierPost?.body, {
        address: "bcrt1qfixtureaddress",
        amount_msat: "50000000",
      });

      const defaultPressed = await page.evaluate(
        `[...document.querySelectorAll("#content .speeds button")].find((b) => b.getAttribute("aria-pressed") === "true")?.textContent`,
      );
      assert.match(defaultPressed ?? "", /^Medium/);

      await page.evaluate(
        `[...document.querySelectorAll("#content .speeds button")].find((b) => b.textContent.startsWith("High")).click()`,
      );
      const selectedPressed = await page.evaluate(
        `[...document.querySelectorAll("#content .speeds button")].find((b) => b.getAttribute("aria-pressed") === "true")?.textContent`,
      );
      assert.match(selectedPressed ?? "", /^High/);

      await page.evaluate(
        `[...document.querySelectorAll("#content button")].find((b) => b.textContent === "Send" && !b.hidden).click()`,
      );
      await page.waitFor(
        `location.hash.startsWith("#/onchain-payments/") && document.querySelector("#content h2")?.textContent === "On-chain payment"`,
        "navigated to onchain payment detail",
      );

      const sendPost = bridge.requests.find((r) => r.method === "POST" && r.pathname === "/api/onchain-payments");
      assert.equal(sendPost?.body.address, "bcrt1qfixtureaddress");
      assert.equal(sendPost?.body.amount_msat, "50000000");
      assert.equal(sendPost?.body.fee_priority, "high");
      assert.match(sendPost?.body.id ?? "", /^[0-9a-f]{64}$/);

      page.assertNoErrors();
      bridge.assertNoErrors();
    } finally {
      await page?.close();
      await bridge?.close();
    }
  });

  test("channels close controls wire cooperative cancel, cooperative confirm, and force-close disclosure", { timeout: 20_000 }, async () => {
    const usable = CHANNELS.channels[3];
    let bridge;
    let page;
    try {
      bridge = await startBridge({ canSend: true, balance: BALANCES[1], channels: { channels: [usable] } });
      page = await browser.newPage();
      await openSession(page, bridge, "#/channels");
      await page.waitFor(`document.querySelector("#content details.close") !== null`, "channel close disclosure");

      await page.evaluate(`(() => {
        const close = document.querySelector("#content details.close");
        close.open = true;
        [...close.querySelectorAll("button")].find((b) => b.textContent === "Close cooperatively").click();
      })()`);
      const afterAsk = await page.evaluate(`(() => {
        const close = document.querySelector("#content details.close");
        const start = [...close.querySelectorAll("button")].find((b) => b.textContent === "Close cooperatively");
        const confirm = [...close.querySelectorAll("button")].find((b) => b.textContent === "Confirm cooperative close");
        return { startHidden: start.hidden, confirmHidden: confirm.closest("div").hidden };
      })()`);
      assert.equal(afterAsk.startHidden, true);
      assert.equal(afterAsk.confirmHidden, false);

      await page.evaluate(`(() => {
        const close = document.querySelector("#content details.close");
        const confirm = [...close.querySelectorAll("button")].find((b) => b.textContent === "Confirm cooperative close");
        const cancel = [...confirm.closest("div").querySelectorAll("button")].find((b) => b.textContent === "Cancel");
        cancel.click();
      })()`);
      const afterCancel = await page.evaluate(`(() => {
        const close = document.querySelector("#content details.close");
        const start = [...close.querySelectorAll("button")].find((b) => b.textContent === "Close cooperatively");
        const confirm = [...close.querySelectorAll("button")].find((b) => b.textContent === "Confirm cooperative close");
        return { startHidden: start.hidden, confirmHidden: confirm.closest("div").hidden };
      })()`);
      assert.equal(afterCancel.startHidden, false);
      assert.equal(afterCancel.confirmHidden, true);
      assert.equal(
        bridge.requests.filter((r) => r.pathname.endsWith("/close")).length,
        0,
        "cancel must not post a close request",
      );

      await page.evaluate(`(() => {
        const close = document.querySelector("#content details.close");
        [...close.querySelectorAll("button")].find((b) => b.textContent === "Close cooperatively").click();
        [...close.querySelectorAll("button")].find((b) => b.textContent === "Confirm cooperative close").click();
      })()`);
      await page.waitFor(
        `document.querySelector("#content .close-status")?.textContent?.toLowerCase().includes("closing")`,
        "cooperative close status",
      );

      const closeRequestsAfterCoop = bridge.requests.filter((r) => r.method === "POST" && r.pathname.endsWith("/close"));
      assert.equal(closeRequestsAfterCoop.length, 1);
      assert.equal(closeRequestsAfterCoop[0].pathname, `/api/channels/${usable.channel_id}/close`);
      assert.deepEqual(closeRequestsAfterCoop[0].body, { mode: "cooperative" });

      const forceState = await page.evaluate(`(() => {
        const emergency = document.querySelector("#content details.close details");
        emergency.open = true;
        const checkbox = emergency.querySelector('input[type="checkbox"]');
        const forceBtn = [...emergency.querySelectorAll("button")].find((b) => b.textContent === "Force-close channel");
        const beforeCheck = forceBtn.disabled;
        checkbox.click();
        const afterCheck = forceBtn.disabled;
        forceBtn.click();
        return { beforeCheck, afterCheck };
      })()`);
      assert.equal(forceState.beforeCheck, true);
      assert.equal(forceState.afterCheck, false);

      await page.waitFor(
        `document.querySelector("#content .close-status")?.textContent?.toLowerCase().includes("force")`,
        "force-close status",
      );
      const closeRequestsAfterForce = bridge.requests.filter((r) => r.method === "POST" && r.pathname.endsWith("/close"));
      assert.equal(closeRequestsAfterForce.length, 2);
      assert.equal(closeRequestsAfterForce[1].pathname, `/api/channels/${usable.channel_id}/close`);
      assert.deepEqual(closeRequestsAfterForce[1].body, { mode: "force" });

      page.assertNoErrors();
      bridge.assertNoErrors();
    } finally {
      await page?.close();
      await bridge?.close();
    }
  });
});
