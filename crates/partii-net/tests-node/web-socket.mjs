// The web driver (src/web.rs) under Node, with a scripted WebSocket:
//   1. a failed handshake that fires only `error` (Node's WebSocket on a refused upgrade) still
//      counts as a close: the engine backs off and connects again;
//   2. a close with 1013 right after the welcome backs off (no immediate reconnect);
//   3. one live socket per conn: on every reconnect the old socket's handlers are detached and
//      it is closed at once, so nothing it does later reaches the engine;
//   4. no conn in the config: the edge mints one. The first connect (and any connect before a
//      welcome) goes with no conn; the welcome's conn is kept for every reconnect and `conn()`;
//   5. an edge from before minting (the probe answers 400): the engine switches to a conn of its
//      own and connects with it at once.
// Run by scripts/node-web-test.sh (builds the wasm with wasm-bindgen --target nodejs).

import assert from "node:assert/strict";
import { createRequire } from "node:module";

const pkg = process.argv[2];
if (!pkg) throw new Error("usage: node web-socket.mjs <wasm-bindgen nodejs out dir>");

// The driver asks for a `window` (setInterval, fetch): Node's globals stand in for it.
globalThis.Window = class Window {
  static [Symbol.hasInstance]() {
    return true;
  }
};
globalThis.window = globalThis;

/** The sockets the engine made, in order, and what it did with them. */
const sockets = [];
/** What each new socket does: "error-only", "open", or a function(sock). */
let script = [];

class FakeWebSocket {
  static CONNECTING = 0;
  static OPEN = 1;
  static CLOSING = 2;
  static CLOSED = 3;
  constructor(url) {
    this.url = url;
    this.readyState = 0;
    this.binaryType = "blob";
    this.sent = [];
    this.closeCalls = 0;
    this.onopen = this.onmessage = this.onclose = this.onerror = null;
    this.at = Date.now();
    sockets.push(this);
    const step = script.shift() ?? "error-only";
    setTimeout(() => (typeof step === "function" ? step(this) : step === "error-only" ? this.fireError() : this.fireOpen()), 5);
  }
  send(d) {
    this.sent.push(d);
  }
  close() {
    this.closeCalls++;
    // Like a peer that never finishes the close handshake: no close event comes.
  }
  fireOpen() {
    this.readyState = 1;
    this.onopen?.({});
  }
  fireError() {
    this.readyState = 3;
    this.onerror?.({ type: "error", message: "Unexpected server response: 503" });
  }
  fireText(t) {
    this.onmessage?.({ data: t });
  }
  fireClose(code, reason = "") {
    this.readyState = 3;
    this.onclose?.({ type: "close", code, reason, wasClean: true });
  }
}
globalThis.WebSocket = FakeWebSocket;

/** The mint probe (GET /v1/connect, no upgrade): what the fake edge answers. 426 = an edge that mints. */
let probeStatus = 426;
const probes = [];
globalThis.fetch = async (url, init) => {
  const method = init?.method ?? "GET";
  probes.push({ url: String(url), method, at: Date.now() });
  return new Response(null, { status: method === "GET" ? probeStatus : 200 });
};

const require = createRequire(import.meta.url);
const { WebEngine } = require(`${pkg}/partii_net.js`);
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const until = async (f, ms, what) => {
  const t0 = Date.now();
  while (!f()) {
    if (Date.now() - t0 > ms) throw new Error(`timed out: ${what}`);
    await sleep(5);
  }
};
const welcome = JSON.stringify({ t: "welcome", resumed: false, relay: "ws", ice_servers: [], server_time: Date.now() });

let failed = 0;
async function test(name, f) {
  sockets.length = 0;
  try {
    await f();
    console.log(`ok - ${name}`);
  } catch (e) {
    failed++;
    console.log(`not ok - ${name}\n  ${e?.stack ?? e}`);
  }
}

await test("a failed handshake that fires only error counts as a close: the engine retries", async () => {
  script = ["error-only", "error-only", "open"];
  const e = new WebEngine(JSON.stringify({ edge: "https://edge.invalid", key: "pk", no_webrtc: true }));
  // SOCK_CONNECT_TIMEOUT_MS is 5 s: without the error counting as a close nothing would retry before it.
  await until(() => sockets.length >= 3, 2500, "three connects after two error-only handshakes");
  const gaps = [sockets[1].at - sockets[0].at, sockets[2].at - sockets[1].at];
  assert.ok(gaps[0] >= 240 && gaps[0] < 1000, `first backoff ${gaps[0]}`);
  assert.ok(gaps[1] >= 490 && gaps[1] < 1500, `second backoff ${gaps[1]}`);
  // Each failed socket was let go: handlers detached.
  for (const s of sockets.slice(0, 2)) assert.ok(s.onerror == null);
  await until(() => sockets[2].sent.some((m) => typeof m === "string" && m.includes('"hello"')), 1000, "hello on the third socket");
  e.close();
});

