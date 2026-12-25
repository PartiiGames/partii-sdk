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
//   6. the same with a page's `window` and without one (Node, a worker): one timer, freed on close();
//   7. message kinds and frames this engine doesn't know change nothing.
// Run by scripts/node-web-test.sh (builds the wasm with wasm-bindgen --target nodejs), once plain and
// once with --page. An engine games have already (a folder with partii_engine.js and its wasm) can be tried too:
//   node web-socket.mjs <folder> --page --only "doesn't know"

import assert from "node:assert/strict";
import { existsSync, readFileSync } from "node:fs";
import { createRequire } from "node:module";
import { resolve } from "node:path";

const pkg = process.argv[2];
if (!pkg) throw new Error("usage: node web-socket.mjs <wasm-bindgen nodejs out dir> [--page]");

// --page: as in a browser's page, where the global object is a `window` and a timer's id is a number.
const page = process.argv.includes("--page");
const timers = { set: [], cleared: [] };
{
  const { setInterval: set, clearInterval: clear } = globalThis;
  const ids = new Map();
  let last = 0;
  globalThis.setInterval = (f, ms, ...rest) => {
    const t = set(f, ms, ...rest);
    const id = page ? ++last : t;
    ids.set(id, t);
    timers.set.push({ id, ms });
    return id;
  };
  globalThis.clearInterval = (id) => {
    timers.cleared.push(id);
    clear(ids.get(id) ?? id);
  };
}
if (page) {
  globalThis.Window = class Window {
    static [Symbol.hasInstance](x) {
      return x === globalThis;
    }
  };
  globalThis.window = globalThis;
}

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
  probes.push({ url: String(url), method, keepalive: init?.keepalive, at: Date.now() });
  return new Response(null, { status: method === "GET" ? probeStatus : 200 });
};

async function load() {
  if (!existsSync(`${pkg}/partii_engine.js`)) return createRequire(import.meta.url)(`${pkg}/partii_net.js`);
  const built = await import(resolve(pkg, "partii_engine.js"));
  built.initSync({ module: readFileSync(`${pkg}/partii_engine_bg.wasm`) });
  return built;
}
const { WebEngine } = await load();
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const until = async (f, ms, what) => {
  const t0 = Date.now();
  while (!f()) {
    if (Date.now() - t0 > ms) throw new Error(`timed out: ${what}`);
    await sleep(5);
  }
};
const welcome = JSON.stringify({ t: "welcome", resumed: false, relay: "ws", ice_servers: [], server_time: Date.now() });

/** Joins a room where member 1 hosts and this engine is 2; gives the socket. */
async function enter(e) {
  await until(() => sockets.at(-1)?.sent.length > 0, 1000, "hello");
  const s = sockets.at(-1);
  s.fireText(JSON.stringify({ ...JSON.parse(welcome), leave_ack: true, conn: "c".repeat(64) }));
  const id = e.join("ABCDE", "game", "Ben", "{}");
  await until(() => s.sent.some((m) => typeof m === "string" && m.includes('"join"')), 1000, "join");
  const member = (mid) => ({ mid, kind: "game", name: `P${mid}`, meta: {}, status: "active" });
  s.fireText(JSON.stringify({ t: "ok", id, room: { code: "ABCDE", game: "g", host: 1, you: 2, joinable: true, max_members: 8, meta: {}, members: [member(1), member(2)] } }));
  await until(() => JSON.parse(e.poll()).some((x) => x.ev === "joined"), 1000, "joined");
  return s;
}

/** Everything of a kind the engine can't know: no event, nothing sent, no new socket, and what it knows still works. */
async function unknownKinds(e, s) {
  await sleep(50);
  e.poll();
  const said = () => s.sent.filter((m) => typeof m !== "string" || (m !== "ping" && !m.includes("net_stats"))).length;
  const before = said();
  const count = sockets.length;
  const bytes = (...b) => s.onmessage?.({ data: new Uint8Array(b).buffer });
  s.fireText(JSON.stringify({ t: "host_changed", code: "ABCDE", from: 1, to: 2, reason: "left", epoch: 2, reclaim: "x", room: { code: "ABCDE", host: 2, you: 2, members: [] } }));
  s.fireText(JSON.stringify({ t: "a_kind_of_tomorrow", mid: 1, room: null }));
  s.fireText(JSON.stringify({ v: 9 }));
  s.fireText("neither JSON nor pong");
  s.fireText(JSON.stringify({ t: "signal", from: 1, data: { pc: "tomorrow", what: 1 } }));
  s.fireText(JSON.stringify({ t: "signal", from: 1, data: "text" }));
  bytes(0x7f, 0, 1, 1, 2, 3); // a frame of an unknown kind
  bytes(0x01); // too short
  await sleep(150);
  assert.deepEqual(JSON.parse(e.poll()), [], "no event");
  assert.equal(said(), before, "nothing sent");
  assert.equal(sockets.length, count, "the same socket");
  assert.ok(e.online(), "still online");
  s.fireText(JSON.stringify({ t: "member_joined", member: { mid: 3, kind: "game", name: "Cleo", meta: {}, status: "active", field_of_tomorrow: 1 } }));
  await until(() => JSON.parse(e.poll()).some((x) => x.ev === "member_joined" && x.member.mid === 3), 1000, "the next known kind");
}

let failed = 0;
const only = process.argv.includes("--only") ? process.argv[process.argv.indexOf("--only") + 1] : "";
let ran = 0;
async function test(name, f) {
  if (!name.includes(only)) return;
  ran++;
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
  assert.match(own, /^[A-Za-z0-9_-]{18}$/);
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

await test("one timer, and close() frees it", async () => {
  timers.set.length = timers.cleared.length = 0;
  script = ["open"];
  const e = new WebEngine(JSON.stringify({ edge: "https://edge.invalid", key: "pk", no_webrtc: true }));
  await until(() => sockets[0]?.sent.length > 0, 1000, "hello");
  assert.equal(timers.set.length, 1);
  assert.ok(timers.set[0].ms > 0);
  assert.deepEqual(timers.cleared, []);
  e.close();
  assert.deepEqual(timers.cleared, [timers.set[0].id]);
});

await test("a leave the socket can't carry goes out as a POST that outlives the page", async () => {
  probes.length = 0;
  script = ["open", "error-only"];
  const e = new WebEngine(JSON.stringify({ edge: "https://edge.invalid", key: "pk", no_webrtc: true }));
  await enter(e);
  const left = await e.leave(); // nobody answers it on the socket
  assert.equal(left, true);
  const posts = probes.filter((p) => p.method === "POST");
  assert.equal(posts.length, 1);
  assert.equal(posts[0].url, "https://edge.invalid/v1/leave");
  assert.equal(posts[0].keepalive, true);
  e.close();
});

await test("kinds this engine doesn't know change nothing", async () => {
  script = ["open"];
  // Engines before 0.3.0 need a conn (the oldest a client name too), and have no close().
  const e = new WebEngine(JSON.stringify({ edge: "https://edge.invalid", key: "pk", conn: "ownownownownownownownown", client: "test", no_webrtc: true }));
  const s = await enter(e);
  await unknownKinds(e, s);
  e.close?.();
});

await test("no WebSocket at all is an error at once, not an engine that never connects", async () => {
  delete globalThis.WebSocket;
  try {
    assert.throws(() => new WebEngine(JSON.stringify({ edge: "https://edge.invalid", key: "pk" })), /no WebSocket/);
  } finally {
    globalThis.WebSocket = FakeWebSocket;
  }
});

process.exit(failed || !ran ? 1 : 0);
