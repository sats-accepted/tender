#!/usr/bin/env node

import { execFile } from "node:child_process";
import { createHmac, randomBytes } from "node:crypto";
import { mkdirSync, readFileSync, rmSync, statSync } from "node:fs";
import { createServer } from "node:http";
import { join, resolve } from "node:path";
import { promisify } from "node:util";

const execFileAsync = promisify(execFile);

const [pageDir, outDir, chromium] = process.argv.slice(2);
if (!pageDir || !outDir || !chromium) {
  console.error("usage: web-shots.mjs <built-page-dir> <out-dir> <chromium>");
  process.exit(2);
}

const CODE = randomBytes(32);
const TOKEN = randomBytes(32).toString("hex");
const KEY = randomBytes(32);
const TICKET = randomBytes(32).toString("hex");

const readJson = (name) => JSON.parse(readFileSync(join(pageDir, "fixtures", name), "utf8"));
const FIXTURES = {
  "/api/node": readJson("node.json"),
  "/api/balance": readJson("balance.json")[0],
  "/api/channels": readJson("channels.json"),
  "/api/activity": readJson("activity.json")[0],
  "/api/address": readJson("address.json"),
};

const AUTO_OPEN = `<script type="module">
const form = document.querySelector("#content form");
if (form) {
  const input = form.querySelector("input");
  if (input) { input.value = "${CODE.toString("hex")}"; form.requestSubmit(); }
}
</script>`;

function sign(key, nonceHex, status, body) {
  const nonce = Buffer.from(nonceHex || "", "hex");
  const header = Buffer.alloc(nonce.length + 2);
  nonce.copy(header, 0);
  header.writeUInt16BE(status, nonce.length);
  return createHmac("sha256", key).update(header).update(body).digest("hex");
}

function sendSigned(req, res, key, status, value) {
  const body = Buffer.from(JSON.stringify(value));
  res.writeHead(status, {
    "content-type": "application/json",
    "tender-mac": sign(key, req.headers["tender-nonce"], status, body),
  });
  res.end(body);
}

const server = createServer((req, res) => {
  const url = new URL(req.url || "/", "http://127.0.0.1");
  if (req.method === "POST" && url.pathname === "/session") {
    return sendSigned(req, res, CODE, 200, {
      can_send: true,
      token: TOKEN,
      key: KEY.toString("hex"),
    });
  }
  if (req.method === "POST" && url.pathname === "/api/events/ticket") {
    return sendSigned(req, res, KEY, 200, { ticket: TICKET });
  }
  if (req.method === "GET" && url.pathname === "/api/events") {
    res.writeHead(200, { "content-type": "text/event-stream", "cache-control": "no-cache" });
    return res.end(":\n\n");
  }
  if (req.method === "GET" && Object.hasOwn(FIXTURES, url.pathname)) {
    return sendSigned(req, res, KEY, 200, FIXTURES[url.pathname]);
  }
  if (url.pathname === "/" || url.pathname === "/index.html") {
    let html = readFileSync(join(pageDir, "index.html"), "utf8");
    if (url.searchParams.get("open") === "1") {
      html = html.replace("</body>", `${AUTO_OPEN}</body>`);
    }
    res.writeHead(200, { "content-type": "text/html; charset=utf-8" });
    return res.end(html);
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
});

const STATES = [
  ["session", "/?open=0"],
  ["balance", "/?open=1#/balance"],
  ["receive", "/?open=1#/receive"],
  ["send", "/?open=1#/send"],
  ["address", "/?open=1#/address"],
  ["channels", "/?open=1#/channels"],
  ["activity", "/?open=1#/activity"],
];
const VIEWPORTS = [
  ["desktop", "1280,900"],
  ["mobile", "390,844"],
];

mkdirSync(outDir, { recursive: true });
const profileDir = join(pageDir, "profile");
mkdirSync(profileDir, { recursive: true });

await new Promise((resolveListen) => server.listen(0, "127.0.0.1", resolveListen));
const { port } = server.address();

try {
  for (const [name, path] of STATES) {
    for (const [vp, size] of VIEWPORTS) {
      const target = join(outDir, `${name}-${vp}.png`);
      rmSync(target, { force: true });
      await execFileAsync(
        chromium,
        [
          "--headless=new",
          "--disable-gpu",
          "--no-sandbox",
          "--hide-scrollbars",
          `--user-data-dir=${profileDir}`,
          `--window-size=${size}`,
          "--virtual-time-budget=500",
          `--screenshot=${target}`,
          `http://127.0.0.1:${port}${path}`,
        ],
        { timeout: 15_000 },
      );
      if (statSync(target).size === 0) {
        throw new Error(`empty screenshot: ${target}`);
      }
      console.log(target);
    }
  }
} finally {
  server.close();
}