await test("a 1013 close right after the welcome backs off instead of reconnecting at once", async () => {
  script = ["open", "open"];
  const e = new WebEngine(JSON.stringify({ edge: "https://edge.invalid", key: "pk", no_webrtc: true }));
  await until(() => sockets[0]?.sent.length > 0, 1000, "hello");
  sockets[0].fireText(welcome);
  await sleep(30);
  const closedAt = Date.now();
  sockets[0].fireClose(1013, "Service overloaded; retry later.");
  await until(() => sockets.length >= 2, 1500, "a reconnect");
  const gap = sockets[1].at - closedAt;
  assert.ok(gap >= 240, `reconnected ${gap} ms after a 1013`);
  e.close();
});

await test("one live socket per conn: a reconnect detaches and closes the old socket at once", async () => {
  // The old socket never answers a close; the engine must not wait for it.
  script = ["open", "open", "open"];
  const e = new WebEngine(JSON.stringify({ edge: "https://edge.invalid", key: "pk", no_webrtc: true }));
  await until(() => sockets[0]?.sent.length > 0, 1000, "hello");
  sockets[0].fireText(welcome);
  // Silence: the engine marks the socket dead (SOCK_DEAD_MS) and reconnects.
  await until(() => sockets.length >= 2, 6000, "a reconnect after silence");
  const old = sockets[0];
  assert.equal(old.closeCalls, 1, "old socket closed");
  assert.ok(old.onmessage == null, "old socket's handlers detached");
  assert.ok(old.onclose == null);
  assert.ok(old.onerror == null);
  // A late close from the old socket would have been ignored anyway; nothing more is open.
  const live = sockets.filter((s) => s.onmessage != null);
  assert.equal(live.length, 1, "exactly one socket with handlers");
  e.close();
  assert.ok(sockets[sockets.length - 1].onmessage == null, "close() lets the last one go too");
});

await test("no conn: connects without one until a welcome names it, then resumes on it", async () => {
  const minted = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
  script = ["open", "open", "open"];
  const e = new WebEngine(JSON.stringify({ edge: "https://edge.invalid", key: "pk", no_webrtc: true }));
  assert.equal(e.conn(), "");
  await until(() => sockets[0]?.sent.length > 0, 1000, "hello");
  assert.equal(sockets[0].url, "wss://edge.invalid/v1/connect");
  // Dropped before the welcome: connect again, still with no conn.
  sockets[0].fireClose(1006);
  await until(() => sockets[1]?.sent.length > 0, 1500, "a second hello");
  assert.equal(sockets[1].url, "wss://edge.invalid/v1/connect");
  sockets[1].fireText(JSON.stringify({ ...JSON.parse(welcome), conn: minted }));
  assert.equal(e.conn(), minted);
  sockets[1].fireClose(4001, "nothing heard");
  await until(() => sockets.length >= 3, 2000, "a resume");
  assert.equal(sockets[2].url, `wss://edge.invalid/v1/connect?conn=${minted}`);
  e.close();
});

await test("a conn of the engine's own is sent as before", async () => {
  script = ["open"];
  const own = "ownownownownownownownown";
  const e = new WebEngine(JSON.stringify({ edge: "https://edge.invalid", key: "pk", conn: own, no_webrtc: true }));
  assert.equal(e.conn(), own);
  await until(() => sockets.length >= 1, 1000, "a connect");
  assert.equal(sockets[0].url, `wss://edge.invalid/v1/connect?conn=${own}`);
  e.close();
});

await test("an edge that refuses no conn (probe 400): a conn of our own, at once", async () => {
  probes.length = 0;
  probeStatus = 400;
  script = ["error-only", "open"];
  const e = new WebEngine(JSON.stringify({ edge: "https://edge.invalid", key: "pk", no_webrtc: true }));
  await until(() => sockets.length >= 2, 1000, "the switch's connect");
  assert.equal(sockets[0].url, "wss://edge.invalid/v1/connect");
  assert.equal(probes.length, 1);
  assert.equal(probes[0].url, "https://edge.invalid/v1/connect");
  const own = e.conn();
  assert.match(own, /^[A-Za-z0-9_-]{24}$/);
  assert.equal(sockets[1].url, `wss://edge.invalid/v1/connect?conn=${own}`);
  const gap = sockets[1].at - sockets[0].at;
  assert.ok(gap < 200, `switched after ${gap} ms (no backoff step)`);
  await until(() => sockets[1].sent.some((m) => typeof m === "string" && m.includes('"hello"')), 1000, "hello");
  e.close();
  probeStatus = 426;
});

await test("a failed no-conn connect on an edge that mints (probe 426) keeps backing off with no conn", async () => {
  probes.length = 0;
  probeStatus = 426;
  script = ["error-only", "open"];
  const e = new WebEngine(JSON.stringify({ edge: "https://edge.invalid", key: "pk", no_webrtc: true }));
  await until(() => sockets.length >= 2, 1500, "a retry");
  assert.ok(probes.length >= 1);
  assert.equal(e.conn(), "");
  assert.equal(sockets[1].url, "wss://edge.invalid/v1/connect");
  assert.ok(sockets[1].at - sockets[0].at >= 240, "the usual backoff");
  e.close();
});

process.exit(failed ? 1 : 0);
