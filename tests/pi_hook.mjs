import assert from "node:assert/strict";
import http from "node:http";
import { execFileSync } from "node:child_process";
import { existsSync, mkdirSync, readdirSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs";
import { readFile } from "node:fs/promises";
import { dirname, join } from "node:path";
import { test as nodeTest } from "node:test";
import { Beats, CLOSED, Lengthen, NeverOpens, Patience, STUCK, WriteExecutable } from "./node_fixture.mjs";

if (!process.env.AMESH_STATE || !process.env.AMESH_BIND) {
  console.error(
    "amesh harness: AMESH_STATE and AMESH_BIND must both point at a sandbox, or a hand-started run writes into your home or reaches your daemon on the default bind; run this harness through cargo test",
  );
  process.exit(1);
}

/* AMESH_PI_DAEMON_ONLY keeps the session that talks to the daemon, for the run where
session_start has to start it; the socket retry checks before it are left out and the
subtests after it skipped, never cut off, so a failure still fails the run */
const childEnv = JSON.parse(execFileSync(process.execPath, ["-e", "console.log(JSON.stringify({HOME:process.env.HOME,AMESH_BIND:process.env.AMESH_BIND,AMESH_STATE:process.env.AMESH_STATE}))"], { encoding: "utf8" }));
assert.deepEqual(childEnv, { HOME: process.env.HOME, AMESH_BIND: process.env.AMESH_BIND, AMESH_STATE: process.env.AMESH_STATE });
assert.notEqual(childEnv.AMESH_BIND, "127.0.0.1:8378");

const daemonOnly = process.env.AMESH_PI_DAEMON_ONLY === "1";
let test = nodeTest;

Patience();
const Beat = Beats();

const sockets = [];
const isolatedSockets = [];
let socketSink = sockets;
let wsFailRemaining = 1;
let wsAttempts = 0;
const ameshLogs = [];
const origConsoleError = console.error;
console.error = (...args) => {
  ameshLogs.push(args.join(" "));
  origConsoleError.apply(console, args);
};
const NativeWebSocket = globalThis.WebSocket;
globalThis.WebSocket = class {
  constructor(url) {
    wsAttempts += 1;
    if (wsFailRemaining === -1 || wsFailRemaining > 0) {
      if (wsFailRemaining > 0) {
        wsFailRemaining -= 1;
      }
      throw new Error("connect-fail");
    }
    this.url = url;
    /* what pi's undici dispatcher would read when this socket dials */
    this.noProxy = process.env.no_proxy ?? process.env.NO_PROXY;
    this.readyState = 0;
    this._l = {};
    socketSink.push(this);
    queueMicrotask(() => {
      this.readyState = 1;
      for (const fn of this._l.open || []) fn();
    });
  }
  addEventListener(event, fn) {
    (this._l[event] ||= []).push(fn);
  }
  send(data) {
    (this.sent ||= []).push(data);
  }
  close() {
    if (this.readyState === 3) {
      return;
    }
    this.readyState = 3;
    for (const fn of this._l.close || []) fn();
  }
};
const [extensionPath, executable, cwd, sessionManagerModule] = process.argv.slice(2);
function NativeForward(body) {
  return `const fs = require("node:fs");
const { spawnSync } = require("node:child_process");
const args = process.argv.slice(2);
const sleep = ms => Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms);
const run = () => {
  const result = spawnSync(${JSON.stringify(executable)}, args, { stdio: "inherit" });
  if (result.error) throw result.error;
  return result.status ?? 1;
};
${body}
process.exit(run());
`;
}

/* the accept log lives under the agent directory, so every instance in this run writes into
the sandbox rather than the home that started the harness */
const NativeSessionManager = sessionManagerModule ? (await import(sessionManagerModule)).SessionManager : null;
/* a connect to the hub, and a report that an ask was shown */
const installedSource = [
  'setTimeout(() => req.destroy(new Error("connection timed out")), 2000)',
  "setTimeout(resolve, 2000)",
].reduce((text, limit) => Lengthen(text, limit), await readFile(extensionPath, "utf8"));
let source = installedSource;
process.env.PI_CODING_AGENT_DIR = JSON.parse(source.match(/^const agentDir = (.*);$/m)[1]);
const wsFrames = JSON.parse(await readFile(new URL("./ws_frames.json", import.meta.url), "utf8"));
let { default: ExtensionFactory, ExecError } = await import(`data:text/javascript;base64,${Buffer.from(source).toString("base64")}`);
/* every instance keeps timers, a socket and a hold child alive, and node waits on them after
a failure that skipped the instance's own shutdown. node:test cannot clean up for us: run as
a plain script it ends its root at the first idle moment between subtests, so a root after
hook registered early runs mid-run and one registered late never runs. The rest of the run
therefore sits in one try whose finally shuts every instance down, whether the run reaches
its end or stops at a failure outside a subtest. Its body is left unindented so the scripts
it writes from template literals keep their exact text */
const shutdowns = [];
async function ShutdownAll() {
  for (const shutdown of shutdowns.splice(0)) {
    await shutdown();
  }
}
function Tracked(factory) {
  return (pi) => factory({
    ...pi,
    on(event, handler) {
      if (event === "session_shutdown") {
        shutdowns.push(() => handler({}, {}));
      }
      pi.on(event, handler);
    },
  });
}
let AmeshHooks = Tracked(ExtensionFactory);

async function UseAgentDir(directory) {
  source = installedSource.replace(/^const agentDir = .*;$/m, `const agentDir = ${JSON.stringify(directory)};`);
  ({ default: ExtensionFactory } = await import(`data:text/javascript;base64,${Buffer.from(source).toString("base64")}`));
  AmeshHooks = Tracked(ExtensionFactory);
}
try {
const handlers = new Map();
const messages = [];
const userMsgs = [];
const schemas = {};
const defs = {};
let failSend = false;
AmeshHooks({
  on(event, handler) { handlers.set(event, handler); },
  sendMessage(message, options) { messages.push({ message, options }); },
  sendUserMessage(content, options) {
    if (failSend) {
      failSend = false;
      throw new Error("preflight");
    }
    userMsgs.push({ content, options });
  },
  registerTool(def) { schemas[def.name] = def.parameters; defs[def.name] = def; },
});
assert.equal(schemas.amesh_ask.properties.query.type, "string");
assert.equal(schemas.amesh_ask.properties.text, undefined);
assert.equal(schemas.amesh_schedule_create.properties.text.type, "string");
assert.equal(schemas.amesh_schedule_create.properties.message, undefined);
assert.equal(schemas.amesh_schedule_create.properties.cross_circle.type, "boolean");
assert.equal(schemas.amesh_ask_many.properties.cross_circle.type, "boolean");
for (const name of ["amesh_ask", "amesh_ask_many", "amesh_job_create", "amesh_job_update"]) {
  assert.equal(schemas[name].properties.watch.type, "boolean", `${name} takes watch`);
  assert.equal(
    schemas[name].properties.deadline_seconds.type,
    "integer",
    `${name} takes deadline_seconds`,
  );
}
assert.equal(schemas.amesh_list_peers.properties.detail?.type, "boolean", "installed Pi peer detail schema");
assert.equal(schemas.amesh_events.properties.circle.type, "string");
assert.equal(schemas.amesh_events.properties.cross_circle.type, "boolean");
assert.equal(schemas.amesh_events.properties.limit.type, "integer");
assert.equal(schemas.amesh_ack.properties.failed.type, "boolean");
assert.equal(schemas.amesh_job_create.properties.depends_on.type, "array");
assert.equal(schemas.amesh_job_create.properties.cross_circle?.type, "boolean");
assert.equal(schemas.amesh_job_create.properties.request_key.type, "string");
assert.deepEqual(schemas.amesh_job_history.required, ["job_id"]);
assert.equal(schemas.amesh_job_update.properties.assigned_peer.type, "string");
assert.equal(schemas.amesh_job_update.properties.coordinator.type, "string");
assert.deepEqual(schemas.amesh_job_update.required, ["job_id"]);
assert.deepEqual(schemas.amesh_knowledge_publish.required, ["title", "body", "applies_to", "evidence"]);
assert.equal(schemas.amesh_knowledge_publish.properties.ttl_seconds.type, "integer");
assert.equal(schemas.amesh_knowledge_publish.properties.replaces.type, "string");
assert.deepEqual(schemas.amesh_knowledge_search.required, ["query"]);
assert.equal(schemas.amesh_knowledge_search.properties.limit.type, "integer");
assert.deepEqual(schemas.amesh_knowledge_get.required, ["id"]);
assert.deepEqual(schemas.amesh_knowledge_revoke.required, ["id", "reason"]);
assert.deepEqual(schemas.amesh_knowledge_delete.required, ["id"]);
await test("exec failures name the kill reason", () => {
  const killed = ExecError({ killed: true, signal: "SIGTERM", message: "Command failed: amesh mcp" }, "", "", 65000);
  assert.match(killed.message, /SIGTERM/);
  assert.match(killed.message, /65000/);
  const exited = ExecError({ code: 1, message: "Command failed: amesh peer list" }, "", "amesh: daemon unreachable\n", 15000);
  assert.equal(exited.message, "amesh: daemon unreachable (exit 1)");
  const signalled = ExecError({ killed: false, signal: "SIGKILL", code: null, message: "Command failed: amesh mcp" }, "", "", 65000);
  assert.match(signalled.message, /SIGKILL/, "an external signal must be named even when node did not kill it");
});
const context = {
  cwd,
  sessionManager: {
    getSessionId: () => "pi-extension-session",
    buildContextEntries: () => messages.map(({ message }) => ({ type: "custom_message", ...message })),
  },
};
async function waitCount(list, n) {
  const deadline = performance.now() + STUCK;
  while (list.length < n && performance.now() < deadline) {
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
}
async function waitUntil(pred) {
  const deadline = performance.now() + STUCK;
  while (!(await pred()) && performance.now() < deadline) {
    await new Promise((resolve) => setTimeout(resolve, 20));
  }
  return pred();
}
if (!daemonOnly) {
  socketSink = isolatedSockets;
  wsFailRemaining = 1;
  wsAttempts = 0;
  const isolatedHandlers = new Map();
  AmeshHooks({
    on(event, handler) { isolatedHandlers.set(event, handler); },
    sendMessage() {},
    sendUserMessage() {},
    registerTool() {},
  });
  await isolatedHandlers.get("session_start")({}, context);
  assert.equal(
    await waitUntil(() => wsFailRemaining === 0 && ameshLogs.some((line) => line.includes("[amesh] connect-fail"))),
    true,
    "first throw and catch log must happen before shutdown",
  );
  await Promise.resolve();
  await Promise.resolve();
  const attemptsAtCatch = wsAttempts;
  await isolatedHandlers.get("session_shutdown")({}, context);
  await new Promise((resolve) => setTimeout(resolve, 1100));
  assert.equal(isolatedSockets.length, 0, "shutdown must cancel a catch retry that was already scheduled");
  assert.equal(wsAttempts, attemptsAtCatch);
  assert.equal(wsFailRemaining, 0);
}
if (!daemonOnly) {
  const capSockets = [];
  socketSink = capSockets;
  wsFailRemaining = -1;
  wsAttempts = 0;
  const capLogsStart = ameshLogs.length;
  /* the retry delays grow, so a five-retry run is only quick with a small base */
  process.env.AMESH_CONNECT_BACKOFF_MS = "10";
  const capHandlers = new Map();
  AmeshHooks({
    on(event, handler) { capHandlers.set(event, handler); },
    sendMessage() {},
    sendUserMessage() {},
    registerTool() {},
  });
  await capHandlers.get("session_start")({}, context);
  assert.equal(await waitUntil(() => wsAttempts >= 6), true, "six connect attempts");
  await new Promise((resolve) => setTimeout(resolve, 1100));
  assert.equal(wsAttempts, 6, "catch stops after 5 retries");
  assert.equal(
    ameshLogs.slice(capLogsStart).filter((line) => line.includes("gave up after 5 retries")).length,
    1,
  );
  await capHandlers.get("session_shutdown")({}, context);
  delete process.env.AMESH_CONNECT_BACKOFF_MS;
}
/* pi's global WebSocket sends ws:// through http_proxy and matches no_proxy literally, so a
CIDR entry such as 127.0.0.0/8 never covers the hub: the hub endpoint has to be in the
variable undici reads by the time the socket dials */
if (!daemonOnly) {
  const proxyKeys = ["http_proxy", "HTTP_PROXY", "no_proxy", "NO_PROXY"];
  const windows = process.platform === "win32";
  const savedProxyEnv = Object.fromEntries(proxyKeys.map((key) => [key, process.env[key]]));
  function SetProxyEnv(env) {
    for (const key of proxyKeys) delete process.env[key];
    for (const key of proxyKeys) {
      if (env[key] !== undefined) process.env[key] = env[key];
    }
  }
  const proxySockets = [];
  socketSink = proxySockets;
  wsFailRemaining = 0;
  process.env.AMESH_CONNECT_BACKOFF_MS = "10";
  const entries = (value) => String(value ?? "").split(/[,\s]/).filter(Boolean);
  async function DialWith(env) {
    SetProxyEnv(env);
    proxySockets.length = 0;
    const proxyHandlers = new Map();
    AmeshHooks({
      on(event, handler) { proxyHandlers.set(event, handler); },
      sendMessage() {},
      sendUserMessage() {},
      registerTool() {},
    });
    await proxyHandlers.get("session_start")({}, context);
    await waitCount(proxySockets, 1);
    return proxyHandlers;
  }
  try {
    await test("an http proxy gets the hub endpoint into no_proxy before the socket dials", async () => {
      const proxyHandlers = await DialWith({ http_proxy: "http://127.0.0.1:9", no_proxy: "127.0.0.0/8" });
      try {
        assert.equal(proxySockets.length, 1, "the socket dialed");
        assert.deepEqual(entries(proxySockets[0].noProxy), ["127.0.0.0/8", process.env.AMESH_BIND]);
        proxySockets[0].close();
        assert.equal(await waitUntil(() => proxySockets.length >= 2), true, "the socket redialed");
        assert.deepEqual(entries(proxySockets[1].noProxy), ["127.0.0.0/8", process.env.AMESH_BIND], "a redial adds nothing");
        assert.equal(process.env.NO_PROXY, windows ? `127.0.0.0/8,${process.env.AMESH_BIND}` : undefined,
          "proxy aliases follow the platform environment semantics");
      } finally {
        await proxyHandlers.get("session_shutdown")({}, context);
      }
    });
    await test(windows ? "an uppercase proxy spelling carries the hub endpoint" : "NO_PROXY carries the hub endpoint when no_proxy is unset", async () => {
      const proxyHandlers = await DialWith({ HTTP_PROXY: "http://127.0.0.1:9", NO_PROXY: "localhost" });
      try {
        assert.equal(proxySockets.length, 1, "the socket dialed");
        assert.deepEqual(entries(proxySockets[0].noProxy), ["localhost", process.env.AMESH_BIND]);
        assert.equal(process.env.no_proxy, windows ? `localhost,${process.env.AMESH_BIND}` : undefined);
      } finally {
        await proxyHandlers.get("session_shutdown")({}, context);
      }
    });
    await test("without an http proxy the environment is left alone", async () => {
      /* Windows cannot hold different HTTP_PROXY and http_proxy values simultaneously. */
      const emptyProxy = windows ? { http_proxy: "" } : { http_proxy: "", HTTP_PROXY: "http://127.0.0.1:9" };
      for (const env of [{}, emptyProxy]) {
        const proxyHandlers = await DialWith(env);
        try {
          assert.equal(proxySockets.length, 1, "the socket dialed");
          assert.equal(process.env.no_proxy, undefined);
          assert.equal(process.env.NO_PROXY, undefined);
        } finally {
          await proxyHandlers.get("session_shutdown")({}, context);
        }
      }
    });
    /* undici bypasses every host on a "*" anywhere in the list, but curl, Python and pi-ai
    honour it only as the whole value, so appending to it would send their traffic to the proxy */
    await test("a wildcard no_proxy stays as it is", async () => {
      for (const [env, key] of [[{ http_proxy: "http://127.0.0.1:9", no_proxy: "*" }, "no_proxy"], [{ HTTP_PROXY: "http://127.0.0.1:9", NO_PROXY: "*" }, "NO_PROXY"]]) {
        const proxyHandlers = await DialWith(env);
        try {
          assert.equal(proxySockets.length, 1, "the socket dialed");
          assert.equal(process.env[key], "*");
        } finally {
          await proxyHandlers.get("session_shutdown")({}, context);
        }
      }
    });
    /* undici lets an empty no_proxy shadow NO_PROXY, while curl and pi-ai fall back to NO_PROXY:
    the hub goes into no_proxy together with what NO_PROXY held, so neither view loses entries */
    await test("an empty no_proxy is seeded from NO_PROXY",
      { skip: windows && "Windows environment names are case-insensitive" }, async () => {
      const proxyHandlers = await DialWith({ http_proxy: "http://127.0.0.1:9", no_proxy: "", NO_PROXY: "corp.internal" });
      try {
        assert.equal(proxySockets.length, 1, "the socket dialed");
        assert.deepEqual(entries(proxySockets[0].noProxy), ["corp.internal", process.env.AMESH_BIND]);
        assert.equal(process.env.NO_PROXY, "corp.internal");
      } finally {
        await proxyHandlers.get("session_shutdown")({}, context);
      }
      const wildcardHandlers = await DialWith({ http_proxy: "http://127.0.0.1:9", no_proxy: "", NO_PROXY: "*" });
      try {
        assert.equal(process.env.no_proxy, "*", "the wildcard reaches undici as well");
      } finally {
        await wildcardHandlers.get("session_shutdown")({}, context);
      }
    });
    if (windows) await test("an empty Windows proxy bypass gains the hub endpoint", async () => {
      const proxyHandlers = await DialWith({ http_proxy: "http://127.0.0.1:9", no_proxy: "" });
      try {
        assert.equal(proxySockets.length, 1, "the socket dialed");
        assert.equal(proxySockets[0].noProxy, process.env.AMESH_BIND);
        assert.equal(process.env.NO_PROXY, process.env.AMESH_BIND);
      } finally {
        await proxyHandlers.get("session_shutdown")({}, context);
      }
    });
  } finally {
    SetProxyEnv(savedProxyEnv);
    delete process.env.AMESH_CONNECT_BACKOFF_MS;
  }
}
socketSink = sockets;
wsFailRemaining = 1;
wsAttempts = 0;
await handlers.get("session_start")({}, context);
await waitCount(sockets, 1);
assert.equal(sockets.length, 1, "Connect catch retries after the first WebSocket throw");
await handlers.get("session_start")({}, context);
assert.equal(messages.length, 1);
assert.equal(messages[0].message.display, true);
assert.match(messages[0].message.content, /you are /);
const peerId = messages[0].message.content.match(/you are ([^.\s]+)/)[1];
const catalog = JSON.parse(execFileSync(executable, ["mcp", "--peer-id", peerId], {
  input: JSON.stringify({ jsonrpc: "2.0", id: 1, method: "tools/list", params: {} }) + "\n",
  encoding: "utf8",
})).result.tools;
/* Pi supplies its caller. Its direct ask/notify tools address peers by name. */
const piOmits = {
  amesh_whoami: ["peer_id"],
  amesh_ask: ["to_peer"],
  amesh_notify_peer: ["to_peer"],
};
await test("every pi tool exposes the hub catalogue with Pi's caller and address rules", () => {
  const hub = new Map(catalog.map((entry) => [entry.name, entry]));
  for (const name of hub.keys()) {
    assert.ok(defs[name], `R1 ${name}: the hub has it, the pi copy does not`);
  }
  for (const name of Object.keys(defs)) {
    assert.ok(hub.has(name), `R1 ${name}: the pi copy has it, the hub does not`);
  }
  for (const [name, entry] of hub) {
    const schema = schemas[name];
    assert.equal(
      defs[name].description,
      entry.description,
      `R2 ${name}: description differs from the hub`,
    );
    const properties = { ...entry.inputSchema.properties };
    for (const key of ["from_peer", ...(piOmits[name] ?? [])]) delete properties[key];
    assert.deepEqual(schema.properties, properties, `${name}: properties`);
    const required = new Set(entry.inputSchema.required ?? []);
    if (name === "amesh_ask" || name === "amesh_notify_peer") required.add("peer_name");
    assert.deepEqual(new Set(schema.required), required, `${name}: required arguments`);
  }
});
await test("notify and work use the hub directly", async (t) => {
  const { Agent, createServer } = await import("node:http");
  const requests = [], ports = [];
  const server = createServer(async (req, res) => {
    let text = "";
    for await (const chunk of req) text += chunk;
    const body = JSON.parse(text);
    requests.push([req.url, req.headers.authorization, body]);
    ports.push(req.socket.remotePort);
    if (body.message === "lost") return res.destroy();
    if (body.message === "denied") res.writeHead(403);
    res.end(JSON.stringify(body.message === "denied" ? { error: "cross-circle denied" } : { ok: true, id: "n1" }));
  });
  server.keepAliveTimeout = 0;
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const bind = process.env.AMESH_BIND;
  t.after(() => {
    process.env.AMESH_BIND = bind;
    server.closeAllConnections();
    server.close();
  });
  process.env.AMESH_BIND = `127.0.0.1:${server.address().port}`;
  const isolated = source.replace(JSON.stringify(executable), JSON.stringify(join(cwd, "no-cli")));
  const hooks = new Map(), tools = new Map();
  (await import(`data:text/javascript;base64,${Buffer.from(isolated).toString("base64")}`)).default({
    on: (name, handler) => hooks.set(name, handler),
    registerTool: (tool) => tools.set(tool.name, tool),
  });
  t.after(() => hooks.get("session_shutdown")({}, context));
  const notify = (message) => tools.get("amesh_notify_peer").execute("n", { peer_name: "worker", message, cross_circle: true });
  await t.test("notify preserves its address, identity, authorization and response", async () => {
    assert.deepEqual(JSON.parse((await notify("--ok")).content[0].text), { ok: true, id: "n1" });
    const pin = JSON.parse(source.match(/^const peerId = (.+);$/m)[1]);
    assert.deepEqual(requests.at(-1), ["/notify", `Bearer ${process.env.AMESH_TOKEN}`,
      { from_peer: pin || process.env.AMESH_PEER_ID || "amesh-cli", to_peer: "worker", message: "--ok", cross_circle: true }]);
  });
  await t.test("notify surfaces rejection and never repeats an uncertain write", async () => {
    const before = ports.length;
    await assert.rejects(notify("denied"), /cross-circle denied/);
    await assert.rejects(notify("lost"), /outcome unknown/);
    await assert.rejects(notify("lost"), /outcome unknown/);
    /* the first was lost on the connection that was open already, the second on one of its own */
    const used = ports.slice(before);
    assert.deepEqual(used, [used[0], used[0], used[2]]);
  });
  await t.test("notify says so when no connection opened, so nothing was sent", async (t) => {
    const reachable = process.env.AMESH_BIND;
    t.after(() => { process.env.AMESH_BIND = reachable; });
    process.env.AMESH_BIND = `127.0.0.1:${CLOSED}`;
    await assert.rejects(notify("nowhere"), /amesh daemon unreachable/);
    t.mock.method(Agent.prototype, "createConnection", NeverOpens);
    await assert.rejects(notify("nowhere"), /amesh daemon unreachable/);
  });
  await t.test("work reports the active session directly", async () => {
    await hooks.get("agent_start")({}, context);
    assert.deepEqual(requests.at(-1), ["/activity", `Bearer ${process.env.AMESH_TOKEN}`,
      { session_id: context.sessionManager.getSessionId(), state: "work", source: "pi-work", ends_wait: false }]);
  });
});
await test("the ask tool forwards watch and deadline flags", async () => {
  const ask = JSON.parse(
    (
      await defs.amesh_ask.execute("ask-watch-flags", {
        peer_name: peerId,
        query: "watch flags",
        watch: false,
        deadline_seconds: 3600,
      })
    ).content[0].text,
  );
  assert.equal(ask.ok, true, JSON.stringify(ask));
  /* a deadline arms a watch even so. On a slow machine its notices would come later, among the
  messages that the tests below count */
  execFileSync(executable, ["peer", "ack", ask.correlation_id]);
  const badDeadline = await defs.amesh_ask
    .execute("ask-watch-bad-deadline", {
      peer_name: peerId,
      query: "bad deadline",
      deadline_seconds: "30x",
    })
    .then(() => null, (error) => error);
  assert.match(
    String(badDeadline),
    /--deadline-seconds requires an unsigned integer/,
    "a bad deadline reaches the CLI's validation",
  );
  const badWatch = await defs.amesh_ask
    .execute("ask-watch-bad-watch", {
      peer_name: peerId,
      query: "bad watch",
      watch: "maybe",
    })
    .then(() => null, (error) => error);
  assert.match(
    String(badWatch),
    /--watch requires true or false/,
    "a bad watch reaches the CLI's validation",
  );
});
await test("knowledge tools round-trip against the daemon", async () => {
  const call = async (name, params) => {
    const result = await defs[name].execute("knowledge-round-trip", params);
    return JSON.parse(result.content[0].text);
  };
  const published = await call("amesh_knowledge_publish", {
    title: "pi tool round trip",
    body: "the four knowledge tools reach the hub",
    applies_to: "tests/pi_hook.mjs",
    evidence: "node harness against a running daemon",
  });
  assert.equal(published.ok, true, JSON.stringify(published));
  const id = published.knowledge.id;
  assert.equal(published.knowledge.status, "active");
  assert.equal(published.knowledge.publisher_peer, peerId);
  assert.equal(published.knowledge.title, "pi tool round trip");
  assert.equal(published.knowledge.body, undefined, "a publish does not repeat what pi just sent");
  assert.equal(published.knowledge.applies_to, "tests/pi_hook.mjs");
  const found = await call("amesh_knowledge_search", { query: "round trip" });
  assert.equal(found.items[0].id, id, JSON.stringify(found));
  assert.equal(found.items[0].status, "active");
  const got = await call("amesh_knowledge_get", { id: id.slice(0, 11) });
  assert.equal(got.knowledge.id, id);
  assert.equal(got.knowledge.title, "pi tool round trip");
  assert.equal(got.knowledge.body, "the four knowledge tools reach the hub");
  assert.equal(got.knowledge.applies_to, "tests/pi_hook.mjs");
  assert.equal(got.knowledge.evidence, "node harness against a running daemon");
  const revoked = await call("amesh_knowledge_revoke", { id, reason: "harness done" });
  assert.equal(revoked.ok, true);
  assert.equal(revoked.id, id);
  const after = await call("amesh_knowledge_search", { query: "round trip" });
  assert.deepEqual(after.items, [], "a revoked entry leaves search");
  const withdrawn = await call("amesh_knowledge_get", { id });
  assert.equal(withdrawn.knowledge.status, "revoked");
  assert.equal(withdrawn.knowledge.revoked_by_peer, peerId);
  const bad = await defs.amesh_knowledge_search.execute("too-many-words", {
    query: "one two three four five six seven eight nine",
  }).then(() => null, (error) => error);
  assert.match(String(bad), /8 terms/, "a rejected query is an error, never an empty list");
  /* a query that looks like a flag must reach the hub as a term instead of being parsed */
  const flagged = await call("amesh_knowledge_search", { query: "--timeout" });
  assert.ok(Array.isArray(flagged.items), JSON.stringify(flagged));
  /* and so must a body that starts with -- */
  const dashed = await call("amesh_knowledge_publish", {
    title: "dash body",
    body: "-- keep\nnotes",
    applies_to: "tests/pi_hook.mjs",
    evidence: "node harness against a running daemon",
  });
  assert.equal(dashed.ok, true, JSON.stringify(dashed));
  const kept = await call("amesh_knowledge_get", { id: dashed.knowledge.id });
  assert.equal(kept.knowledge.body, "-- keep\nnotes");
});
await handlers.get("before_agent_start")({}, context);
assert.equal(messages.length, 1);
await test("a prompt tells the hub which model pi runs now", async () => {
  await handlers.get("before_agent_start")({}, { ...context, model: { provider: "p", id: "vendor/m-1" } });
  const response = await fetch(`http://${process.env.AMESH_BIND}/peers`, {
    headers: { authorization: `Bearer ${process.env.AMESH_TOKEN}` },
  });
  const row = (await response.json()).find((peer) => peer.peer_id === peerId);
  assert.equal(row.model, "vendor/m-1");
});
const promptAsk = JSON.parse(execFileSync(executable, ["peer", "ask", peerId, "pi-event-check", "--watch", "false"], { encoding: "utf8" }));
await test("prompt Inbox waits for settled and pending asks are not redelivered", async () => {
  await handlers.get("before_agent_start")({}, context);
  await handlers.get("agent_end")({}, context);
  assert.equal(messages.length, 1);
  assert.equal(userMsgs.length, 0, "prompt and end must only enqueue Inbox");
  await handlers.get("agent_settled")({}, context);
  assert.equal(userMsgs.length, 1, "settled must deliver the claimed Inbox");
  assert.match(userMsgs[0].content, /pi-event-check/);
  assert.ok(userMsgs[0].content.includes(promptAsk.correlation_id));
  await handlers.get("before_agent_start")({}, context);
  await handlers.get("agent_end")({}, context);
  await handlers.get("agent_settled")({}, context);
  assert.equal(userMsgs.length, 1, "an open ask ledger entry is not a new event");
});
await test("a settled agent reports idle when pi still says so a second later", async (t) => {
  execFileSync(executable, ["jobs", "create", "pi-activity", "--from-peer", peerId]);
  const activity = async () => {
    const response = await fetch(`http://${process.env.AMESH_BIND}/snapshot`, {
      headers: { authorization: `Bearer ${process.env.AMESH_TOKEN}` },
    });
    const snapshot = await response.json();
    return snapshot.peers.find((peer) => peer.peer_id === peerId)?.activity?.state;
  };
  const reaches = async (want) => {
    await waitUntil(async () => (await activity()) === want);
    return activity();
  };
  const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
  /* a fresh instance per scenario: the earlier tests leave the shared one mid-run. Each holds
  its log owner child and its idle check until session_shutdown, and either keeps node alive,
  so every instance is shut down whether or not the scenario passes */
  let idleIndex = 0;
  const instances = [];
  t.after(async () => {
    for (const call of instances) {
      await call("session_shutdown");
    }
  });
  const instance = async (bin) => {
    process.env.PI_CODING_AGENT_DIR = join(cwd, `pi-idle-owner-${++idleIndex}`);
    await UseAgentDir(process.env.PI_CODING_AGENT_DIR);
    const text = source.split(JSON.stringify(executable)).join(JSON.stringify(bin));
    assert.ok(text.includes(`const agentDir = ${JSON.stringify(process.env.PI_CODING_AGENT_DIR)};`), "each idle instance owns its log directory");
    if (bin !== executable) {
      assert.notEqual(text, source, "the extension names its executable as a JSON string");
    }
    const Hooks = Tracked((await import(`data:text/javascript;base64,${Buffer.from(text).toString("base64")}`)).default);
    const on = new Map();
    Hooks({ on(event, handler) { on.set(event, handler); }, sendMessage() {}, sendUserMessage() {}, registerTool() {} });
    const call = (event, ctx = context, body = {}) => on.get(event)(body, ctx);
    instances.push(call);
    return call;
  };
  /* pi's own word on whether the agent streams or has prompts waiting */
  const busy = { ...context, isIdle: () => false, hasPendingMessages: () => false };
  const done = { ...context, isIdle: () => true, hasPendingMessages: () => false };
  const waiting = { ...context, isIdle: () => true, hasPendingMessages: () => true };
  /* The previous test armed an idle report for this same session. */
  await handlers.get("before_agent_start")({}, busy);
  const { existsSync, readFileSync, rmSync } = await import("node:fs");
  const real = JSON.stringify(executable);
  const wrapper = (name, body, windowsBody) => WriteExecutable(
    `${cwd}/${name}`,
    `#!/bin/sh\n${body}\nexec ${real} "$@"\n`,
    NativeForward(windowsBody),
  );

  const live = await instance(executable);
  await live("before_agent_start");
  assert.equal(await activity(), "work");
  await live("agent_end");
  assert.equal(await activity(), "work", "agent_end can still have steers queued");
  await live("agent_settled", done);
  assert.equal(await reaches("idle"), "idle");
  await live("before_agent_start");
  await live("before_agent_start");
  await live("agent_settled", busy);
  await live("agent_settled", waiting);
  await sleep(1500);
  assert.equal(await activity(), "work", "a settle while pi streams or has prompts waiting is not idle");
  await live("agent_end");
  await live("agent_settled", done);
  assert.equal(await reaches("idle"), "idle", "idle once pi says so, however starts and ends paired");
  for (const [stopReason, state] of [["error", "wait"], ["stop", "idle"]]) {
    await live("before_agent_start");
    await live("message_end", done, { message: { role: "assistant", stopReason, errorMessage: "403" } });
    await live("agent_settled", done);
    assert.equal(await reaches(state), state, `a run whose last answer was ${stopReason}`);
  }

  /* measured on pi: its run flag is already down at agent_settled and a queued prompt starts
  a run right after, so isIdle() alone reads idle mid-work */
  const idles = `${cwd}/idle-reports`;
  const counted = await instance(wrapper("counting-amesh", `[ "$2" = idle ] && echo idle >> ${JSON.stringify(idles)}`,
    `if (args[1] === "idle") fs.appendFileSync(${JSON.stringify(idles)}, "idle\\n");`));
  await counted("before_agent_start");
  await counted("agent_settled", done);
  await counted("agent_start");
  await sleep(1500);
  assert.ok(!existsSync(idles) || readFileSync(idles, "utf8") === "", "a run that starts within the second cancels the idle report");
  assert.equal(await activity(), "work");
  await counted("agent_settled", done);
  assert.equal(await reaches("idle"), "idle");
  await counted("agent_start");
  assert.equal(await reaches("work"), "work", "a queued prompt's run, starting after the idle, reports work");

  /* the idle report is held back and leaves a mark when it has landed, so the order is
  checked after both reports, however slow the machine */
  const landed = `${cwd}/slow-idle-landed`;
  const late = await instance(
    wrapper("slow-amesh", `if [ "$2" = idle ]; then sleep 0.4; ${real} "$@"; s=$?; touch ${JSON.stringify(landed)}; exit $s; fi`,
      `if (args[1] === "idle") { sleep(400); const status = run(); fs.writeFileSync(${JSON.stringify(landed)}, ""); process.exit(status); }`),
  );
  await late("before_agent_start");
  await late("agent_end");
  await late("agent_settled", done);
  await sleep(1100);
  await late("before_agent_start");
  assert.ok(await waitUntil(() => existsSync(landed)), "the held idle report ran");
  assert.equal(await activity(), "work", "a slow idle report still lands before the next prompt's");

  /* a run that starts while the idle report is landing waits for it; a shutdown meanwhile
  ends the session, so the run must not touch the stopped session */
  for (const start of ["agent_start", "before_agent_start"]) {
    await t.test(`${start} stops after shutdown while idle is in flight`, async () => {
      const marker = suffix => `${cwd}/closing-${start}-${suffix}`;
      const started = marker("started");
      const release = marker("release");
      const released = marker("released");
      const after = marker("after");
      const closing = await instance(
        wrapper(`closing-${start}`,
          `if [ "$2" = idle ]; then
  touch ${JSON.stringify(started)}
  i=0
  while [ ! -f ${JSON.stringify(release)} ] && [ "$i" -lt 2400 ]; do sleep 0.05; i=$((i+1)); done
  [ -f ${JSON.stringify(release)} ] || exit 1
  touch ${JSON.stringify(released)}
else echo "$2" >> ${JSON.stringify(after)}; fi`,
          `if (args[1] === "idle") {
            fs.writeFileSync(${JSON.stringify(started)}, "");
            for (let i = 0; i < 2400 && !fs.existsSync(${JSON.stringify(release)}); i++) sleep(50);
            if (!fs.existsSync(${JSON.stringify(release)})) process.exit(1);
            fs.writeFileSync(${JSON.stringify(released)}, "");
          } else fs.appendFileSync(${JSON.stringify(after)}, args[1] + "\\n");`),
      );
      let closed = false;
      let sessionReads = 0;
      const guarded = {
        ...context,
        sessionManager: {
          ...context.sessionManager,
          getSessionId() {
            if (closed) sessionReads++;
            return context.sessionManager.getSessionId();
          },
        },
      };
      try {
        await closing("before_agent_start");
        await closing("agent_settled", done);
        assert.ok(await waitUntil(() => existsSync(started)), "the idle report is in flight");
        rmSync(after, { force: true });
        const run = closing(start, guarded);
        const shutdown = closing("session_shutdown");
        closed = true;
        await shutdown;
        writeFileSync(release, "");
        await run;
        assert.ok(existsSync(released), "the idle report passed the release barrier");
        assert.equal(sessionReads, 0, "the stopped session must not be read");
        assert.ok(!existsSync(after), `${start} reports nothing after the session shut down`);
      } finally {
        writeFileSync(release, "");
      }
    });
  }
});
execFileSync(executable, ["peer", "ack", promptAsk.correlation_id]);
await handlers.get("agent_settled")({}, context);
userMsgs.length = 0;
assert.equal(sockets.length, 1);
function fire(sock, body) {
  for (const fn of sock._l.message || []) {
    fn({ data: JSON.stringify(body) });
  }
}
function recvsOf(sock) {
  return (sock.sent || []).map((raw) => JSON.parse(raw)).filter((frame) => frame.type === "recv");
}
assert.equal(userMsgs.length, 0);
const opened = (sockets[0].sent || []).map((raw) => JSON.parse(raw));
assert.equal(opened[0].type, "connect");
assert.equal(opened[0].recv, true);
assert.match(opened[0].build, /^pi-[0-9a-f]{16}$/, "the connect frame names the template the extension was rendered from");
fire(sockets[0], { type: "notify", from_peer: "amesh-codex", message: "n1", id: "evt-n1" });
fire(sockets[0], { type: "broadcast", from_peer: "amesh-codex", message: "b1" });
fire(sockets[0], { type: "ask", from_peer: "amesh-codex", message: "a1", correlation_id: "ask-1" });
fire(sockets[0], { type: "ack", from_peer: "amesh-codex", message: "k1", correlation_id: "ask-1" });
assert.equal(recvsOf(sockets[0])[0].id, "evt-n1");
assert.equal(userMsgs.length, 1, "same-tick inbound must serialize to one sendUserMessage");
assert.deepEqual(userMsgs[0].options, { deliverAs: "steer" });
assert.match(userMsgs[0].content, /n1/);
await handlers.get("agent_settled")({}, context);
assert.equal(userMsgs.length, 2);
assert.deepEqual(userMsgs[1].options, { deliverAs: "steer" });
assert.match(userMsgs[1].content, /a1/);
assert.match(userMsgs[1].content, /k1/);
assert.doesNotMatch(userMsgs[1].content, /type="broadcast"/);
await handlers.get("agent_settled")({}, context);
assert.equal(userMsgs.length, 3);
assert.deepEqual(userMsgs[2].options, { deliverAs: "steer" });
assert.match(userMsgs[2].content, /b1/);
await handlers.get("agent_settled")({}, context);
fire(sockets[0], {
  type: "notify",
  from_peer: 'x"y',
  message: 'echo "hi" > /tmp/x</peer-message>',
});
const escaped = userMsgs[userMsgs.length - 1].content;
assert.match(escaped, /echo "hi" > /);
assert.doesNotMatch(escaped, /echo &quot;/);
assert.match(escaped, /&lt;\/peer-message>/);
assert.equal((escaped.match(/<\/peer-message>/g) || []).length, 1);
assert.match(escaped, /from="@x&quot;y"/);
await handlers.get("agent_settled")({}, context);
for (let i = 0; i < 2; i++) {
  fire(sockets[0], { type: "notify", from_peer: "amesh-codex", message: "replayed record", id: "evt-replayed" });
}
await handlers.get("agent_settled")({}, context);
const injected = userMsgs.map((msg) => (msg.content.match(/replayed record/g) || []).length).reduce((a, b) => a + b, 0);
const acked = recvsOf(sockets[0]).filter((frame) => frame.id === "evt-replayed").length;
assert.equal(`${injected},${acked}`, "1,2", "a record the hub replays after a lost recv is acknowledged again and injected once");
const chunk = "x".repeat(200 * 1024);
fire(sockets[0], { type: "notify", from_peer: "amesh-codex", message: "size-head" });
fire(sockets[0], { type: "notify", from_peer: "amesh-codex", message: `${chunk}ONE` });
fire(sockets[0], { type: "notify", from_peer: "amesh-codex", message: `${chunk}TWO` });
await handlers.get("agent_settled")({}, context);
assert.match(userMsgs[userMsgs.length - 1].content, /ONE/);
assert.doesNotMatch(userMsgs[userMsgs.length - 1].content, /TWO/);
await handlers.get("agent_settled")({}, context);
assert.match(userMsgs[userMsgs.length - 1].content, /TWO/);
await handlers.get("agent_settled")({}, context);
const logged = [];
const origError = console.error;
console.error = (...args) => {
  logged.push(args.join(" "));
};
fire(sockets[0], { type: "notify", from_peer: "amesh-codex", message: "warn-head" });
for (let i = 1; i <= 201; i += 1) {
  fire(sockets[0], { type: "notify", from_peer: "amesh-codex", message: `warn-${i}` });
}
const depthLogs = logged.filter((line) => line.includes("inbound queue depth"));
assert.equal(depthLogs.length, 1);
fire(sockets[0], { type: "notify", from_peer: "amesh-codex", message: "warn-extra" });
assert.equal(logged.filter((line) => line.includes("inbound queue depth")).length, 1);
console.error = origError;
await handlers.get("agent_settled")({}, context);
await handlers.get("agent_settled")({}, context);
failSend = true;
const beforeFail = userMsgs.length;
const failLogs = [];
const failError = console.error;
console.error = (...args) => {
  failLogs.push(args.join(" "));
};
fire(sockets[0], { type: "notify", from_peer: "amesh-codex", message: "r1-fail", id: "evt-r1" });
console.error = failError;
assert.equal(userMsgs.length, beforeFail);
assert.equal(failLogs.some((line) => line.includes("preflight")), true);
fire(sockets[0], { type: "notify", from_peer: "amesh-codex", message: "r1-ok", id: "evt-r1b" });
assert.ok(userMsgs.length > beforeFail, "sync sendUserMessage throw must release inflight");
assert.match(userMsgs[userMsgs.length - 1].content, /r1-fail/);
assert.match(userMsgs[userMsgs.length - 1].content, /r1-ok/);
await handlers.get("agent_settled")({}, context);
sockets[0].close();
assert.ok(await waitUntil(() => sockets.length >= 2), "websocket reconnects after close");
const afterRetry = sockets.length;
await handlers.get("session_shutdown")({}, context);
for (const sock of sockets) {
  assert.equal(sock.readyState, 3, "Drop must close every socket");
}
const afterShutdown = userMsgs.length;
const recvsBeforeDead = sockets.flatMap((sock) => recvsOf(sock)).map((frame) => frame.id);
for (const sock of sockets) {
  fire(sock, { type: "notify", from_peer: "amesh-codex", message: "after-shutdown", id: "evt-dead" });
}
assert.equal(userMsgs.length, afterShutdown, "shutdown instance must not inject on a leftover socket");
assert.deepEqual(
  sockets.flatMap((sock) => recvsOf(sock)).map((frame) => frame.id),
  recvsBeforeDead,
);
assert.ok(!recvsBeforeDead.includes("evt-dead"));
await new Promise((resolve) => setTimeout(resolve, 1100));
assert.equal(sockets.length, afterRetry, "shutdown must cancel reconnect");
console.log("Pi session_start, before_agent_start and agent_end passed against the daemon");
if (daemonOnly) {
  test = (name, body) => nodeTest(name, { skip: true }, body);
}

const primer = { type: "custom_message", ...messages[0].message };
const oldRules = { ...primer, content: `${primer.content}\nOld rules.` };
const oldPeer = { ...primer, content: primer.content.replace(peerId, "previous-peer") };
const oldCircle = { ...primer, content: primer.content.replace(/in circle [^.]+/, "in circle previous-circle") };
const unrelated = { ...primer, customType: "another-extension", content: `${primer.content}\nOther extension.` };
const compaction = { type: "compaction", summary: "Earlier conversation summarized." };
for (const [name, reason, entries, expected, history = entries] of [
  ["reopen keeps an identical primer", "startup", [primer], 0],
  ["resume keeps an identical primer", "resume", [primer], 0],
  ["reload keeps an identical primer", "reload", [primer], 0],
  ["retained compaction tail keeps its primer", "startup", [compaction, primer], 0, [primer, compaction]],
  ["latest matching primer wins over older rules and other extensions", "reload", [oldRules, primer, unrelated], 0],
  ["new session receives a primer", "new", [], 1],
  ["summarized-away primer is restored", "startup", [compaction], 1, [primer, compaction]],
  ["primer on another branch does not suppress injection", "fork", [], 1, [primer]],
  ["peer change refreshes the primer", "resume", [oldPeer], 1],
  ["circle change refreshes the primer", "resume", [oldCircle], 1],
  ["rule change refreshes the primer", "reload", [oldRules], 1],
  ["latest changed primer wins over an older match", "reload", [primer, oldRules], 1],
]) {
  await test(name, async () => {
    const freshHandlers = new Map();
    const freshMessages = [];
    const freshSockets = [];
    socketSink = freshSockets;
    AmeshHooks({
      on(event, handler) { freshHandlers.set(event, handler); },
      sendMessage(message) { freshMessages.push(message); },
      sendUserMessage() {},
      registerTool() {},
    });
    const freshContext = {
      cwd,
      sessionManager: {
        getSessionId: context.sessionManager.getSessionId,
        getEntries: () => history,
        getBranch: () => entries.includes(compaction) ? history : entries,
        buildContextEntries: () => entries,
      },
    };
    try {
      await freshHandlers.get("session_start")({ reason }, freshContext);
      await waitCount(freshSockets, 1);
      assert.equal(freshSockets.length, 1, "fresh instances must still connect");
      const connect = JSON.parse(freshSockets[0].sent[0]);
      assert.equal(connect.peer_id, peerId, "registration must retain the session identity");
      assert.equal(freshMessages.length, expected, "number of newly persisted primers");
      if (expected) {
        assert.deepEqual(freshMessages[0], messages[0].message);
      }
    } finally {
      await freshHandlers.get("session_shutdown")({}, freshContext);
    }
  });
}

let inboxSessionIndex = 0;
function RegisterInboxSession(directory, sessionId) {
  const input = JSON.stringify({ cwd: directory, session_id: sessionId });
  /* A transport failure can leave stdout empty even after the hub registered this session. */
  for (let attempt = 0; attempt < 2; attempt++) {
    const output = execFileSync(executable, ["hook", "session", "--backend=pi"], { input, encoding: "utf8" });
    if (output) return JSON.parse(output);
  }
  assert.fail(`hook session returned no registration for ${sessionId} in ${directory} after two attempts`);
}

function InboxSession() {
  const entries = [];
  const sessionId = `pi-inbox-${++inboxSessionIndex}`;
  const sessionManager = NativeSessionManager ? NativeSessionManager.inMemory(cwd) : {
    getSessionId: () => sessionId,
    buildContextEntries: () => entries,
    appendCustomMessageEntry(customType, content, display) {
      entries.push({ type: "custom_message", customType, content, display });
    },
  };
  const ctx = { cwd, sessionManager };
  const registered = RegisterInboxSession(cwd, sessionManager.getSessionId());
  return { ctx, id: registered.peer_id, primer: registered.context };
}

function InboxInstance(state, failPrimer = false, hooks = ExtensionFactory) {
  const handlers = new Map();
  const primers = [];
  const users = [];
  const order = [];
  const sockets = [];
  let failUser = false;
  socketSink = sockets;
  Tracked(hooks)({
    on(event, handler) { handlers.set(event, handler); },
    sendMessage(message) {
      if (failPrimer) {
        failPrimer = false;
        throw new Error("primer-write-fault");
      }
      primers.push(message);
      order.push("primer");
      state.ctx.sessionManager.appendCustomMessageEntry(message.customType, message.content, message.display);
    },
    sendUserMessage(content, options) {
      if (failUser) {
        failUser = false;
        throw new Error("user-write-fault");
      }
      users.push({ content, options });
      order.push("user");
    },
    registerTool() {},
  });
  return { handlers, primers, users, order, sockets, failNextUser() { failUser = true; } };
}

async function PinnedInbox(state, installed = source) {
  const pinned = installed.replace(/^const peerId = .*;$/m, `const peerId = ${JSON.stringify(state.id)};`);
  const { default: hooks } = await import(`data:text/javascript;base64,${Buffer.from(pinned).toString("base64")}`);
  return InboxInstance(state, false, hooks);
}

function SendInbox(state, command, message) {
  /* a watched ask that a slow test leaves open puts the hub's own reminder into the Inbox */
  const unwatched = command === "ask" ? ["--watch", "false"] : [];
  return JSON.parse(execFileSync(executable,
    ["peer", command, state.id, message, "--from-peer", peerId, ...unwatched], { encoding: "utf8" }));
}

await test("a replacement without a session keeps the queued messages", async () => {
  const state = InboxSession();
  const instance = InboxInstance(state);
  try {
    await instance.handlers.get("session_start")({}, state.ctx);
    await waitCount(instance.sockets, 1);
    const socket = instance.sockets[0];
    fire(socket, { type: "notify", message: "already accepted" });
    fire(socket, { type: "ask", message: "old queued ask", correlation_id: "old-ask" });
    fire(socket, { type: "notify", message: "old queued notify" });
    assert.equal(instance.users.length, 1);
    fire(socket, { ...wsFrames.replaced, peer_id: state.id });
    fire(socket, { type: "notify", message: "new session message" });
    await instance.handlers.get("agent_settled")({}, state.ctx);
    assert.equal(instance.users.length, 2, "a replacement that names no session discards nothing");
    assert.match(instance.users[1].content, /old queued ask/);
    assert.match(instance.users[1].content, /old queued notify/);
    assert.match(instance.users[1].content, /new session message/);
  } finally {
    await instance.handlers.get("session_shutdown")({}, state.ctx);
  }
});

await test("reconnect keeps the new session's HTTP inbox", async () => {
  const a = InboxSession();
  const b = InboxSession();
  const instance = await PinnedInbox(a);
  try {
    await instance.handlers.get("session_start")({}, a.ctx);
    await waitCount(instance.sockets, 1);
    fire(instance.sockets[0], { type: "connected", session_id: a.ctx.sessionManager.getSessionId() });
    fire(instance.sockets[0], { type: "notify", message: "A accepted", id: "accept-a" });
    fire(instance.sockets[0], { type: "notify", message: "A queued", id: "queued-a" });
    instance.sockets[0].close();
    execFileSync(executable, ["hook", "session", "--backend=pi", "--peer-id", a.id], {
      input: JSON.stringify({ cwd, session_id: b.ctx.sessionManager.getSessionId() }),
    });
    SendInbox(a, "notify", "B HTTP inbox");
    await instance.handlers.get("session_start")({}, b.ctx);
    /* Let A's scheduled idle check run before B receives its socket greeting. */
    await new Promise((resolve) => setTimeout(resolve, 1100));
    await waitCount(instance.sockets, 2);
    fire(instance.sockets[1], { type: "connected", session_id: b.ctx.sessionManager.getSessionId() });
    await instance.handlers.get("agent_settled")({}, b.ctx);
    assert.equal(instance.users.length, 2);
    assert.match(instance.users[1].content, /B HTTP inbox/);
    assert.doesNotMatch(instance.users[1].content, /A queued/);
  } finally {
    await instance.handlers.get("session_shutdown")({}, b.ctx);
  }
});

await test("a session change cancels idle checks with a shared session manager", async () => {
  const a = InboxSession();
  const instance = await PinnedInbox(a);
  let session = a.ctx.sessionManager.getSessionId();
  const sessionManager = { getSessionId: () => session };
  let oldChecks = 0;
  const old = { ...a.ctx, sessionManager, isIdle() { oldChecks += 1; return true; } };
  const next = { cwd: join(cwd, "next-idle-session"), sessionManager };
  mkdirSync(next.cwd, { recursive: true });
  try {
    await instance.handlers.get("session_start")({}, old);
    instance.handlers.get("agent_settled")({}, old);
    session += "-next";
    await instance.handlers.get("session_start")({}, next);
    await new Promise((resolve) => setTimeout(resolve, 1100));
    assert.equal(oldChecks, 0, "the old cwd must not supply the new session's idle state");
  } finally {
    await instance.handlers.get("session_shutdown")({}, next);
  }
});

await test("a delayed old frame cannot enter the new local session", async () => {
  const a = InboxSession();
  const b = InboxSession();
  const instance = await PinnedInbox(a);
  try {
    await instance.handlers.get("session_start")({}, a.ctx);
    await waitCount(instance.sockets, 1);
    const socket = instance.sockets[0];
    fire(socket, { type: "connected", session_id: a.ctx.sessionManager.getSessionId() });
    const starting = instance.handlers.get("session_start")({}, b.ctx);
    fire(socket, { type: "notify", message: "A during startup", id: "startup-a" });
    const duringStartup = instance.users.length;
    await starting;
    assert.equal(duringStartup, 0);
    fire(socket, { type: "notify", message: "A in transit", id: "late-a" });
    assert.equal(instance.users.length, 0);
    fire(socket, { type: "replaced", session_id: b.ctx.sessionManager.getSessionId() });
    fire(socket, { type: "notify", message: "B current", id: "current-b" });
    assert.equal(instance.users.length, 1);
    assert.match(instance.users[0].content, /B current/);
  } finally {
    await instance.handlers.get("session_shutdown")({}, b.ctx);
  }
});

for (const kind of ["connected", "bound"]) {
  await test(`an unbound queue waits for ${kind} and is then delivered`, async () => {
    process.env.PI_CODING_AGENT_DIR = join(cwd, `.pi-agent-unbound-${kind}`);
    mkdirSync(process.env.PI_CODING_AGENT_DIR, { recursive: true });
    await UseAgentDir(process.env.PI_CODING_AGENT_DIR);
    const state = InboxSession();
    const instance = await PinnedInbox(state);
    try {
      await instance.handlers.get("session_start")({}, state.ctx);
      await waitCount(instance.sockets, 1);
      let socket = instance.sockets[0];
      const session = state.ctx.sessionManager.getSessionId();
      const connect = JSON.parse(socket.sent[0]);
      assert.equal(connect.recv, true);
      assert.equal(connect.mark_replay, true);
      fire(socket, { ...wsFrames.connected, session_id: session });
      fire(socket, { type: "notify", message: "in flight" });
      fire(socket, { ...wsFrames.connected, session_id: "" });
      fire(socket, { ...wsFrames.ask, replay: false });
      assert.deepEqual(recvsOf(socket).map((frame) => frame.id), [wsFrames.ask.id]);
      assert.ok(existsSync(InboxLogFile(process.env.PI_CODING_AGENT_DIR, state.id)), "the log belongs to this instance");
      await instance.handlers.get("agent_settled")({}, state.ctx);
      assert.equal(instance.users.length, 1, "unbound messages must wait");
      if (kind === "connected") {
        socket.close();
        await waitCount(instance.sockets, 2);
        socket = instance.sockets[1];
      }
      fire(socket, { ...wsFrames[kind], session_id: session });
      assert.equal(instance.users.length, 2, "binding must flush the retained message");
      assert.ok(instance.users[1].content.includes(wsFrames.ask.text));
      const received = recvsOf(socket).length;
      fire(socket, { ...wsFrames.ask, replay: true });
      assert.equal(recvsOf(socket).length, received + 1, "the replay is acknowledged again");
      assert.equal(instance.users.length, 2, "the replay does not inject the ask again");
    } finally {
      await instance.handlers.get("session_shutdown")({}, state.ctx);
    }
  });
}

await test("a legacy greeting clears the previous inbound session", async () => {
  const a = InboxSession();
  const b = InboxSession();
  const instance = await PinnedInbox(a);
  try {
    await instance.handlers.get("session_start")({}, a.ctx);
    await waitCount(instance.sockets, 1);
    fire(instance.sockets[0], { type: "connected", session_id: a.ctx.sessionManager.getSessionId() });
    await instance.handlers.get("session_start")({}, b.ctx);
    instance.sockets[0].close();
    await waitCount(instance.sockets, 2);
    fire(instance.sockets[1], { type: "connected" });
    fire(instance.sockets[1], { type: "notify", message: "B legacy message", id: "legacy-b" });
    assert.equal(instance.users.length, 1, "the legacy message must reach the current session");
    assert.match(instance.users[0].content, /B legacy message/);
  } finally {
    await instance.handlers.get("session_shutdown")({}, b.ctx);
  }
});

await test("replacement keeps a new session's earlier HTTP inbox", async () => {
  const a = InboxSession();
  const b = InboxSession();
  const instance = await PinnedInbox(a);
  try {
    await instance.handlers.get("session_start")({}, a.ctx);
    await waitCount(instance.sockets, 1);
    const socket = instance.sockets[0];
    fire(socket, { type: "connected", session_id: a.ctx.sessionManager.getSessionId() });
    fire(socket, { type: "notify", message: "A in flight" });
    fire(socket, { type: "notify", message: "A stale pending" });
    execFileSync(executable, ["hook", "session", "--backend=pi", "--peer-id", a.id], {
      input: JSON.stringify({ cwd, session_id: b.ctx.sessionManager.getSessionId() }),
    });
    SendInbox(a, "notify", "B HTTP before replacement");
    await instance.handlers.get("session_start")({}, b.ctx);
    fire(socket, { type: "replaced", session_id: b.ctx.sessionManager.getSessionId() });
    await instance.handlers.get("agent_settled")({}, b.ctx);
    assert.equal(instance.users.length, 2);
    assert.match(instance.users[1].content, /B HTTP before replacement/);
    assert.doesNotMatch(instance.users[1].content, /A stale pending/);
  } finally {
    await instance.handlers.get("session_shutdown")({}, b.ctx);
  }
});

await test("a local session switch leaves an unbound queue to the hub's binding", async () => {
  const a = InboxSession();
  const b = InboxSession();
  const instance = await PinnedInbox(a);
  try {
    await instance.handlers.get("session_start")({}, a.ctx);
    await waitCount(instance.sockets, 1);
    const socket = instance.sockets[0];
    fire(socket, { type: "connected", session_id: a.ctx.sessionManager.getSessionId() });
    fire(socket, { type: "notify", message: "A in flight" });
    fire(socket, { type: "connected", session_id: "" });
    fire(socket, { type: "notify", message: "old unbound message" });
    await instance.handlers.get("session_start")({}, b.ctx);
    fire(socket, { type: "bound", session_id: b.ctx.sessionManager.getSessionId() });
    await instance.handlers.get("agent_settled")({}, b.ctx);
    assert.equal(instance.users.length, 2, "the hub's binding delivers the unbound message");
    assert.match(instance.users[1].content, /old unbound message/);
    assert.doesNotMatch(instance.users[1].content, /A in flight/, "A's record never enters B");
  } finally {
    await instance.handlers.get("session_shutdown")({}, b.ctx);
  }
});

await test("an unbound queue claimed for another session waits for that local session", async () => {
  const a = InboxSession();
  const b = InboxSession();
  const instance = await PinnedInbox(a);
  try {
    await instance.handlers.get("session_start")({}, a.ctx);
    await waitCount(instance.sockets, 1);
    const socket = instance.sockets[0];
    fire(socket, { type: "connected", session_id: a.ctx.sessionManager.getSessionId() });
    fire(socket, { type: "notify", message: "A in flight" });
    fire(socket, { type: "connected", session_id: "" });
    fire(socket, { type: "notify", message: "message for the next owner" });
    fire(socket, { type: "bound", session_id: b.ctx.sessionManager.getSessionId() });
    await instance.handlers.get("agent_settled")({}, a.ctx);
    assert.equal(instance.users.length, 1, "B's message must not enter A");
    await instance.handlers.get("session_start")({}, b.ctx);
    assert.equal(instance.users.length, 2);
    assert.match(instance.users[1].content, /message for the next owner/);
  } finally {
    await instance.handlers.get("session_shutdown")({}, b.ctx);
  }
});

await test("a failed injection keeps its session across reconnect", async () => {
  const state = InboxSession();
  const instance = InboxInstance(state);
  try {
    await instance.handlers.get("session_start")({}, state.ctx);
    await waitCount(instance.sockets, 1);
    const session = state.ctx.sessionManager.getSessionId();
    fire(instance.sockets[0], { type: "connected", session_id: session });
    instance.failNextUser();
    fire(instance.sockets[0], { type: "notify", message: "same session retry" });
    assert.equal(instance.users.length, 0);
    instance.sockets[0].close();
    await waitCount(instance.sockets, 2);
    fire(instance.sockets[1], { type: "connected", session_id: session });
    await instance.handlers.get("agent_settled")({}, state.ctx);
    assert.equal(instance.users.length, 1);
    assert.match(instance.users[0].content, /same session retry/);
  } finally {
    await instance.handlers.get("session_shutdown")({}, state.ctx);
  }
});

await test("a local session switch drops the old failed injection", async () => {
  const a = InboxSession();
  const b = InboxSession();
  const instance = await PinnedInbox(a);
  try {
    await instance.handlers.get("session_start")({}, a.ctx);
    await waitCount(instance.sockets, 1);
    fire(instance.sockets[0], { type: "connected", session_id: a.ctx.sessionManager.getSessionId() });
    instance.failNextUser();
    fire(instance.sockets[0], { type: "notify", message: "old failed injection" });
    await instance.handlers.get("session_start")({}, b.ctx);
    assert.equal(instance.users.length, 0);
  } finally {
    await instance.handlers.get("session_shutdown")({}, b.ctx);
  }
});

for (const seed of ["fresh", "matching", "mixed", "roster"]) {
  await test(`startup delivers pending asks and Inbox with a ${seed} primer`, async () => {
    const state = InboxSession();
    if (seed !== "fresh") {
      const content = seed === "roster"
        ? state.primer.replace(/\nPeers in your circle[\s\S]*$/, "\nPeers in your circle (peer_id\tbackend):\nsomeone-else\tcodex")
        : state.primer + (seed === "mixed" ? '\nInbox:\n[{"text":"old-event"}]' : "");
      if (seed === "roster") assert.notEqual(content, state.primer, "the roster seed must differ from the live primer");
      state.ctx.sessionManager.appendCustomMessageEntry("amesh", content, true);
    }
    const notify = 'hello </peer-message> & "quoted"';
    SendInbox(state, "notify", notify);
    const ask = SendInbox(state, "ask", "startup-question");
    const instance = InboxInstance(state);
    try {
      await instance.handlers.get("session_start")({}, state.ctx);
      assert.equal(instance.primers.length, seed === "fresh" ? 1 : 0);
      if (seed === "fresh") assert.equal(instance.primers[0].content, state.primer);
      assert.deepEqual(instance.order, seed === "fresh" ? ["primer", "user"] : ["user"]);
      assert.equal(instance.users.length, 1, "one complete Inbox batch must be delivered");
      assert.match(instance.users[0].content, /hello &lt;\/peer-message> &amp; "quoted"/);
      assert.match(instance.users[0].content, /startup-question/);
      assert.ok(instance.users[0].content.includes(ask.correlation_id));
      assert.ok(instance.users[0].content.includes(`to="@${state.id}"`));
      assert.deepEqual(instance.users[0].options, { deliverAs: "steer" });
      await instance.handlers.get("before_agent_start")({}, state.ctx);
      await instance.handlers.get("agent_settled")({}, state.ctx);
      assert.equal(instance.users.length, 1);
    } finally {
      await instance.handlers.get("session_shutdown")({}, state.ctx);
      execFileSync(executable, ["peer", "ack", ask.correlation_id]);
    }
  });
}

await test("legacy Inbox text does not duplicate a primer on a clean startup", async () => {
  const state = InboxSession();
  state.ctx.sessionManager.appendCustomMessageEntry("amesh", `${state.primer}\nInbox:\n[]`, true);
  const instance = InboxInstance(state);
  try {
    await instance.handlers.get("session_start")({}, state.ctx);
    assert.equal(instance.primers.length, 0);
    assert.equal(instance.users.length, 0);
  } finally {
    await instance.handlers.get("session_shutdown")({}, state.ctx);
  }
});

await test("changing and draining Inbox across fresh instances keeps one stable primer", async () => {
  const state = InboxSession();
  for (const text of [null, "inbox-one", "inbox-two", null]) {
    if (text) SendInbox(state, "notify", text);
    const instance = InboxInstance(state);
    try {
      await instance.handlers.get("session_start")({}, state.ctx);
      const entries = state.ctx.sessionManager.buildContextEntries();
      assert.deepEqual(entries.filter((entry) => entry.customType === "amesh").map((entry) => entry.content), [state.primer]);
      assert.equal(instance.users.length, text ? 1 : 0);
      if (text) assert.ok(instance.users[0].content.includes(text));
    } finally {
      await instance.handlers.get("session_shutdown")({}, state.ctx);
    }
  }
});

for (const event of ["before_agent_start", "agent_end"]) {
  await test(`${event} delivers claimed Inbox only after settled`, async () => {
    const state = InboxSession();
    const instance = InboxInstance(state);
    let ask;
    try {
      await instance.handlers.get("session_start")({}, state.ctx);
      ask = SendInbox(state, "ask", `${event}-question`);
      SendInbox(state, "notify", `${event}-notify`);
      await instance.handlers.get(event)({}, state.ctx);
      assert.equal(instance.users.length, 0);
      await instance.handlers.get("agent_settled")({}, state.ctx);
      assert.equal(instance.users.length, 1);
      assert.ok(instance.users[0].content.includes(`${event}-question`));
      assert.ok(instance.users[0].content.includes(`${event}-notify`));
      assert.equal(instance.primers.length, 1);
      await instance.handlers.get(event)({}, state.ctx);
      await instance.handlers.get("agent_settled")({}, state.ctx);
      assert.equal(instance.users.length, 1, "pending ledger must not redeliver an ask");
    } finally {
      await instance.handlers.get("session_shutdown")({}, state.ctx);
      if (ask) execFileSync(executable, ["peer", "ack", ask.correlation_id]);
    }
  });
}

await test("same-instance session_start consumes Inbox after intro was sent", async () => {
  const state = InboxSession();
  const instance = InboxInstance(state);
  try {
    await instance.handlers.get("session_start")({}, state.ctx);
    SendInbox(state, "notify", "second-start");
    await instance.handlers.get("session_start")({}, state.ctx);
    assert.equal(instance.primers.length, 1);
    assert.equal(instance.users.length, 1);
    assert.match(instance.users[0].content, /second-start/);
    await instance.handlers.get("agent_settled")({}, state.ctx);
    await instance.handlers.get("session_start")({}, state.ctx);
    assert.equal(instance.users.length, 1);
  } finally {
    await instance.handlers.get("session_shutdown")({}, state.ctx);
  }
});

await test("HTTP Inbox batches preserve notify-before-broadcast priority", async () => {
  const state = InboxSession();
  execFileSync(executable, ["peer", "broadcast", "inbox-broadcast", "--from-peer", peerId]);
  SendInbox(state, "notify", "inbox-priority");
  const instance = InboxInstance(state);
  try {
    await instance.handlers.get("session_start")({}, state.ctx);
    assert.equal(instance.primers[0].content, state.primer);
    assert.equal(instance.users.length, 1);
    assert.match(instance.users[0].content, /inbox-priority/);
    assert.doesNotMatch(instance.users[0].content, /inbox-broadcast/);
    assert.deepEqual(instance.users[0].options, { deliverAs: "steer" });
    await instance.handlers.get("agent_settled")({}, state.ctx);
    assert.equal(instance.users.length, 2);
    assert.match(instance.users[1].content, /inbox-broadcast/);
    assert.deepEqual(instance.users[1].options, { deliverAs: "steer" });
  } finally {
    await instance.handlers.get("session_shutdown")({}, state.ctx);
  }
});

await test("HTTP Inbox delivers ack replies with their correlation ID", async () => {
  const state = InboxSession();
  const ask = JSON.parse(execFileSync(executable, ["peer", "ask", peerId, "reply-question", "--from-peer", state.id, "--watch", "false"], { encoding: "utf8" }));
  execFileSync(executable, ["peer", "ack", ask.correlation_id, "--message", "inbox-answer"]);
  const instance = InboxInstance(state);
  try {
    await instance.handlers.get("session_start")({}, state.ctx);
    assert.equal(instance.users.length, 1);
    assert.match(instance.users[0].content, /type="ack"/);
    assert.match(instance.users[0].content, /inbox-answer/);
    assert.ok(instance.users[0].content.includes(ask.correlation_id));
  } finally {
    await instance.handlers.get("session_shutdown")({}, state.ctx);
  }
});

for (const fault of ["session-hook", "context-lookup", "primer-write"]) {
  await test(`startup retains Inbox through ${fault} failure and retries once connected`, async () => {
    const state = InboxSession();
    const manager = state.ctx.sessionManager;
    const originalBuild = manager.buildContextEntries;
    if (fault === "context-lookup") manager.buildContextEntries = () => { throw new Error("context-lookup-fault"); };
    SendInbox(state, "notify", "retained-http-inbox");
    const failed = JSON.stringify(`${cwd}/session-hook-failed`);
    const flaky = WriteExecutable(`${cwd}/flaky-hook-amesh`,
      `#!/bin/sh\n[ "$2" = session ] && mkdir ${failed} 2>/dev/null && exit 1\nexec ${JSON.stringify(executable)} "$@"\n`,
      NativeForward(`if (args[1] === "session" && !fs.existsSync(${failed})) { fs.mkdirSync(${failed}); process.exit(1); }`));
    const instance = fault === "session-hook"
      ? await PinnedInbox(state, source.split(JSON.stringify(executable)).join(JSON.stringify(flaky)))
      : InboxInstance(state, fault === "primer-write");
    try {
      await instance.handlers.get("session_start")({}, state.ctx);
      assert.equal(instance.primers.length, 0);
      assert.equal(instance.users.length, 0, "startup must wait for a ready primer");
      await instance.handlers.get("agent_settled")({}, state.ctx);
      assert.equal(instance.users.length, 0, "settled must preserve the queued Inbox");
      await waitCount(instance.sockets, 1);
      assert.equal(instance.sockets.length, 1);
      fire(instance.sockets[0], { id: "early-ws", type: "notify", text: "retained-ws-inbox", from_peer: peerId });
      assert.equal(instance.users.length, 0, "WebSocket must also wait for the primer");
      manager.buildContextEntries = originalBuild;
      fire(instance.sockets[0], { type: "connected", session_id: manager.getSessionId() });
      await waitCount(instance.users, 1);
      assert.deepEqual(instance.order, ["primer", "user"]);
      assert.equal(instance.primers[0].content, state.primer);
      assert.match(instance.users[0].content, /retained-http-inbox/);
      assert.match(instance.users[0].content, /retained-ws-inbox/);
      await instance.handlers.get("agent_settled")({}, state.ctx);
      await instance.handlers.get("session_start")({}, state.ctx);
      assert.equal(instance.primers.length, 1);
      assert.equal(instance.users.length, 1);
    } finally {
      manager.buildContextEntries = originalBuild;
      await instance.handlers.get("session_shutdown")({}, state.ctx);
    }
  });
}

await test("startup delivers Inbox when the context query API is absent", async () => {
  const state = InboxSession();
  state.ctx.sessionManager.buildContextEntries = undefined;
  SendInbox(state, "notify", "legacy-context-api");
  const instance = InboxInstance(state);
  try {
    await instance.handlers.get("session_start")({}, state.ctx);
    assert.equal(instance.primers.length, 1);
    assert.equal(instance.primers[0].content, state.primer);
    assert.deepEqual(instance.order, ["primer", "user"]);
    assert.match(instance.users[0].content, /legacy-context-api/);
  } finally {
    await instance.handlers.get("session_shutdown")({}, state.ctx);
  }
});

await test("every connect reports activity again, so an ask to an idle pi reads not picked up", async () => {
  const state = InboxSession();
  let busy = false;
  const ctx = { ...state.ctx, isIdle: () => !busy, hasPendingMessages: () => false };
  const idle = { state: "idle", source: "pi-idle" };
  const work = { state: "work", source: "pi-work" };
  const real = [];
  const fake = globalThis.WebSocket;
  let held = false;
  globalThis.WebSocket = class extends NativeWebSocket {
    constructor(url) {
      if (held) throw new Error("connect-held");
      super(url);
      real.push(this);
    }
  };
  const view = async () => (await fetch(`http://${process.env.AMESH_BIND}/snapshot`, {
    headers: { authorization: `Bearer ${process.env.AMESH_TOKEN}` },
  })).json();
  const record = async () => {
    const found = (await view()).roster.find((peer) => peer.peer_id === state.id)?.activity;
    return found ? { state: found.state, source: found.source } : null;
  };
  const reaches = async (want) => {
    await waitUntil(async () => JSON.stringify(await record()) === JSON.stringify(want));
    return record();
  };
  /* the hub drops a closed socket's activity, as a restarted hub has none; the extension
  gets no new connection before that has been seen */
  const drop = async () => {
    held = true;
    real.at(-1).close();
    assert.equal(await reaches(null), null, "the hub forgets activity with the socket");
    held = false;
  };
  const instance = InboxInstance(state);
  let ask;
  try {
    await instance.handlers.get("session_start")({}, ctx);
    assert.deepEqual(await reaches(idle), idle, "the first connect reports an idle pi");
    await drop();
    assert.deepEqual(await reaches(idle), idle, "a reconnect reports idle again");
    busy = true;
    await drop();
    assert.deepEqual(await reaches(work), work, "a reconnect while pi runs reports work");
    busy = false;
    assert.deepEqual(await reaches(idle), idle, "then idle once pi is idle");
    /* the hub stamps whole seconds, and an ask opened in the idle report's second reads
    ask_still_open */
    await new Promise((resolve) => setTimeout(resolve, 1100));
    ask = SendInbox(state, "ask", "reconnect-question");
    let progress;
    await waitUntil(async () => {
      progress = (await view()).asks.find((row) => row.correlation_id === ask.correlation_id)?.state?.progress;
      return progress?.kind === "idle";
    });
    assert.deepEqual([progress?.kind, progress?.why], ["idle", "not_picked_up"], "an ask the idle pi leaves alone");
  } finally {
    await instance.handlers.get("session_shutdown")({}, ctx);
    globalThis.WebSocket = fake;
    if (ask) execFileSync(executable, ["peer", "ack", ask.correlation_id]);
  }
});

await test("every beat says pi's state again, so a lost report is made good", async (t) => {
  const state = InboxSession();
  let idle = false;
  let waiting = false;
  const ctx = { ...state.ctx, isIdle: () => idle, hasPendingMessages: () => waiting };
  let session = state.ctx.sessionManager.getSessionId();
  const said = [];
  const { request } = http;
  t.mock.method(http, "request", (options, done) => {
    const sent = request(options, done);
    const { end } = sent;
    sent.end = (text) => {
      if (options.path === "/activity") said.push(JSON.parse(text));
      return end.call(sent, text);
    };
    return sent;
  });
  const beat = () => {
    said.length = 0;
    Beat();
    return said.filter((body) => body.session_id === session);
  };
  const check = (state) => [{ session_id: session, state, source: "pi-check", check: true }];
  const instance = InboxInstance(state);
  try {
    await instance.handlers.get("session_start")({}, ctx);
    await waitCount(instance.sockets, 1);
    assert.deepEqual(beat(), check("work"));
    idle = waiting = true;
    assert.deepEqual(beat(), check("work"), "a prompt is waiting to run");
    waiting = false;
    assert.deepEqual(beat(), check("idle"));
    instance.sockets[0].readyState = 2;
    await instance.handlers.get("session_start")({}, ctx);
    await waitCount(instance.sockets, 2);
    assert.deepEqual(beat(), check("idle"), "a socket that is still closing leaves no beat behind");
    const reason = "403 Consumer is forbidden.";
    const answer = (stopReason) => instance.handlers.get("message_end")(
      { message: { role: "assistant", stopReason, errorMessage: stopReason === "error" ? reason : undefined } }, ctx);
    answer("error");
    idle = false;
    assert.deepEqual(beat(), check("work"), "pi repeats the request by itself");
    idle = true;
    const [refused] = check("wait");
    assert.deepEqual(beat(), [{ ...refused, source: "claude-code-failure", reason }], "pi gave up");
    await instance.handlers.get("message_end")({ message: { role: "user" } }, ctx);
    assert.equal(beat()[0].state, "wait", "only an answer ends it");
    answer("toolUse");
    assert.deepEqual(beat(), check("idle"), "a good answer ends it");
    answer("error");
    ctx.sessionManager = InboxSession().ctx.sessionManager;
    session = ctx.sessionManager.getSessionId();
    await instance.handlers.get("session_start")({ reason: "new" }, ctx);
    await waitCount(instance.sockets, 3);
    assert.deepEqual(beat(), check("idle"), "a new session starts without it");
    await instance.handlers.get("agent_settled")({}, ctx);
    assert.deepEqual(beat(), [], "the idle check under way speaks for itself");
    ctx.isIdle = () => { throw new Error("a stale context throws"); };
    assert.deepEqual(beat(), []);
  } finally {
    ctx.isIdle = () => true;
    await instance.handlers.get("session_shutdown")({}, ctx);
  }
});

await test("a report that fails on connect is logged, never thrown", async () => {
  const state = InboxSession();
  const instance = InboxInstance(state);
  const token = process.env.AMESH_TOKEN;
  const busy = { ...state.ctx, isIdle: () => false, hasPendingMessages: () => false };
  const from = ameshLogs.length;
  try {
    await instance.handlers.get("session_start")({}, busy);
    await waitCount(instance.sockets, 1);
    process.env.AMESH_TOKEN = "refused-activity";
    fire(instance.sockets[0], { type: "connected", session_id: state.ctx.sessionManager.getSessionId() });
    assert.ok(
      await waitUntil(() => ameshLogs.slice(from).some((line) => line.includes("unauthorized"))),
      "the refused work report is logged",
    );
  } finally {
    process.env.AMESH_TOKEN = token;
    await instance.handlers.get("session_shutdown")({}, busy);
  }
});

await test("a hook child that exits before reading its input is logged, never thrown", async () => {
  const state = InboxSession();
  const early = WriteExecutable(`${cwd}/early-hook-amesh`,
    `#!/bin/sh\n[ "$1" = hook ] && [ "$2" != hold ] && { echo hook-refused >&2; exit 1; }\nexec ${JSON.stringify(executable)} "$@"\n`,
    NativeForward('if (args[0] === "hook" && args[1] !== "hold") { console.error("hook-refused"); process.exit(1); }'));

  const text = source.split(JSON.stringify(executable)).join(JSON.stringify(early));
  const { default: hooks } = await import(`data:text/javascript;base64,${Buffer.from(text).toString("base64")}`);
  const instance = InboxInstance(state, false, hooks);
  /* a cwd larger than a pipe buffer keeps the hook input unwritten until the child is gone */
  const wide = { ...state.ctx, cwd: `${cwd}/${"x".repeat(256 * 1024)}` };
  const from = ameshLogs.length;
  try {
    await instance.handlers.get("session_start")({}, wide);
    assert.ok(
      ameshLogs.slice(from).some((line) => line.includes("hook-refused")),
      "the refused session report is logged",
    );
  } finally {
    await instance.handlers.get("session_shutdown")({}, wide);
  }
});

await test("a tool child that exits before reading its input rejects, never throws", async () => {
  const early = WriteExecutable(`${cwd}/early-mcp-amesh`,
    `#!/bin/sh\n[ "$1" = mcp ] && { echo mcp-refused >&2; exit 3; }\nexec ${JSON.stringify(executable)} "$@"\n`,
    NativeForward('if (args[0] === "mcp") { console.error("mcp-refused"); process.exit(3); }'));

  const text = source.split(JSON.stringify(executable)).join(JSON.stringify(early));
  const { default: hooks } = await import(`data:text/javascript;base64,${Buffer.from(text).toString("base64")}`);
  const registered = {};
  Tracked(hooks)({ on() {}, sendMessage() {}, sendUserMessage() {}, registerTool(def) { registered[def.name] = def; } });
  /* a request larger than a pipe buffer is still being written when the child exits */
  const call = registered.amesh_job_create.execute("early", { title: "x".repeat(256 * 1024) });
  await assert.rejects(call, /mcp-refused/);
});

await test("a consumed steer lets a broadcast into the same run", async () => {
  const state = InboxSession();
  wsFailRemaining = 0;
  const instance = InboxInstance(state);
  const delivered = (content, role = "user") =>
    instance.handlers.get("message_start")({ type: "message_start", message: { role, content } });
  try {
    await instance.handlers.get("session_start")({}, state.ctx);
    await waitCount(instance.sockets, 1);
    fire(instance.sockets[0], { type: "connected", session_id: state.ctx.sessionManager.getSessionId() });
    fire(instance.sockets[0], { type: "notify", from_peer: "amesh-codex", message: "m1-one", id: "m1-e1" });
    assert.equal(instance.users.length, 1, "the first batch goes out at once");
    fire(instance.sockets[0], { type: "broadcast", from_peer: "amesh-codex", message: "m1-two", id: "m1-e2" });
    assert.equal(instance.users.length, 1, "the second batch waits while the first is in flight");
    const first = instance.users[0].content;
    await delivered(first, "assistant");
    assert.equal(instance.users.length, 1, "an assistant message must not open the gate");
    await delivered("some other user text");
    assert.equal(instance.users.length, 1, "a different user text must not open the gate");
    await delivered([{ type: "text", text: first }]);
    assert.equal(instance.users.length, 2, "the consumed batch opens the gate inside the run");
    assert.match(instance.users[1].content, /m1-two/);
    assert.deepEqual(instance.users[1].options, { deliverAs: "steer" });
    await delivered([{ type: "text", text: first }]);
    assert.equal(instance.users.length, 2, "one batch opens the gate once");
    fire(instance.sockets[0], { type: "notify", from_peer: "amesh-codex", message: "m1-three", id: "m1-e3" });
    assert.equal(instance.users.length, 2, "the new batch is in flight again");
    await instance.handlers.get("agent_settled")({}, state.ctx);
    assert.equal(instance.users.length, 3, "the settle fallback delivers what was held");
    assert.match(instance.users[2].content, /m1-three/);
    fire(instance.sockets[0], { type: "notify", from_peer: "amesh-codex", message: "m1-four", id: "m1-e4" });
    fire(instance.sockets[0], { type: "notify", from_peer: "amesh-codex", message: "m1-five", id: "m1-e5" });
    assert.equal(instance.users.length, 3, "both wait behind the batch the settle just delivered");
    const other = {
      ...state.ctx,
      sessionManager: { ...state.ctx.sessionManager, getSessionId: () => "pi-other-session" },
    };
    await instance.handlers.get("before_agent_start")({}, other);
    await delivered([{ type: "text", text: instance.users[2].content }]);
    assert.equal(instance.users.length, 3, "a session change drops the in-flight record");
    await instance.handlers.get("agent_settled")({}, other);
    assert.equal(instance.users.length, 3, "a batch queued for the old session is gone");
  } finally {
    await instance.handlers.get("session_shutdown")({}, state.ctx);
    wsFailRemaining = 1;
  }
});

await test("a settle reminder fires once per chain and only for a completed run", async () => {
  const state = InboxSession();
  const instance = InboxInstance(state);
  const boundary = (over = {}) => ({
    type: "agent_before_settle",
    outcome: "completed",
    entries: [],
    context: { canContinue: false },
    ...over,
  });
  let ask = TakeAsk(state.id, "m2-pending");
  try {
    await instance.handlers.get("before_agent_start")({}, state.ctx);
    await instance.handlers.get("agent_end")({}, state.ctx);
    const first = await instance.handlers.get("agent_before_settle")(boundary(), state.ctx);
    assert.equal(first?.continue, true, "an open ask continues the run");
    assert.equal(first.entries.length, 1, "exactly one draft is added");
    assert.equal(first.entries[0].type, "custom_message");
    assert.match(first.entries[0].content, new RegExp(ask.correlation_id));
    await instance.handlers.get("agent_start")({}, state.ctx);
    const again = await instance.handlers.get("agent_before_settle")(boundary(), state.ctx);
    assert.equal(again, undefined, "one reminder per chain, not once per continuation");
    const kept = await instance.handlers.get("agent_before_settle")(
      boundary({ entries: [{ type: "custom_message", customType: "other", content: "keep", display: true }] }),
      state.ctx,
    );
    assert.equal(kept, undefined, "a reminded chain adds nothing after the reminder");
    await instance.handlers.get("before_agent_start")({}, state.ctx);
    await instance.handlers.get("agent_end")({}, state.ctx);
    const next = await instance.handlers.get("agent_before_settle")(
      boundary({ entries: [{ type: "custom_message", customType: "other", content: "keep", display: true }] }),
      state.ctx,
    );
    assert.equal(next?.continue, true, "a new chain reminds again");
    assert.equal(next.entries.length, 2, "existing drafts are kept");
    assert.equal(next.entries[0].content, "keep");
    await instance.handlers.get("before_agent_start")({}, state.ctx);
    await instance.handlers.get("agent_end")({}, state.ctx);
    const aborted = await instance.handlers.get("agent_before_settle")(boundary({ outcome: "aborted" }), state.ctx);
    assert.equal(aborted, undefined, "an aborted run is not reminded");
    const afterAbort = await instance.handlers.get("agent_before_settle")(boundary(), state.ctx);
    assert.equal(afterAbort?.continue, true, "the aborted check did not consume the reminder");
    execFileSync(executable, ["peer", "ack", ask.correlation_id], { encoding: "utf8" });
    ask = null;
    await instance.handlers.get("before_agent_start")({}, state.ctx);
    await instance.handlers.get("agent_end")({}, state.ctx);
    const closed = await instance.handlers.get("agent_before_settle")(boundary(), state.ctx);
    assert.equal(closed, undefined, "no open ask, no reminder");
  } finally {
    await instance.handlers.get("session_shutdown")({}, state.ctx);
    if (ask) execFileSync(executable, ["peer", "ack", ask.correlation_id], { encoding: "utf8" });
  }
});

await test("the reminder re-reads the asks and keeps the inbox it took", async () => {
  const state = InboxSession();
  wsFailRemaining = 0;
  const instance = InboxInstance(state);
  let stale = TakeAsk(state.id, "m2-stale");
  let fresh;
  try {
    await instance.handlers.get("session_start")({}, state.ctx);
    await waitCount(instance.sockets, 1);
    fire(instance.sockets[0], { type: "connected", session_id: state.ctx.sessionManager.getSessionId() });
    await instance.handlers.get("before_agent_start")({}, state.ctx);
    await instance.handlers.get("agent_end")({}, state.ctx);
    execFileSync(executable, ["peer", "ack", stale.correlation_id], { encoding: "utf8" });
    stale = null;
    fresh = SendInbox(state, "ask", "m2-fresh");
    /* the fresh ask is in the delivery queue: the hook leaves it out of the pending list (C3
    carried), so no reminder fires for it — the steer that carries it to the model is the
    delivery */
    const reminder = await instance.handlers.get("agent_before_settle")(
      { type: "agent_before_settle", outcome: "completed", entries: [], context: { canContinue: false } },
      state.ctx,
    );
    assert.ok(!reminder || !new RegExp(fresh.correlation_id).test(reminder.entries?.[0]?.content ?? ""),
      "the in-flight fresh ask is not reminded again");
    await instance.handlers.get("agent_settled")({}, state.ctx);
    assert.equal(instance.users.filter(({ content }) => content.includes(fresh.correlation_id)).length, 1, "the leased ask is delivered once by steer");
    const deliveredBefore = instance.users.length;
    await instance.handlers.get("before_agent_start")({}, state.ctx);
    await instance.handlers.get("agent_end")({}, state.ctx);
    SendInbox(state, "notify", "m2-inbox");
    const late = await instance.handlers.get("agent_before_settle")(
      { type: "agent_before_settle", outcome: "completed", entries: [], context: { canContinue: false } },
      state.ctx,
    );
    assert.equal(late?.continue, true, "the still-open ask reminds again on the new chain");
    await instance.handlers.get("agent_settled")({}, state.ctx);
    const delivered = instance.users.slice(deliveredBefore).map((item) => item.content).join("\n");
    assert.match(delivered, /m2-inbox/, "the inbox the second read took is still delivered");
  } finally {
    await instance.handlers.get("session_shutdown")({}, state.ctx);
    wsFailRemaining = 1;
    if (stale) execFileSync(executable, ["peer", "ack", stale.correlation_id], { encoding: "utf8" });
    if (fresh) execFileSync(executable, ["peer", "ack", fresh.correlation_id], { encoding: "utf8" });
  }
});

await test("a late ack drops the reminder but keeps the inbox the read took", async () => {
  const state = InboxSession();
  wsFailRemaining = 0;
  const instance = InboxInstance(state);
  let ask = SendInbox(state, "ask", "r2-late-ack");
  try {
    await instance.handlers.get("session_start")({}, state.ctx);
    await waitCount(instance.sockets, 1);
    fire(instance.sockets[0], { type: "connected", session_id: state.ctx.sessionManager.getSessionId() });
    await instance.handlers.get("before_agent_start")({}, state.ctx);
    await instance.handlers.get("agent_end")({}, state.ctx);
    execFileSync(executable, ["peer", "ack", ask.correlation_id], { encoding: "utf8" });
    ask = null;
    SendInbox(state, "notify", "r2-late-inbox");
    const result = await instance.handlers.get("agent_before_settle")(
      { type: "agent_before_settle", outcome: "completed", entries: [], context: { canContinue: false } },
      state.ctx,
    );
    assert.equal(result, undefined, "a late ack prevents a stale reminder");
    await instance.handlers.get("agent_settled")({}, state.ctx);
    const delivered = instance.users.map((item) => item.content).join("\n");
    assert.match(delivered, /r2-late-inbox/, "a now-empty pending read still delivers its inbox");
  } finally {
    await instance.handlers.get("session_shutdown")({}, state.ctx);
    wsFailRemaining = 1;
    if (ask) execFileSync(executable, ["peer", "ack", ask.correlation_id], { encoding: "utf8" });
  }
});

await test("a session switch during the re-read keeps the reminder out", async () => {
  const { writeFileSync, existsSync, rmSync } = await import("node:fs");
  const statePath = `${cwd}/parity-stop-state.json`;
  const fakePath = `${cwd}/parity-stop-amesh`;
  const started = `${cwd}/parity-stop-started`;
  const release = `${cwd}/parity-stop-release`;
  rmSync(started, { force: true });
  rmSync(release, { force: true });
  const fake = WriteExecutable(
    fakePath,
    `#!/usr/bin/env node
const fs = require("node:fs");
const state = JSON.parse(fs.readFileSync(${JSON.stringify(statePath)}, "utf8"));
const verb = process.argv[3];
if (verb === "stop" && state.gate) {
  fs.writeFileSync(${JSON.stringify(started)}, "");
  const end = performance.now() + ${STUCK};
  while (!fs.existsSync(${JSON.stringify(release)}) && performance.now() < end) {}
  if (!fs.existsSync(${JSON.stringify(release)})) {
    process.exit(3);
  }
}
process.stdout.write(JSON.stringify(state[verb] ?? {}));
`,
  );
  const answers = {
    stop: { peer_id: "parity-fake", context: "reminder text", pending: [{ correlation_id: "ask-fake" }], inbox: [] },
    prompt: { peer_id: "parity-fake", context: "", inbox: [] },
    work: {},
    idle: {},
  };
  writeFileSync(statePath, JSON.stringify(answers));
  const patched = source.split(JSON.stringify(executable)).join(JSON.stringify(fake));
  const { default: hooks } = await import(`data:text/javascript;base64,${Buffer.from(patched).toString("base64")}`);
  const state = InboxSession();
  const instance = InboxInstance(state, false, hooks);
  const boundary = { type: "agent_before_settle", outcome: "completed", entries: [], context: { canContinue: false } };
  const other = {
    ...state.ctx,
    sessionManager: { ...state.ctx.sessionManager, getSessionId: () => "parity-other-session" },
  };
  try {
    await instance.handlers.get("before_agent_start")({}, state.ctx);
    await instance.handlers.get("agent_end")({}, state.ctx);
    writeFileSync(statePath, JSON.stringify({ ...answers, gate: true }));
    const pending = instance.handlers.get("agent_before_settle")(boundary, state.ctx);
    assert.equal(
      await waitUntil(() => existsSync(started)),
      true,
      "the re-read is in flight before the session switch",
    );
    await instance.handlers.get("before_agent_start")({}, other);
    writeFileSync(release, "");
    const result = await pending;
    assert.equal(result, undefined, "a session switch during the re-read drops the reminder");
  } finally {
    await instance.handlers.get("session_shutdown")({}, state.ctx);
    rmSync(started, { force: true });
    rmSync(release, { force: true });
  }
});

/* the accept log must survive a crash between the socket ack and the injection, and must be
the one place both ingresses dedupe against */
let inboxLogIndex = 0;
async function InboxLog(cwd) {
  const dir = join(cwd, `.pi-agent-log-${process.pid}-${++inboxLogIndex}`);
  mkdirSync(dir, { recursive: true });
  process.env.PI_CODING_AGENT_DIR = dir;
  await UseAgentDir(dir);
  return dir;
}

function InboxLogFile(dir, peer) {
  return join(dir, "amesh-inbox", `${peer}.jsonl`);
}

function Injected(instance, text) {
  return instance.users.filter((message) => message.content.includes(text)).length;
}

function AskVisible(peer, correlationId) {
  try {
    const out = execFileSync(executable, ["peer", "asks", "--peer-id", peer], {
      encoding: "utf8",
      stdio: ["ignore", "pipe", "ignore"],
    });
    return out.includes(correlationId);
  } catch {
    return false;
  }
}

await test("the accept log expands a tilde agent directory", async () => {
  const home = join(cwd, "tilde-home");
  const working = join(cwd, "tilde-work");
  mkdirSync(home, { recursive: true });
  mkdirSync(working, { recursive: true });
  const homeKey = process.platform === "win32" ? "USERPROFILE" : "HOME";
  const previous = { [homeKey]: process.env[homeKey], PI_CODING_AGENT_DIR: process.env.PI_CODING_AGENT_DIR };
  const previousCwd = process.cwd();
  let state, instance;
  try {
    process.env[homeKey] = home;
    process.env.PI_CODING_AGENT_DIR = "~/tilde-agent";
    process.chdir(working);
    execFileSync(executable, ["setup", "pi"], { cwd: working, stdio: "ignore" });
    const extension = readFileSync(join(home, "tilde-agent", "extensions", "amesh.ts"), "utf8");
    state = InboxSession();
    instance = await PinnedInbox(state, extension);
    await instance.handlers.get("session_start")({}, state.ctx);
    await waitCount(instance.sockets, 1);
    fire(instance.sockets[0], { type: "connected", session_id: state.ctx.sessionManager.getSessionId() });
    fire(instance.sockets[0], { type: "notify", message: "tilde log", id: "evt-tilde-log" });
    const file = InboxLogFile(join(home, "tilde-agent"), state.id);
    assert.ok(existsSync(file), "the accept log belongs under the configured home");
    assert.match(readFileSync(file, "utf8"), /evt-tilde-log/);
    assert.ok(!existsSync(join(working, "~")), "nothing lands under the working directory's tilde");
  } finally {
    try {
      if (instance) await instance.handlers.get("session_shutdown")({}, state.ctx);
    } finally {
      process.chdir(previousCwd);
      for (const [key, value] of Object.entries(previous)) {
        if (value === undefined) delete process.env[key];
        else process.env[key] = value;
      }
    }
  }
});

await test("the accept log follows the directory the extension was installed into", async () => {
  const home = join(cwd, "installed-home");
  mkdirSync(home, { recursive: true });
  const homeKey = process.platform === "win32" ? "USERPROFILE" : "HOME";
  const saved = { [homeKey]: process.env[homeKey], PI_CODING_AGENT_DIR: process.env.PI_CODING_AGENT_DIR };
  const installed = join(cwd, "installed-agent");
  execFileSync(executable, ["setup", "pi"], {
    env: { ...process.env, [homeKey]: home, PI_CODING_AGENT_DIR: installed },
    stdio: "ignore",
  });
  const extension = readFileSync(join(installed, "extensions", "amesh.ts"), "utf8");
  assert.ok(
    extension.includes(`const agentDir = ${JSON.stringify(installed)};`),
    "the install writes the directory it resolved",
  );
  let state, instance;
  try {
    /* the extension is loaded from the installed directory, so its log goes there whatever the
    variable says now: a URL of the same directory, and an unrelated relative value */
    for (const value of [`file://${installed}`, "relative-agent"]) {
      process.env.PI_CODING_AGENT_DIR = value;
      process.env[homeKey] = home;
      state = InboxSession();
      instance = await PinnedInbox(state, extension);
      await instance.handlers.get("session_start")({}, state.ctx);
      await waitCount(instance.sockets, 1);
      fire(instance.sockets[0], { type: "connected", session_id: state.ctx.sessionManager.getSessionId() });
      fire(instance.sockets[0], { type: "notify", message: `installed ${value}`, id: `evt-${value.length}` });
      const file = InboxLogFile(installed, state.id);
      assert.ok(existsSync(file), `the accept log belongs under the installed directory for ${value}`);
      assert.ok(!existsSync(join(cwd, "relative-agent")), "nothing lands under a relative value");
      await instance.handlers.get("session_shutdown")({}, state.ctx);
      instance = undefined;
    }
  } finally {
    if (instance) await instance.handlers.get("session_shutdown")({}, state.ctx);
    for (const [key, value] of Object.entries(saved)) {
      if (value === undefined) delete process.env[key];
      else process.env[key] = value;
    }
  }
});

await test("a record acknowledged before the crash is replayed from the accept log exactly once", async () => {
  await InboxLog(cwd);
  const state = InboxSession();
  const first = await PinnedInbox(state);
  await first.handlers.get("session_start")({}, state.ctx);
  await waitCount(first.sockets, 1);
  fire(first.sockets[0], { type: "connected", session_id: state.ctx.sessionManager.getSessionId() });
  first.failNextUser();
  fire(first.sockets[0], { type: "notify", message: "survives the crash", id: "evt-crash" });
  assert.equal(Injected(first, "survives the crash"), 0, "the crash window: acknowledged, not injected");
  assert.equal(
    recvsOf(first.sockets[0]).filter((frame) => frame.id === "evt-crash").length,
    1,
    "the recv went out before the crash",
  );
  await first.handlers.get("session_shutdown")({}, state.ctx);
  const second = await PinnedInbox(state);
  await second.handlers.get("session_start")({}, state.ctx);
  await waitCount(second.sockets, 1);
  assert.equal(Injected(second, "survives the crash"), 1, "the log replays the record once");
  await second.handlers.get("session_shutdown")({}, state.ctx);
  const third = await PinnedInbox(state);
  await third.handlers.get("session_start")({}, state.ctx);
  await waitCount(third.sockets, 1);
  await third.handlers.get("agent_settled")({}, state.ctx);
  assert.equal(Injected(third, "survives the crash"), 0, "a completed record never replays");
  await third.handlers.get("session_shutdown")({}, state.ctx);
  await second.handlers.get("session_shutdown")({}, state.ctx);
  await first.handlers.get("session_shutdown")({}, state.ctx);
});

await test("one record drained over HTTP and pushed over the socket is injected once", async () => {
  await InboxLog(cwd);
  const state = InboxSession();
  const instance = await PinnedInbox(state);
  try {
    await instance.handlers.get("session_start")({}, state.ctx);
    await waitCount(instance.sockets, 1);
    const sent = SendInbox(state, "notify", "one ingress");
    await instance.handlers.get("before_agent_start")({}, state.ctx);
    await instance.handlers.get("agent_settled")({}, state.ctx);
    assert.equal(Injected(instance, "one ingress"), 1, "the HTTP drain delivers the record");
    fire(instance.sockets[0], { type: "notify", message: "one ingress", id: sent.id });
    await instance.handlers.get("agent_settled")({}, state.ctx);
    assert.equal(Injected(instance, "one ingress"), 1, "the socket copy of the same id must not inject twice");
    assert.equal(
      recvsOf(instance.sockets[0]).filter((frame) => frame.id === sent.id).length,
      1,
      "the socket copy is still acknowledged",
    );
  } finally {
    await instance.handlers.get("session_shutdown")({}, state.ctx);
  }
});

await test("a record for another session is held and injected when that session returns", async () => {
  await InboxLog(cwd);
  const a = InboxSession();
  const b = InboxSession();
  const instance = await PinnedInbox(a);
  try {
    await instance.handlers.get("session_start")({}, a.ctx);
    await waitCount(instance.sockets, 1);
    fire(instance.sockets[0], { type: "connected", session_id: a.ctx.sessionManager.getSessionId() });
    instance.failNextUser();
    fire(instance.sockets[0], { type: "notify", message: "held for A", id: "held-a" });
    assert.equal(Injected(instance, "held for A"), 0);
    await instance.handlers.get("session_start")({}, b.ctx);
    await instance.handlers.get("agent_settled")({}, b.ctx);
    assert.equal(Injected(instance, "held for A"), 0, "A's record never enters B");
    await instance.handlers.get("session_start")({}, a.ctx);
    assert.equal(Injected(instance, "held for A"), 1, "returning to A injects the held record");
  } finally {
    await instance.handlers.get("session_shutdown")({}, a.ctx);
  }
});

await test("a held ask past the retention window is closed with a failed ack", async () => {
  const dir = await InboxLog(cwd);
  const state = InboxSession();
  const ask = SendInbox(state, "ask", "held ask");
  assert.equal(
    await waitUntil(() => AskVisible(state.id, ask.correlation_id)),
    true,
    "the ask is open before the replay",
  );
  const file = InboxLogFile(dir, state.id);
  mkdirSync(dirname(file), { recursive: true });
  const stale = Math.floor(Date.now() / 1000) - 2 * 24 * 3600;
  const row = {
    t: "a",
    id: "evt-stale",
    at: stale,
    session: state.ctx.sessionManager.getSessionId(),
    type: "ask",
    cid: ask.correlation_id,
    text: "held ask",
  };
  writeFileSync(file, `${JSON.stringify(row)}\n`);
  const instance = await PinnedInbox(state);
  try {
    await instance.handlers.get("session_start")({}, state.ctx);
    await waitCount(instance.sockets, 1);
    await instance.handlers.get("agent_settled")({}, state.ctx);
    assert.equal(Injected(instance, "held ask"), 0, "a record past the window is never injected");
    assert.ok(
      ameshLogs.some((line) => line.includes("dropped 1 held message")),
      "one log line names the drop",
    );
    assert.equal(
      await waitUntil(() => !AskVisible(state.id, ask.correlation_id)),
      true,
      "the ask is closed",
    );
    const closed = JSON.parse(
      execFileSync(executable, ["peer", "wait", ask.correlation_id, "--timeout-seconds", "1"], { encoding: "utf8" }),
    );
    assert.deepEqual([closed.open, closed.failed], [false, true], "the ask is closed as failed");
  } finally {
    await instance.handlers.get("session_shutdown")({}, state.ctx);
  }
});

await test("connect retries back off up to a cap instead of every second", async () => {
  await InboxLog(cwd);
  const probe = `
export const delays = [];
let retryPending = false;
class WebSocket {
  constructor() {
    retryPending = true;
    throw new Error("connect-backoff-probe");
  }
}
function setTimeout(callback, delay, ...args) {
  if (retryPending) {
    retryPending = false;
    delays.push(delay);
  }
  return globalThis.setTimeout(callback, delay, ...args);
}`;
  const { default: Hooks, delays } = await import(
    `data:text/javascript;base64,${Buffer.from(source + probe).toString("base64")}`
  );
  const handlers = new Map();
  const previousBase = process.env.AMESH_CONNECT_BACKOFF_MS;
  const previousCap = process.env.AMESH_CONNECT_BACKOFF_MAX_MS;
  process.env.AMESH_CONNECT_BACKOFF_MS = "40";
  process.env.AMESH_CONNECT_BACKOFF_MAX_MS = "160";
  try {
    Hooks({
      on(event, handler) { handlers.set(event, handler); },
      sendMessage() {},
      sendUserMessage() {},
      registerTool() {},
    });
    await handlers.get("session_start")({}, { ...context, cwd });
    assert.ok(await waitUntil(() => delays.length >= 5), "five retries were scheduled");
    for (const [i, nominal] of [40, 80, 160, 160, 160].entries()) {
      assert.ok(delays[i] >= nominal / 2 && delays[i] <= nominal,
        `retry ${i + 1} scheduled ${delays[i]} ms, expected ${nominal / 2} to ${nominal} ms`);
    }
  } finally {
    if (previousBase === undefined) delete process.env.AMESH_CONNECT_BACKOFF_MS;
    else process.env.AMESH_CONNECT_BACKOFF_MS = previousBase;
    if (previousCap === undefined) delete process.env.AMESH_CONNECT_BACKOFF_MAX_MS;
    else process.env.AMESH_CONNECT_BACKOFF_MAX_MS = previousCap;
    await handlers.get("session_shutdown")({}, { ...context, cwd });
  }
});

await test("a socket connect without an identity names it once", async () => {
  await InboxLog(cwd);
  const handlers = new Map();
  const missing = join(cwd, "missing-cwd-for-identity");
  const before = ameshLogs.length;
  AmeshHooks({
    on(event, handler) { handlers.set(event, handler); },
    sendMessage() {},
    sendUserMessage() {},
    registerTool() {},
  });
  await handlers.get("session_start")({}, { ...context, cwd: missing, sessionManager: { getSessionId: () => "pi-identity-probe", buildContextEntries: () => [] } });
  assert.equal(
    await waitUntil(() => ameshLogs.slice(before).some((line) => line.includes("no peer id"))),
    true,
    "the missing identity is reported",
  );
  await handlers.get("session_shutdown")({}, context);
  assert.equal(
    ameshLogs.slice(before).filter((line) => line.includes("no peer id")).length,
    1,
    "the line is not repeated on every retry",
  );
});

/* the extension with a writeSync that fails like a full disk on writes carrying marker,
every time or only the first time */
async function FailingWrite(marker, once) {
  const text = source.replace("  writeSync,", "  writeSync as NativeWriteSync,") + `
let failing = true;
function writeSync(fd, text, ...rest) {
  if (failing && typeof text === "string" && text.includes(${JSON.stringify(marker)})) {
    failing = ${!once};
    throw Object.assign(new Error("full log"), { code: "ENOSPC" });
  }
  return NativeWriteSync(fd, text, ...rest);
}`;
  return (await import(`data:text/javascript;base64,${Buffer.from(text).toString("base64")}`)).default;
}

await test("a record whose log write fails is not acknowledged", async () => {
  await InboxLog(cwd);
  const hooks = await FailingWrite('"id":"evt-nolog"', false);
  const state = InboxSession();
  const instance = InboxInstance(state, false, hooks);
  try {
    await instance.handlers.get("session_start")({}, state.ctx);
    await waitCount(instance.sockets, 1);
    fire(instance.sockets[0], { type: "notify", message: "cannot be logged", id: "evt-nolog" });
    assert.equal(
      recvsOf(instance.sockets[0]).filter((frame) => frame.id === "evt-nolog").length,
      0,
      "the recv must not go out before the record is on disk",
    );
    assert.equal(Injected(instance, "cannot be logged"), 0);
  } finally {
    await instance.handlers.get("session_shutdown")({}, state.ctx);
  }
});

/* the accept log is the only copy between the socket ack and the injection, so its own
failure modes are part of the delivery contract */
function InboxRows(dir, peer) {
  const file = InboxLogFile(dir, peer);
  const raw = existsSync(file) ? readFileSync(file, "utf8") : "";
  return raw
    .split("\n")
    .filter(Boolean)
    .map((line) => {
      try {
        return JSON.parse(line);
      } catch {
        return { t: "torn" };
      }
    });
}

function InboxSessionAt(directory) {
  mkdirSync(directory, { recursive: true });
  const entries = [];
  const sessionId = `pi-inbox-${++inboxSessionIndex}`;
  const sessionManager = {
    getSessionId: () => sessionId,
    buildContextEntries: () => entries,
    appendCustomMessageEntry(customType, content, display) {
      entries.push({ type: "custom_message", customType, content, display });
    },
  };
  const registered = RegisterInboxSession(directory, sessionId);
  return { ctx: { cwd: directory, sessionManager }, id: registered.peer_id };
}

let inboxExecIndex = 0;
function InboxExec(marker) {
  const path = join(cwd, `pi-exec-${process.pid}-${++inboxExecIndex}.sh`);
  return WriteExecutable(path,
    `#!/bin/sh\n[ "$2" = session ] && echo session >> '${marker}'\nexec '${executable}' "$@"\n`,
    NativeForward(`if (args[1] === "session") fs.appendFileSync(${JSON.stringify(marker)}, "session\\n");`));

}

async function InboxWithExec(bin, state, failPrimer = false) {
  const text = source.split(JSON.stringify(executable)).join(JSON.stringify(bin));
  const { default: hooks } = await import(`data:text/javascript;base64,${Buffer.from(text).toString("base64")}`);
  return InboxInstance(state, failPrimer, hooks);
}

await test("a torn tail does not swallow the record accepted after it", async () => {
  const dir = await InboxLog(cwd);
  const state = InboxSession();
  const file = InboxLogFile(dir, state.id);
  mkdirSync(dirname(file), { recursive: true });
  writeFileSync(file, `{"t":"a","id":"evt-torn","at":${Math.floor(Date.now() / 1000)}`);
  const first = await PinnedInbox(state);
  await first.handlers.get("session_start")({}, state.ctx);
  await waitCount(first.sockets, 1);
  first.failNextUser();
  fire(first.sockets[0], { type: "notify", message: "after the torn tail", id: "evt-after" });
  assert.equal(
    recvsOf(first.sockets[0]).filter((frame) => frame.id === "evt-after").length,
    1,
    "the record is acknowledged before the crash",
  );
  await first.handlers.get("session_shutdown")({}, state.ctx);
  const second = await PinnedInbox(state);
  await second.handlers.get("session_start")({}, state.ctx);
  await waitCount(second.sockets, 1);
  assert.equal(Injected(second, "after the torn tail"), 1, "the acknowledged record replays after the torn tail");
  await second.handlers.get("session_shutdown")({}, state.ctx);
  await first.handlers.get("session_shutdown")({}, state.ctx);
});

await test("a new peer id writes its own log and keeps it across a restart", async () => {
  const dir = await InboxLog(cwd);
  const a = await InboxSessionAt(join(cwd, "pi-identity-a"));
  const b = await InboxSessionAt(join(cwd, "pi-identity-b"));
  assert.notEqual(a.id, b.id, "two folders are two peers");
  /* unpinned, so the hub names this session by the folder it runs in */
  const first = await InboxWithExec(executable, a);
  await first.handlers.get("session_start")({}, a.ctx);
  await waitCount(first.sockets, 1);
  await first.handlers.get("session_start")({}, b.ctx);
  assert.equal(
    existsSync(InboxLogFile(dir, b.id)),
    true,
    "the new identity has a log of its own",
  );
  await waitCount(first.sockets, 2);
  first.failNextUser();
  fire(first.sockets.at(-1), { type: "notify", message: "accepted as B", id: "evt-carried" });
  assert.equal(
    recvsOf(first.sockets.at(-1)).filter((frame) => frame.id === "evt-carried").length,
    1,
    "the record is acknowledged under the new identity",
  );
  assert.equal(
    InboxRows(dir, a.id).some((row) => row.id === "evt-carried"),
    false,
    "the old identity's log does not take it",
  );
  await first.handlers.get("session_shutdown")({}, b.ctx);
  const second = await PinnedInbox(b);
  await second.handlers.get("session_start")({}, b.ctx);
  await waitCount(second.sockets, 1);
  assert.equal(Injected(second, "accepted as B"), 1, "the new identity replays its record after the restart");
  await second.handlers.get("session_shutdown")({}, b.ctx);
  await first.handlers.get("session_shutdown")({}, b.ctx);
});

await test("a session claimed before a crash stays that session's", async () => {
  await InboxLog(cwd);
  const a = InboxSession();
  const b = InboxSession();
  const first = await PinnedInbox(a);
  await first.handlers.get("session_start")({}, a.ctx);
  await waitCount(first.sockets, 1);
  fire(first.sockets[0], { type: "connected", session_id: "" });
  fire(first.sockets[0], { type: "notify", message: "claimed once", id: "evt-claim" });
  first.failNextUser();
  fire(first.sockets[0], { type: "bound", session_id: a.ctx.sessionManager.getSessionId() });
  assert.equal(Injected(first, "claimed once"), 0, "the injection failed, so the record is still held");
  await first.handlers.get("session_shutdown")({}, a.ctx);
  const second = await PinnedInbox(a);
  await second.handlers.get("session_start")({}, b.ctx);
  await waitCount(second.sockets, 1);
  fire(second.sockets[1] ?? second.sockets[0], { type: "bound", session_id: b.ctx.sessionManager.getSessionId() });
  await second.handlers.get("agent_settled")({}, b.ctx);
  assert.equal(Injected(second, "claimed once"), 0, "the record belongs to the session that claimed it");
  await second.handlers.get("session_start")({}, a.ctx);
  assert.equal(Injected(second, "claimed once"), 1, "and it is delivered when that session returns");
  await second.handlers.get("session_shutdown")({}, a.ctx);
  await first.handlers.get("session_shutdown")({}, a.ctx);
});

await test("an unknown peer puts the registration back", async () => {
  await InboxLog(cwd);
  const marker = join(cwd, `pi-exec-${process.pid}.marker`);
  writeFileSync(marker, "");
  const state = InboxSession();
  const instance = await InboxWithExec(InboxExec(marker), state);
  try {
    await instance.handlers.get("session_start")({}, state.ctx);
    await waitCount(instance.sockets, 1);
    const before = readFileSync(marker, "utf8").split("\n").filter(Boolean).length;
    fire(instance.sockets[0], { error: "unknown peer", peers: [] });
    assert.equal(
      await waitUntil(() => readFileSync(marker, "utf8").split("\n").filter(Boolean).length > before),
      true,
      "the drainer must re-register without a manual hook",
    );
  } finally {
    await instance.handlers.get("session_shutdown")({}, state.ctx);
  }
});

await test("a done row alone keeps its record out", async () => {
  const dir = await InboxLog(cwd);
  const state = InboxSession();
  const file = InboxLogFile(dir, state.id);
  mkdirSync(dirname(file), { recursive: true });
  writeFileSync(file, `${JSON.stringify({ t: "d", id: "evt-done-only", at: Math.floor(Date.now() / 1000) })}\n`);
  const instance = await PinnedInbox(state);
  try {
    await instance.handlers.get("session_start")({}, state.ctx);
    await waitCount(instance.sockets, 1);
    fire(instance.sockets[0], { type: "notify", message: "must not reappear", id: "evt-done-only" });
    assert.equal(
      recvsOf(instance.sockets[0]).filter((frame) => frame.id === "evt-done-only").length,
      1,
      "a tombstone still acknowledges the replay",
    );
    await instance.handlers.get("agent_settled")({}, state.ctx);
    assert.equal(Injected(instance, "must not reappear"), 0, "a completed id is never injected again");
  } finally {
    await instance.handlers.get("session_shutdown")({}, state.ctx);
  }
});

await test("a stale staged file is never renamed into the log", async () => {
  const dir = await InboxLog(cwd);
  const state = InboxSession();
  const file = InboxLogFile(dir, state.id);
  mkdirSync(dirname(file), { recursive: true });
  const stale = { t: "a", id: "evt-stale", at: Math.floor(Date.now() / 1000), type: "notify", text: "stale" };
  writeFileSync(`${file}.tmp`, `${JSON.stringify(stale)}\n`);
  const old = Math.floor(Date.now() / 1000) - 8 * 24 * 3600;
  writeFileSync(file, `${" ".repeat(8 * 1024 * 1024)}\n${JSON.stringify({ t: "d", id: "evt-old", at: old })}\n`);
  const instance = await PinnedInbox(state);
  try {
    await instance.handlers.get("session_start")({}, state.ctx);
    await waitCount(instance.sockets, 1);
    const rows = InboxRows(dir, state.id);
    assert.equal(rows.some((row) => row.id === "evt-stale"), false, "the stale snapshot must not become the log");
    assert.ok(statSync(file).size < 8 * 1024 * 1024, "the rewritten log is not the old oversized one");
    assert.equal(Injected(instance, "stale"), 0);
  } finally {
    await instance.handlers.get("session_shutdown")({}, state.ctx);
  }
});

await test("a migration replaces the target by rename and keeps what it held", async () => {
  const dir = await InboxLog(cwd);
  const a = await InboxSessionAt(join(cwd, "pi-f2-rename-a"));
  const b = await InboxSessionAt(join(cwd, "pi-f2-rename-b"));
  const instance = await InboxWithExec(executable, a);
  try {
    await instance.handlers.get("session_start")({}, a.ctx);
    await waitCount(instance.sockets, 1);
    const target = InboxLogFile(dir, b.id);
    mkdirSync(dirname(target), { recursive: true });
    writeFileSync(target, `${JSON.stringify({ t: "d", id: "evt-target-done", at: Math.floor(Date.now() / 1000) })}\n`);
    const before = statSync(target).ino;
    await instance.handlers.get("session_start")({}, b.ctx);
    assert.notEqual(
      statSync(target).ino,
      before,
      "the target is replaced by rename, never truncated in place",
    );
    assert.ok(
      InboxRows(dir, b.id).some((row) => row.id === "evt-target-done"),
      "the target's own row survives the move",
    );
  } finally {
    await instance.handlers.get("session_shutdown")({}, b.ctx);
  }
});

await test("a rewrite never leaves more done ids than the bound", async () => {
  const dir = await InboxLog(cwd);
  const state = InboxSession();
  const file = InboxLogFile(dir, state.id);
  mkdirSync(dirname(file), { recursive: true });
  const at = Math.floor(Date.now() / 1000);
  const rows = [];
  for (let i = 0; i < 600; i += 1) {
    rows.push(JSON.stringify({ t: "d", id: `evt-done-${i}`, at }));
  }
  writeFileSync(file, `${rows.join("\n")}\n`);
  const instance = await PinnedInbox(state);
  try {
    await instance.handlers.get("session_start")({}, state.ctx);
    await waitCount(instance.sockets, 1);
    const done = InboxRows(dir, state.id).filter((row) => row.t === "d").length;
    assert.ok(done <= 512, `the rewritten file holds the bound, not the merge: ${done} done ids`);
  } finally {
    await instance.handlers.get("session_shutdown")({}, state.ctx);
  }
});

await test("a claim that cannot be written leaves the record unbound", async () => {
  const dir = await InboxLog(cwd);
  const state = InboxSession();
  const hooks = await FailingWrite('"t":"s"', true);
  const instance = InboxInstance(state, false, hooks);
  try {
    await instance.handlers.get("session_start")({}, state.ctx);
    await waitCount(instance.sockets, 1);
    const session = state.ctx.sessionManager.getSessionId();
    fire(instance.sockets[0], { type: "connected", session_id: "" });
    fire(instance.sockets[0], { type: "notify", message: "owned by A", id: "evt-claim" });
    fire(instance.sockets[0], { type: "bound", session_id: session });
    assert.equal(Injected(instance, "owned by A"), 0, "an unwritten claim must not deliver");
    assert.equal(
      InboxRows(dir, state.id).some((row) => row.id === "evt-claim" && row.t === "s"),
      false,
      "and leaves no claim on disk",
    );
    fire(instance.sockets[0], { type: "bound", session_id: session });
    assert.equal(Injected(instance, "owned by A"), 1, "the retry claims it and only then delivers it");
  } finally {
    await instance.handlers.get("session_shutdown")({}, state.ctx);
  }
});

await test("a re-registration connects at once instead of waiting out the backoff", async () => {
  await InboxLog(cwd);
  const state = InboxSession();
  const instance = await PinnedInbox(state);
  try {
    await instance.handlers.get("session_start")({}, state.ctx);
    await waitCount(instance.sockets, 1);
    /* longer than the test waits, so only the registration can bring the next socket */
    process.env.AMESH_CONNECT_BACKOFF_MS = "3600000";
    process.env.AMESH_CONNECT_BACKOFF_MAX_MS = "3600000";
    fire(instance.sockets[0], { error: "unknown peer", peers: [] });
    instance.sockets[0].close();
    assert.equal(
      await waitUntil(() => instance.sockets.length >= 2),
      true,
      "the fresh registration is used by a socket at once",
    );
  } finally {
    delete process.env.AMESH_CONNECT_BACKOFF_MS;
    delete process.env.AMESH_CONNECT_BACKOFF_MAX_MS;
    await instance.handlers.get("session_shutdown")({}, state.ctx);
  }
});

function OwnerSleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

await test("a second log instance waits for the owner and replays after release", async () => {
  await InboxLog(cwd);
  const state = InboxSession();
  const one = await PinnedInbox(state);
  let two;
  try {
    await one.handlers.get("session_start")({}, state.ctx);
    await waitCount(one.sockets, 1);
    one.failNextUser();
    fire(one.sockets[0], { type: "notify", message: "owner owed", id: "evt-owner-owed" });
    two = await PinnedInbox(state);
    await two.handlers.get("session_start")({}, state.ctx);
    await OwnerSleep(150);
    assert.equal(two.sockets.length, 0, "a non-owner must not connect or displace the owner");
    assert.equal(Injected(two, "owner owed"), 0, "a non-owner cannot inject the owner's record");
    await one.handlers.get("session_shutdown")({}, state.ctx);
    await waitCount(two.sockets, 1);
    await two.handlers.get("agent_settled")({}, state.ctx);
    assert.equal(Injected(two, "owner owed"), 1, "takeover loads the durable owed record exactly once");
    fire(two.sockets[0], { type: "notify", message: "owner owed", id: "evt-owner-owed" });
    await two.handlers.get("agent_settled")({}, state.ctx);
    assert.equal(Injected(two, "owner owed"), 1);
  } finally {
    await one.handlers.get("session_shutdown")({}, state.ctx);
    await two?.handlers.get("session_shutdown")({}, state.ctx);
  }
});

await test("a slow live owner keeps its log past the old stale timeout", async () => {
  await InboxLog(cwd);
  const state = InboxSession();
  const one = await PinnedInbox(state);
  let two;
  try {
    await one.handlers.get("session_start")({}, state.ctx);
    await waitCount(one.sockets, 1);
    two = await PinnedInbox(state);
    await two.handlers.get("session_start")({}, state.ctx);
    Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 10100);
    await OwnerSleep(50);
    assert.equal(two.sockets.length, 0, "a paused live owner is never replaced on age");
    fire(one.sockets[0], { type: "notify", message: "still owned", id: "evt-still-owned" });
    assert.equal(recvsOf(one.sockets[0]).filter((r) => r.id === "evt-still-owned").length, 1);
  } finally {
    await one.handlers.get("session_shutdown")({}, state.ctx);
    await two?.handlers.get("session_shutdown")({}, state.ctx);
  }
});

await test("an identity change waits for B ownership before writing as B", async () => {
  const dir = await InboxLog(cwd);
  const a = InboxSessionAt(join(cwd, "pi-owner-a"));
  const b = InboxSessionAt(join(cwd, "pi-owner-b"));
  let one;
  const two = await PinnedInbox(b);
  try {
    await two.handlers.get("session_start")({}, b.ctx);
    await waitCount(two.sockets, 1);
    one = await InboxWithExec(executable, a);
    await one.handlers.get("session_start")({}, a.ctx);
    await waitCount(one.sockets, 1);
    one.failNextUser();
    fire(one.sockets[0], { type: "notify", message: "A held", id: "evt-A-held" });
    await one.handlers.get("session_start")({}, b.ctx);
    fire(one.sockets[0], { type: "notify", message: "arrived as B", id: "evt-as-B" });
    assert.equal(InboxRows(dir, a.id).some((r) => r.id === "evt-as-B"), false,
      "B traffic must never enter A's log while B is owned elsewhere");
    assert.ok(InboxRows(dir, a.id).some((r) => r.id === "evt-A-held"), "A keeps its record until migration");
    assert.equal(Injected(one, "A held"), 0, "A's held record stays outside B's session");
    assert.equal(Injected(two, "A held"), 0);
    assert.equal(one.sockets[0].readyState, 3, "the switching non-owner releases its old socket");
    await two.handlers.get("session_shutdown")({}, b.ctx);
    assert.equal(await waitUntil(() => InboxRows(dir, b.id).some((r) => r.id === "evt-A-held")), true);
    assert.equal(InboxRows(dir, a.id).some((r) => r.id === "evt-A-held"), false);
  } finally {
    await one?.handlers.get("session_shutdown")({}, b.ctx);
    await two.handlers.get("session_shutdown")({}, b.ctx);
  }
});

await test("a failed accept recovers on its own while the hub remains healthy", async () => {
  await InboxLog(cwd);
  const state = InboxSession();
  const hooks = await FailingWrite('"id":"evt-io-retry"', true);
  const instance = InboxInstance(state, false, hooks);
  const FakeSocket = globalThis.WebSocket;
  globalThis.WebSocket = class extends FakeSocket {
    constructor(url) {
      super(url);
      queueMicrotask(() => {
        if (instance.sockets.length > 1) {
          fire(this, { type: "connected", session_id: state.ctx.sessionManager.getSessionId() });
          fire(this, { type: "notify", message: "autonomous replay", id: "evt-io-retry" });
        }
      });
    }
  };
  try {
    await instance.handlers.get("session_start")({}, state.ctx);
    await waitCount(instance.sockets, 1);
    fire(instance.sockets[0], { type: "notify", message: "autonomous replay", id: "evt-io-retry" });
    assert.equal(await waitUntil(() => Injected(instance, "autonomous replay") === 1), true,
      "a failed durable accept must trigger replay without another manual frame");
    assert.equal(instance.sockets.flatMap(recvsOf).filter((r) => r.id === "evt-io-retry").length, 1);
  } finally {
    await instance.handlers.get("session_shutdown")({}, state.ctx);
    globalThis.WebSocket = FakeSocket;
  }
});

/* the hub's count of what it still holds for the peer, leased or not */
async function HubQueued(peer) {
  const response = await fetch(`http://${process.env.AMESH_BIND}/snapshot`, {
    headers: { authorization: `Bearer ${process.env.AMESH_TOKEN}` },
  });
  return (await response.json()).roster.find((row) => row.peer_id === peer)?.queued;
}

await test("an HTTP inbox record leaves the hub only once its accept is on disk", async () => {
  await InboxLog(cwd);
  const state = InboxSession();
  const hooks = await FailingWrite("held until accepted", true);
  const instance = InboxInstance(state, false, hooks);
  /* the retry after the failed accept waits at least half of this */
  process.env.AMESH_CONNECT_BACKOFF_MS = "4000";
  try {
    await instance.handlers.get("session_start")({}, state.ctx);
    await waitCount(instance.sockets, 1);
    SendInbox(state, "notify", "held until accepted");
    assert.equal(await HubQueued(state.id), 1, "the hub holds the record before the read");
    await instance.handlers.get("before_agent_start")({}, state.ctx);
    assert.equal(Injected(instance, "held until accepted"), 0);
    await OwnerSleep(1000);
    assert.equal(await HubQueued(state.id), 1, "a failed accept settles nothing, so the record comes back");
    const settled = async () => (await HubQueued(state.id)) === 0;
    assert.ok(await waitUntil(settled), "the retried accept settles the batch");
    await instance.handlers.get("agent_settled")({}, state.ctx);
    assert.equal(Injected(instance, "held until accepted"), 1);
  } finally {
    delete process.env.AMESH_CONNECT_BACKOFF_MS;
    await instance.handlers.get("session_shutdown")({}, state.ctx);
  }
});

await test("a standby instance cannot erase the owner's durable claim", async () => {
  const dir = await InboxLog(cwd);
  const state = InboxSession();
  const one = await PinnedInbox(state);
  let two;
  try {
    await one.handlers.get("session_start")({}, state.ctx);
    await waitCount(one.sockets, 1);
    fire(one.sockets[0], { type: "connected", session_id: "" });
    fire(one.sockets[0], { type: "notify", message: "claimed by owner", id: "evt-owner-claim" });
    const text = source.replace("  RegisterTools();", "  globalThis.OwnerRewrite = Rewrite;\n  RegisterTools();");
    const { default: hooks } = await import(`data:text/javascript;base64,${Buffer.from(text).toString("base64")}`);
    two = InboxInstance(state, true, hooks);
    await two.handlers.get("session_start")({}, state.ctx);
    one.failNextUser();
    const session = state.ctx.sessionManager.getSessionId();
    fire(one.sockets[0], { type: "bound", session_id: session });
    const before = readFileSync(InboxLogFile(dir, state.id), "utf8");
    globalThis.OwnerRewrite();
    assert.equal(readFileSync(InboxLogFile(dir, state.id), "utf8"), before,
      "the standby cannot compact stale memory over the owner's claim");
    assert.ok(InboxRows(dir, state.id).some((r) => r.t === "s" && r.session === session));
  } finally {
    await one.handlers.get("session_shutdown")({}, state.ctx);
    await two?.handlers.get("session_shutdown")({}, state.ctx);
  }
});

await test("a failed owner helper keeps the socket closed and retries", async () => {
  await InboxLog(cwd);
  const state = InboxSession();
  const marker = join(cwd, `pi-owner-allow-${process.pid}`);
  const bin = WriteExecutable(join(cwd, `pi-owner-retry-${process.pid}.sh`),
    `#!/bin/sh\nif [ "$2" = hold ] && [ ! -e '${marker}' ]; then exit 1; fi\nexec '${executable}' "$@"\n`,
    NativeForward(`if (args[1] === "hold" && !fs.existsSync(${JSON.stringify(marker)})) process.exit(1);`));

  const text = source.split(JSON.stringify(executable)).join(JSON.stringify(bin))
    .replace("  RegisterTools();", "  globalThis.OwnerChild = () => owner?.child;\n  RegisterTools();");
  const { default: hooks } = await import(`data:text/javascript;base64,${Buffer.from(text).toString("base64")}`);
  const instance = InboxInstance(state, false, hooks);
  try {
    await instance.handlers.get("session_start")({}, state.ctx);
    await OwnerSleep(150);
    assert.equal(instance.sockets.length, 0, "failed ownership cannot open a hub socket");
    writeFileSync(marker, "go");
    await waitCount(instance.sockets, 1);
    fire(instance.sockets[0], { type: "connected", session_id: state.ctx.sessionManager.getSessionId() });
    fire(instance.sockets[0], { type: "notify", message: "helper recovered", id: "evt-helper-recovered" });
    assert.equal(recvsOf(instance.sockets[0]).filter((r) => r.id === "evt-helper-recovered").length, 1);
    const child = globalThis.OwnerChild();
    assert.equal(child.spawnfile, bin);
    assert.equal(child.exitCode, null);
    child.kill("SIGTERM");
    await waitCount(instance.sockets, 2);
    assert.equal(instance.sockets[0].readyState, 3, "losing the helper closes the old socket");
    fire(instance.sockets.at(-1), { type: "notify", message: "helper recovered", id: "evt-helper-recovered" });
    assert.equal(Injected(instance, "helper recovered"), 1, "a new holder reloads the tombstone");
  } finally {
    delete globalThis.OwnerChild;
    await instance.handlers.get("session_shutdown")({}, state.ctx);
  }
});

await test("an in-flight connect rechecks ownership after an identity change", async () => {
  await InboxLog(cwd);
  const a = InboxSessionAt(join(cwd, "pi-connect-owner-a"));
  const b = InboxSessionAt(join(cwd, "pi-connect-owner-b"));
  const two = await PinnedInbox(b);
  let one;
  const release = [];
  globalThis.OwnerConnectBarrier = () => new Promise((resolve) => release.push(resolve));
  try {
    await two.handlers.get("session_start")({}, b.ctx);
    await waitCount(two.sockets, 1);
    const text = source.replace("void Ensure().then(() => {", "void Ensure().then(async () => { await globalThis.OwnerConnectBarrier?.();");
    const { default: hooks } = await import(`data:text/javascript;base64,${Buffer.from(text).toString("base64")}`);
    one = InboxInstance(a, false, hooks);
    await one.handlers.get("session_start")({}, a.ctx);
    assert.equal(await waitUntil(() => release.length > 0), true);
    await one.handlers.get("session_start")({}, b.ctx);
    for (const resolve of release.splice(0)) resolve();
    await OwnerSleep(50);
    assert.equal(one.sockets.length, 0, "a connect resumed after switching to an unowned log must stay closed");
  } finally {
    delete globalThis.OwnerConnectBarrier;
    for (const resolve of release.splice(0)) resolve();
    await one?.handlers.get("session_shutdown")({}, b.ctx);
    await two.handlers.get("session_shutdown")({}, b.ctx);
  }
});

await test("a log read failure retries before the log becomes authoritative", async () => {
  const dir = await InboxLog(cwd);
  const state = InboxSession();
  const file = InboxLogFile(dir, state.id);
  mkdirSync(dirname(file), { recursive: true });
  writeFileSync(file, `${JSON.stringify({ t: "a", id: "evt-read-retry", at: Math.floor(Date.now() / 1000), session: state.ctx.sessionManager.getSessionId(), type: "notify", text: "read recovery" })}\n`);
  globalThis.OwnerReadFailure = true;
  const text = source.replace(/^const peerId = .*;$/m, `const peerId = ${JSON.stringify(state.id)};`)
    .replace("  readFileSync,", "  readFileSync as NativeReadFileSync,") + `
function readFileSync(path, ...rest) {
  if (globalThis.OwnerReadFailure && path === ${JSON.stringify(file)}) {
    throw Object.assign(new Error("cannot read accepted records"), { code: "EACCES" });
  }
  return NativeReadFileSync(path, ...rest);
}`;
  const { default: hooks } = await import(`data:text/javascript;base64,${Buffer.from(text).toString("base64")}`);
  const instance = InboxInstance(state, false, hooks);
  try {
    await instance.handlers.get("session_start")({}, state.ctx);
    globalThis.OwnerReadFailure = false;
    assert.equal(await waitUntil(() => Injected(instance, "read recovery") === 1), true,
      "a failed load must retry the durable records, not initialise an empty log");
  } finally {
    delete globalThis.OwnerReadFailure;
    await instance.handlers.get("session_shutdown")({}, state.ctx);
  }
});
for (const key of ["result", "mesage"]) {
  await test(`the ack tool rejects ${key} without closing the ask`, async () => {
    const ask = JSON.parse((await defs.amesh_ask.execute("ack-validation", {
      peer_name: peerId, query: "ACK field validation", watch: false,
    })).content[0].text);
    try {
      await assert.rejects(
        defs.amesh_ack.execute("bad-ack", { correlation_id: ask.correlation_id, [key]: "reply" }),
        (error) => {
          assert.match(error.message, new RegExp(`unknown argument "${key}"`));
          assert.match(error.message, /expected one of correlation_id, message, failed/);
          return true;
        },
      );
      assert.equal(AskVisible(peerId, ask.correlation_id), true, "rejected ACK leaves the ask open");
      const message = "完整回复\nsecond line";
      await defs.amesh_ack.execute("corrected-ack", { correlation_id: ask.correlation_id, message });
      const closed = JSON.parse(execFileSync(executable,
        ["peer", "wait", ask.correlation_id, "--timeout-seconds", "1"], { encoding: "utf8" }));
      assert.deepEqual([closed.open, closed.reply, closed.failed], [false, message, false]);
    } finally {
      if (AskVisible(peerId, ask.correlation_id)) {
        execFileSync(executable, ["peer", "ack", ask.correlation_id]);
      }
    }
  });
}
for (const tool of ["ask", "notify_peer"]) {
  for (const message of ["--help", "-h", "--- summary\n中文正文  "]) {
    await test(`the ${tool} tool preserves literal body ${JSON.stringify(message)}`, async () => {
      const state = InboxSessionAt(join(cwd, `literal-${tool}-${++inboxSessionIndex}`));
      const params = { peer_name: state.id, cross_circle: true };
      params[tool === "ask" ? "query" : "message"] = message;
      if (tool === "ask") {
        params.watch = false;
        if (message !== "--help") params.deadline_seconds = message === "-h" ? 0 : 60;
      }
      const result = JSON.parse((await defs[`amesh_${tool}`].execute("literal-body", params)).content[0].text);
      assert.equal(result.ok, true);
      const pending = JSON.parse(execFileSync(executable,
        ["peer", "asks", "--peer-id", state.id], { encoding: "utf8" }));
      if (tool === "ask") {
        const ask = pending.asks.find((ask) => ask.correlation_id === result.correlation_id);
        assert.equal(ask.text, message);
        assert.equal(ask.from_peer, peerId);
        if (params.deadline_seconds === undefined) assert.equal(result.watch_until, null);
        else assert.ok(result.watch_until > 0);
        execFileSync(executable, ["peer", "ack", result.correlation_id]);
      } else {
        assert.ok(pending.inbox.some((event) => event.message === message && event.from_peer === peerId));
      }
    });
  }
}
for (const message of ["--help", "-h", "--- summary\n中文正文"]) {
  await test(`the ack tool preserves literal message ${JSON.stringify(message)}`, async () => {
    const ask = JSON.parse((await defs.amesh_ask.execute("literal-ack", {
      peer_name: peerId, query: "literal ACK message", watch: false,
    })).content[0].text);
    await defs.amesh_ack.execute("literal-ack", { correlation_id: ask.correlation_id, message });
    const closed = JSON.parse(execFileSync(executable,
      ["peer", "wait", ask.correlation_id, "--timeout-seconds", "1"], { encoding: "utf8" }));
    assert.deepEqual([closed.open, closed.reply, closed.failed], [false, message, false]);
  });
}
for (const failed of [false, true]) {
  await test(`the ack tool preserves an empty message with failed=${failed}`, async () => {
    const ask = JSON.parse((await defs.amesh_ask.execute("empty-ack", {
      peer_name: peerId, query: "empty ACK message", watch: false,
    })).content[0].text);
    await defs.amesh_ack.execute("empty-ack", { correlation_id: ask.correlation_id, message: "", failed });
    const closed = JSON.parse(execFileSync(executable,
      ["peer", "wait", ask.correlation_id, "--timeout-seconds", "1"], { encoding: "utf8" }));
    assert.deepEqual([closed.open, closed.reply, closed.failed], [false, "", failed]);
  });
}
await test("the ack tool keeps bare and failed replies", async () => {
  for (const params of [{}, { message: "could not finish", failed: true }]) {
    const ask = JSON.parse((await defs.amesh_ask.execute("ack-compatible", {
      peer_name: peerId, query: "ACK compatibility", watch: false,
    })).content[0].text);
    await defs.amesh_ack.execute("valid-ack", { correlation_id: ask.correlation_id, ...params });
    const closed = JSON.parse(execFileSync(executable,
      ["peer", "wait", ask.correlation_id, "--timeout-seconds", "1"], { encoding: "utf8" }));
    assert.deepEqual([closed.open, closed.reply, closed.failed],
      [false, params.message ?? null, params.failed ?? false]);
  }
});
await test("MCP target errors reject without creating jobs and allow one corrected call", async () => {
  const Jobs = async () => JSON.parse((await defs.amesh_job_list.execute("jobs", {})).content[0].text);
  const before = await Jobs();
  let job;
  try {
    await assert.rejects(
      defs.amesh_job_create.execute("bad-target", { title: "target validation", assigned_peer: 42, watch: false }),
      (error) => {
        const detail = JSON.parse(error.message);
        assert.equal(detail.code, "INVALID_ARGUMENT");
        assert.equal(detail.field, "assigned_peer");
        assert.match(detail.hint, /no job was created/);
        assert.match(detail.hint, /resubmit/);
        return true;
      },
    );
    assert.deepEqual(await Jobs(), before);
    job = JSON.parse((await defs.amesh_job_create.execute("corrected-target", {
      title: "target validation", assigned_peer: peerId, watch: false,
    })).content[0].text);
    assert.equal(job.assigned_peer, peerId);
    assert.ok(job.ask_id);
    assert.equal((await Jobs()).length, before.length + 1);
  } finally {
    if (job) {
      execFileSync(executable, ["jobs", "cancel", job.job_id]);
      execFileSync(executable, ["jobs", "delete", job.job_id]);
    }
  }
});

/* ---- confirmation by session entry: Esc loss fix ---- */
function VerifyInstance(state, hooks = AmeshHooks) {
  const handlers = new Map();
  const users = [];
  const messages = [];
  const sockets = [];
  socketSink = sockets;
  hooks({
    on(event, handler) { handlers.set(event, handler); },
    sendMessage(message, options) { messages.push({ message, options }); },
    sendUserMessage(content, options) { users.push({ content, options }); },
    registerTool() {},
  });
  return { handlers, users, sockets, messages };
}

let verifySessionIndex = 0;
function VerifySession() {
  const history = [];
  const flags = { pending: false };
  const sessionId = `pi-verify-${++verifySessionIndex}`;
  const ctx = {
    cwd,
    sessionManager: {
      getSessionId: () => sessionId,
      getEntries: () => history,
      buildContextEntries: () => history,
    },
    hasPendingMessages: () => flags.pending,
    isIdle: () => true,
  };
  return { ctx, history, flags };
}

async function verifyStarted(state, instance) {
  await instance.handlers.get("session_start")({}, state.ctx);
  await waitCount(instance.sockets, 1);
  fire(instance.sockets[0], { type: "connected", session_id: state.ctx.sessionManager.getSessionId() });
}

function deliver(state, text) {
  state.history.push({ type: "message", message: { role: "user", content: [{ type: "text", text }] } });
}

function ReminderPeer(instance) {
  return JSON.parse(instance.sockets[0].sent[0]).peer_id;
}

function PendingFor(peer, cid) {
  const data = JSON.parse(execFileSync(executable, ["peer", "asks", "--peer-id", peer], { encoding: "utf8" }));
  return data.asks.find((ask) => ask.correlation_id === cid);
}

function TakeAsk(peer, text) {
  const ask = SendInbox({ id: peer }, "ask", text);
  const data = JSON.parse(execFileSync(executable, ["peer", "asks", "--peer-id", peer], { encoding: "utf8" }));
  const record = data.inbox.find((record) => record.correlation_id === ask.correlation_id);
  assert.ok(record, "fixture takes the real queued record");
  return { ...ask, record };
}

const settleEvent = { type: "agent_before_settle", outcome: "completed", entries: [], context: { canContinue: false } };

await test("shown follows the native steer marker before the settle reminder", async () => {
  const state = VerifySession();
  const instance = VerifyInstance(state);
  let ask;
  const request = http.request;
  http.request = function (options, ...args) {
    const req = request.call(this, options, ...args);
    if (options.path === "/asks/shown") {
      const end = req.end;
      req.end = function (...body) {
        setTimeout(() => end.apply(this, body), 150);
        return this;
      };
    }
    return req;
  };
  try {
    await verifyStarted(state, instance);
    const peer = ReminderPeer(instance);
    ask = TakeAsk(peer, "native shown before reminder");
    fire(instance.sockets[0], ask.record);
    assert.equal(instance.users.length, 1);
    await instance.handlers.get("agent_end")({}, state.ctx);
    assert.equal(PendingFor(peer, ask.correlation_id).shown, false, "send is not native evidence");
    assert.equal(await instance.handlers.get("agent_before_settle")(settleEvent, state.ctx), undefined, "carried asks are not listed");
    /* the marker lands after agent_end's carried-only read, before settlement; no timer
    or second agent_end is needed to arm the reminder and finish its shown report. */
    deliver(state, instance.users[0].content);
    const reminder = await instance.handlers.get("agent_before_settle")(settleEvent, state.ctx);
    assert.equal(PendingFor(peer, ask.correlation_id).shown, true, "the native marker is reported before the hook rereads");
    assert.match(reminder?.entries[0].content ?? "", new RegExp(ask.correlation_id));
    assert.doesNotMatch(reminder.entries[0].content, /native shown before reminder/);
  } finally {
    http.request = request;
    if (ask) execFileSync(executable, ["peer", "ack", ask.correlation_id]);
    await instance.handlers.get("session_shutdown")({}, state.ctx);
  }
});

await test("a shown report that gets no response cannot hold up a hook indefinitely", async () => {
  const state = VerifySession();
  /* only here a report gets no more than the two seconds of the plugin */
  const text = source.replace(/setTimeout\(resolve, \d+\)/, "setTimeout(resolve, 2000)");
  assert.notEqual(text, source, "the other tests lengthen this limit");
  const { default: hooks } = await import(`data:text/javascript;base64,${Buffer.from(text).toString("base64")}`);
  const instance = VerifyInstance(state, hooks);
  let first, second, accepted = 0;
  const blackhole = http.createServer((req) => { accepted += 1; req.resume(); });
  await new Promise((resolve) => blackhole.listen(0, "127.0.0.1", resolve));
  const request = http.request;
  http.request = function (options, ...args) {
    return request.call(this, options.path === "/asks/shown"
      ? { ...options, host: "127.0.0.1", port: blackhole.address().port, signal: undefined } : options, ...args);
  };
  try {
    await verifyStarted(state, instance);
    const peer = ReminderPeer(instance);
    first = TakeAsk(peer, "first unresponsive shown");
    fire(instance.sockets[0], first.record);
    deliver(state, instance.users[0].content);
    instance.handlers.get("message_start")({ message: { role: "user", content: instance.users[0].content } }, state.ctx);
    assert.ok(await waitUntil(() => accepted === 1), "the first report is blocked at the server");
    second = TakeAsk(peer, "second unresponsive shown");
    fire(instance.sockets[0], second.record);
    deliver(state, instance.users[1].content);
    /* without its own time limit a report never ends, so a hook that waits for one never returns */
    await instance.handlers.get("agent_end")({}, state.ctx);
    for (const ask of [first, second]) {
      assert.equal(PendingFor(peer, ask.correlation_id).shown, false, "the failed report leaves the full-text fallback");
    }
  } finally {
    http.request = request;
    await instance.handlers.get("session_shutdown")({}, state.ctx);
    blackhole.closeAllConnections();
    await new Promise((resolve) => blackhole.close(resolve));
    for (const ask of [first, second]) if (ask) execFileSync(executable, ["peer", "ack", ask.correlation_id]);
  }
});

await test("an abandoned steer marker retires the transport but does not report shown", async () => {
  const state = VerifySession();
  state.ctx.sessionManager.buildContextEntries = () => [];
  const instance = VerifyInstance(state);
  let ask;
  try {
    await verifyStarted(state, instance);
    const peer = ReminderPeer(instance);
    ask = TakeAsk(peer, "abandoned steer");
    fire(instance.sockets[0], ask.record);
    deliver(state, instance.users[0].content);
    await instance.handlers.get("agent_end")({}, state.ctx);
    assert.equal(PendingFor(peer, ask.correlation_id).shown, false, "the current context has no marker");
    await instance.handlers.get("agent_settled")({}, state.ctx);
    assert.equal(instance.users.length, 1, "the old branch still proves native transport delivery");
    const done = InboxRows(process.env.PI_CODING_AGENT_DIR, peer);
    assert.ok(done.some((row) => row.t === "d" && row.id === ask.record.id));
  } finally {
    if (ask) execFileSync(executable, ["peer", "ack", ask.correlation_id]);
    await instance.handlers.get("session_shutdown")({}, state.ctx);
  }
});

await test("an exact reminder in an abandoned branch does not report shown", async () => {
  const state = VerifySession();
  const current = [];
  state.ctx.sessionManager.buildContextEntries = () => current;
  const instance = VerifyInstance(state);
  let ask;
  try {
    await verifyStarted(state, instance);
    const peer = ReminderPeer(instance);
    ask = TakeAsk(peer, "abandoned reminder");
    await instance.handlers.get("agent_end")({}, state.ctx);
    const reminder = await instance.handlers.get("agent_before_settle")(settleEvent, state.ctx);
    assert.match(reminder?.entries[0].content ?? "", /abandoned reminder/);
    state.history.push(reminder.entries[0]);
    await instance.handlers.get("agent_end")({}, state.ctx);
    assert.equal(PendingFor(peer, ask.correlation_id).shown, false, "the draft is in another branch");
    current.push(reminder.entries[0]);
    await instance.handlers.get("agent_end")({}, state.ctx);
    assert.equal(PendingFor(peer, ask.correlation_id).shown, true, "the current branch now carries the draft");
  } finally {
    if (ask) execFileSync(executable, ["peer", "ack", ask.correlation_id]);
    await instance.handlers.get("session_shutdown")({}, state.ctx);
  }
});

await test("ordinary hooks do not copy session history with nothing to verify", async () => {
  const state = VerifySession();
  let reads = 0;
  state.ctx.sessionManager.getEntries = () => { reads += 1; return state.history; };
  state.ctx.sessionManager.buildContextEntries = () => { reads += 1; return state.history; };
  const instance = VerifyInstance(state);
  try {
    await verifyStarted(state, instance);
    reads = 0;
    await instance.handlers.get("before_agent_start")({}, state.ctx);
    await instance.handlers.get("agent_end")({}, state.ctx);
    assert.equal(reads, 0);
  } finally {
    await instance.handlers.get("session_shutdown")({}, state.ctx);
  }
});

await test("a second steer preserves native evidence of the first before the timer", async () => {
  const state = VerifySession();
  const instance = VerifyInstance(state);
  let first, second;
  try {
    await verifyStarted(state, instance);
    const peer = ReminderPeer(instance);
    first = TakeAsk(peer, "first native batch");
    second = TakeAsk(peer, "second native batch");
    fire(instance.sockets[0], first.record);
    fire(instance.sockets[0], second.record);
    assert.equal(instance.users.length, 1);
    deliver(state, instance.users[0].content);
    instance.handlers.get("message_start")({ message: { role: "user", content: instance.users[0].content } }, state.ctx);
    assert.equal(instance.users.length, 2);
    deliver(state, instance.users[1].content);
    await instance.handlers.get("agent_end")({}, state.ctx);
    assert.equal(PendingFor(peer, first.correlation_id).shown, true);
    assert.equal(PendingFor(peer, second.correlation_id).shown, true);
  } finally {
    for (const ask of [first, second]) if (ask) execFileSync(executable, ["peer", "ack", ask.correlation_id]);
    await instance.handlers.get("session_shutdown")({}, state.ctx);
  }
});

await test("a whole reminder is reported only after its own custom entry lands", async () => {
  const state = VerifySession();
  const instance = VerifyInstance(state);
  let ask;
  try {
    await verifyStarted(state, instance);
    const peer = ReminderPeer(instance);
    ask = TakeAsk(peer, "whole native reminder");
    await instance.handlers.get("agent_end")({}, state.ctx);
    const reminder = await instance.handlers.get("agent_before_settle")(settleEvent, state.ctx);
    assert.match(reminder?.entries[0].content ?? "", /whole native reminder/);
    assert.equal(PendingFor(peer, ask.correlation_id).shown, false);
    state.history.push({ type: "custom_message", customType: "amesh-reminder", content: "Pending asks: old" });
    await instance.handlers.get("agent_settled")({}, state.ctx);
    await new Promise((resolve) => setTimeout(resolve, 100));
    assert.equal(PendingFor(peer, ask.correlation_id).shown, false, "an old custom entry is not evidence");
    state.history.push({ ...reminder.entries[0], content: "changed by another extension" });
    await instance.handlers.get("agent_end")({}, state.ctx);
    assert.equal(PendingFor(peer, ask.correlation_id).shown, false, "the marker alone does not prove the whole text");
    state.history.push(reminder.entries[0]);
    await instance.handlers.get("agent_end")({}, state.ctx);
    assert.equal(PendingFor(peer, ask.correlation_id).shown, true, "the exact delayed entry is evidence");
  } finally {
    if (ask) execFileSync(executable, ["peer", "ack", ask.correlation_id]);
    await instance.handlers.get("session_shutdown")({}, state.ctx);
  }
});

await test("a draft from the previous session cannot report shown in the replacement", async () => {
  const state = VerifySession();
  const other = VerifySession();
  const instance = VerifyInstance(state);
  const sent = [];
  const request = http.request;
  let ask, steer;
  http.request = function (options, ...args) {
    const req = request.call(this, options, ...args);
    if (options.path === "/asks/shown") {
      const end = req.end;
      req.end = function (body, ...xs) {
        sent.push(JSON.parse(body));
        return end.call(this, body, ...xs);
      };
    }
    return req;
  };
  try {
    await verifyStarted(state, instance);
    const peer = ReminderPeer(instance);
    ask = TakeAsk(peer, "stale draft");
    await instance.handlers.get("agent_end")({}, state.ctx);
    const reminder = await instance.handlers.get("agent_before_settle")(settleEvent, state.ctx);
    assert.match(reminder?.entries[0].content ?? "", /stale draft/);
    steer = TakeAsk(peer, "stale steer");
    fire(instance.sockets[0], steer.record);
    assert.equal(instance.users.length, 1);
    await instance.handlers.get("before_agent_start")({}, other.ctx);
    other.history.push(reminder.entries[0]);
    deliver(other, instance.users[0].content);
    await instance.handlers.get("message_end")({}, other.ctx);
    await instance.handlers.get("agent_settled")({}, other.ctx);
    await instance.handlers.get("agent_end")({}, other.ctx);
    await new Promise((resolve) => setTimeout(resolve, 100));
    assert.ok(!sent.some((row) => row.correlation_ids.includes(ask.correlation_id) ||
      row.correlation_ids.includes(steer.correlation_id)), "neither session reports the old draft or steer");
  } finally {
    http.request = request;
    for (const old of [ask, steer]) if (old) execFileSync(executable, ["peer", "ack", old.correlation_id]);
    await instance.handlers.get("session_shutdown")({}, other.ctx);
  }
});

await test("tree restoration reads only the current branch; one missing shown ask returns whole", async () => {
  const state = VerifySession();
  const instance = VerifyInstance(state);
  const asks = [];
  let current = [];
  let leaf = "branch-a";
  state.ctx.sessionManager.getLeafId = () => leaf;
  state.ctx.sessionManager.buildContextEntries = () => current;
  const request = http.request;
  let reports = 0;
  http.request = function (options, ...args) {
    if (options.path === "/asks/shown") reports++;
    return request.call(this, options, ...args);
  };
  try {
    await verifyStarted(state, instance);
    const peer = ReminderPeer(instance);
    const retained = TakeAsk(peer, "tree retained original");
    const lost = TakeAsk(peer, "tree lost original");
    asks.push(retained, lost);
    const report = await fetch(`http://${process.env.AMESH_BIND}/asks/shown`, {
      method: "POST",
      headers: { authorization: `Bearer ${process.env.AMESH_TOKEN}`, "content-type": "application/json" },
      body: JSON.stringify({ peer_id: peer, session_id: state.ctx.sessionManager.getSessionId(),
        correlation_ids: asks.map((ask) => ask.correlation_id) }),
    });
    assert.equal(report.status, 200);
    const wrapper = (ask) => ({ type: "message", message: { role: "user",
      content: `<peer-message from="@${ask.record.from_peer}" to="@${peer}" type="ask" correlation-id="${ask.correlation_id}" record-id="${ask.record.id}">\n${ask.record.text}\n</peer-message>` } });
    const primer = { type: "custom_message", customType: "amesh", content: "amesh: existing primer" };
    const old = wrapper(lost);
    state.history.push(primer, wrapper(retained), old);
    current = [primer, wrapper(retained), { type: "message", message: { role: "assistant", content: old.message.content } }];
    instance.messages.length = 0;
    const queued = await HubQueued(peer);
    await instance.handlers.get("session_tree")({}, state.ctx);
    assert.equal(instance.messages.length, 1);
    const restored = instance.messages[0];
    assert.match(restored.message.content, /tree lost original/);
    assert.doesNotMatch(restored.message.content, /tree retained original/);
    assert.match(restored.message.content, /context restored after session-tree navigation/);
    assert.deepEqual(restored.options, { triggerTurn: false });
    assert.equal(await HubQueued(peer), queued);
    assert.equal(instance.users.length, 0);
    assert.equal(reports, 0, "a send is not a native presentation");
    current.push({ type: "custom_message", ...restored.message });
    await instance.handlers.get("agent_end")({}, state.ctx);
    assert.equal(reports, 1, "the exact native entry proves the restored text");
    instance.messages.length = 0;
    await instance.handlers.get("session_tree")({}, state.ctx);
    assert.equal(instance.messages.length, 0, "a second tree event on the same leaf adds nothing");
    leaf = "branch-b";
    instance.messages.length = 0;
    await instance.handlers.get("session_tree")({}, state.ctx);
    assert.equal(instance.messages.length, 0, "the branch already carries both whole texts");
    current = state.history;
    leaf = "branch-old";
    await instance.handlers.get("session_tree")({}, state.ctx);
    assert.equal(instance.messages.length, 0, "the original branch carries both raw messages");
    current = [wrapper(retained), old];
    leaf = "no-primer";
    await instance.handlers.get("session_tree")({}, state.ctx);
    assert.equal(instance.messages.length, 1, "only the missing primer is appended");
    assert.equal(instance.messages[0].message.customType, "amesh");
    assert.doesNotMatch(instance.messages[0].message.content, /tree lost original|tree retained original/);
    instance.messages.length = 0;
    state.ctx.sessionManager.buildContextEntries = undefined;
    await instance.handlers.get("session_tree")({}, state.ctx);
    assert.equal(instance.messages.length, 0, "unknown projection retains the footer fallback");
  } finally {
    http.request = request;
    for (const ask of asks) execFileSync(executable, ["peer", "ack", ask.correlation_id]);
    await instance.handlers.get("session_shutdown")({}, state.ctx);
  }
});

await test("tree restoration keeps the other missing ask when one arrives during the read", async () => {
  const state = VerifySession();
  const instance = VerifyInstance(state);
  const asks = [];
  let leaf = "branch-origin", reads = 0, current = [];
  let arrival;
  state.ctx.sessionManager.getLeafId = () => leaf;
  state.ctx.sessionManager.buildContextEntries = () => {
    if (++reads === 4 && arrival) {
      current.push(arrival);
      leaf = arrival.id;
    }
    return current;
  };
  try {
    await verifyStarted(state, instance);
    const peer = ReminderPeer(instance);
    const first = TakeAsk(peer, "arriving while reading");
    const second = TakeAsk(peer, "still missing while reading");
    asks.push(first, second);
    const reported = await fetch(`http://${process.env.AMESH_BIND}/asks/shown`, {
      method: "POST",
      headers: { authorization: `Bearer ${process.env.AMESH_TOKEN}`, "content-type": "application/json" },
      body: JSON.stringify({ peer_id: peer, session_id: state.ctx.sessionManager.getSessionId(),
        correlation_ids: asks.map((ask) => ask.correlation_id) }),
    });
    assert.equal(reported.status, 200);
    current = [{ id: leaf, type: "custom_message", customType: "amesh", content: "amesh: existing primer" }];
    arrival = { id: "branch-new", type: "message", message: { role: "user",
      content: `<peer-message from="@${first.record.from_peer}" to="@${peer}" type="ask" correlation-id="${first.correlation_id}">\n${first.record.text}\n</peer-message>` } };
    reads = 0;
    instance.messages.length = 0;
    await instance.handlers.get("session_tree")({}, state.ctx);
    assert.equal(leaf, arrival.id, "the arrival advanced the same branch");
    assert.equal(instance.messages.length, 1);
    assert.match(instance.messages[0].message.content, /still missing while reading/);
    assert.doesNotMatch(instance.messages[0].message.content, /arriving while reading/);
  } finally {
    for (const ask of asks) execFileSync(executable, ["peer", "ack", ask.correlation_id]);
    await instance.handlers.get("session_shutdown")({}, state.ctx);
  }
});

await test("tree evidence requires complete native wrappers or whole native pending rows", async () => {
  const state = VerifySession();
  const instance = VerifyInstance(state);
  let ask;
  let current = [], leaf = "evidence";
  state.ctx.sessionManager.getLeafId = () => leaf;
  state.ctx.sessionManager.buildContextEntries = () => current;
  try {
    await verifyStarted(state, instance);
    const peer = ReminderPeer(instance);
    ask = TakeAsk(peer, "escaped & <body>\nsecond line");
    const reported = await fetch(`http://${process.env.AMESH_BIND}/asks/shown`, {
      method: "POST",
      headers: { authorization: `Bearer ${process.env.AMESH_TOKEN}`, "content-type": "application/json" },
      body: JSON.stringify({ peer_id: peer, session_id: state.ctx.sessionManager.getSessionId(),
        correlation_ids: [ask.correlation_id] }),
    });
    assert.equal(reported.status, 200);
    const raw = `<peer-message from="@${ask.record.from_peer}" to="@${peer}" type="ask" correlation-id="${ask.correlation_id}" record-id="${ask.record.id}">\nescaped &amp; &lt;body>\nsecond line\n</peer-message>`;
    const other = '<peer-message from="@other" to="@me" type="notify">\nother\n</peer-message>';
    const native = (content, role = "user") => ({ type: "message", message: { role, content } });
    const pending = (row) => ({ type: "custom_message", customType: "amesh-reminder",
      content: `Pending asks:\n${JSON.stringify([row], null, 2)}` });
    const row = { correlation_id: ask.correlation_id, from_peer: ask.record.from_peer, text: ask.record.text };
    const cases = [
      ["exact escaped native wrapper", native(raw), false],
      ["native multi-record batch", native(other + "\n\n" + raw), false],
      ["prefix text", native("quoted:\n" + raw), true],
      ["suffix text", native(raw + "\ncomment"), true],
      ["changed separator", native(other + "\n" + raw), true],
      ["assistant quote", native(raw, "assistant"), true],
      ["tool quote", native(raw, "toolResult"), true],
      ["truncated native body", native(raw.replace("second line", "")), true],
      ["unescaped body", native(raw.replace("&amp;", "&")), true],
      ["whole native pending row", pending(row), false],
      ["CID-only native row", pending({ correlation_id: ask.correlation_id, from_peer: ask.record.from_peer }), true],
      ["truncated native row", pending({ ...row, text: "escaped &" }), true],
    ];
    for (const [name, entry, missing] of cases) {
      leaf = name;
      current = [{ type: "custom_message", customType: "amesh", content: "amesh: existing primer" }, entry];
      instance.messages.length = 0;
      await instance.handlers.get("session_tree")({}, state.ctx);
      assert.equal(instance.messages.length, missing ? 1 : 0, name);
    }
  } finally {
    if (ask) execFileSync(executable, ["peer", "ack", ask.correlation_id]);
    await instance.handlers.get("session_shutdown")({}, state.ctx);
  }
});

await test("manual compaction appends restored asks and only the missing primer without a turn", async () => {
  const state = VerifySession();
  const instance = VerifyInstance(state);
  let ask;
  try {
    await verifyStarted(state, instance);
    const peer = ReminderPeer(instance);
    ask = TakeAsk(peer, "compact whole original");
    instance.messages.length = 0;
    await instance.handlers.get("session_compact")({ reason: "manual", willRetry: false }, state.ctx);
    assert.equal(instance.messages.length, 2, "primer and restore");
    assert.equal(instance.messages[0].message.customType, "amesh");
    const restore = instance.messages[1].message;
    assert.match(restore.content, /Pending asks:/);
    assert.match(restore.content, /compact whole original/);
    assert.ok(instance.messages.every(({ options }) => !options?.triggerTurn), "manual compact must not start a turn");
    assert.equal(PendingFor(peer, ask.correlation_id).shown, false, "append call alone is not evidence");
    for (const { message } of instance.messages) state.history.push({ type: "custom_message", ...message });
    await instance.handlers.get("agent_end")({}, state.ctx);
    assert.equal(PendingFor(peer, ask.correlation_id).shown, true, "the restored entry landed");
    instance.messages.length = 0;
    await instance.handlers.get("session_compact")({ reason: "overflow", willRetry: true }, state.ctx);
    assert.equal(instance.messages.length, 1, "a kept primer does not get sent again");
    assert.match(instance.messages[0].message.content, /context restored/);
    assert.deepEqual(instance.messages[0].options, { deliverAs: "steer" }, "overflow retries the existing turn, without starting another");
    instance.messages.length = 0;
    state.ctx.isIdle = () => false;
    await instance.handlers.get("session_compact")({ reason: "threshold", willRetry: false }, state.ctx);
    assert.equal(instance.messages.length, 1);
    assert.deepEqual(instance.messages[0].options, { deliverAs: "steer" }, "threshold compaction inside a run steers into that run");
  } finally {
    if (ask) execFileSync(executable, ["peer", "ack", ask.correlation_id]);
    await instance.handlers.get("session_shutdown")({}, state.ctx);
  }
});

for (const [reason, willRetry] of [["overflow", true], ["threshold", false]]) {
  await test(`a ${reason} compaction steers its missing primer and restored ask as one entry`, async () => {
    const state = VerifySession();
    state.ctx.isIdle = () => false;
    const instance = VerifyInstance(state);
    let ask;
    try {
      await verifyStarted(state, instance);
      const peer = ReminderPeer(instance);
      ask = TakeAsk(peer, `${reason} together`);
      instance.messages.length = 0;
      await instance.handlers.get("session_compact")({ reason, willRetry }, state.ctx);
      assert.equal(instance.messages.length, 1, "one-at-a-time steering must deliver both in the next message");
      const { message, options } = instance.messages[0];
      assert.deepEqual(options, { deliverAs: "steer" });
      assert.equal(message.customType, "amesh", "the restored primer remains recognizable later");
      assert.match(message.content, /you are .* in circle/);
      assert.match(message.content, /Pending asks:/);
      assert.match(message.content, new RegExp(`${reason} together`));
      assert.equal(PendingFor(peer, ask.correlation_id).shown, false, "steer itself is not presentation evidence");
      state.history.push({ type: "custom_message", ...message });
      await instance.handlers.get("agent_end")({}, state.ctx);
      assert.equal(PendingFor(peer, ask.correlation_id).shown, true, "the single combined native entry is evidence");
    } finally {
      if (ask) execFileSync(executable, ["peer", "ack", ask.correlation_id]);
      await instance.handlers.get("session_shutdown")({}, state.ctx);
    }
  });
}

await test("an Esc-cleared steer is reinjected and enters the session exactly once", async () => {
  const state = VerifySession();
  const instance = VerifyInstance(state);
  try {
    await verifyStarted(state, instance);
    fire(instance.sockets[0], { type: "notify", message: "esc loses me", id: "rec-esc-1", from_peer: "amesh-codex" });
    assert.equal(instance.users.length, 1);
    assert.match(instance.users[0].content, /record-id="rec-esc-1"/);
    /* Esc: the queue was cleared, so pi holds nothing and nothing lands in the tree */
    await instance.handlers.get("agent_settled")({ aborted: true }, state.ctx);
    assert.equal(instance.users.length, 2, "the cleared steer is reinjected");
    assert.match(instance.users[1].content, /record-id="rec-esc-1"/);
    /* the reinjection lands as an appended entry; the marker confirms it */
    deliver(state, instance.users[1].content);
    await instance.handlers.get("message_end")({}, state.ctx);
    await new Promise((resolve) => setTimeout(resolve, 80));
    await instance.handlers.get("agent_settled")({}, state.ctx);
    assert.equal(instance.users.length, 2, "a confirmed entry never reinjects");
    fire(instance.sockets[0], { type: "notify", message: "esc loses me", id: "rec-esc-1", from_peer: "amesh-codex" });
    await instance.handlers.get("agent_settled")({}, state.ctx);
    assert.equal(instance.users.length, 2, "a replay of a confirmed record is acknowledged, not injected");
    assert.equal(state.history.filter((entry) => EntryTextFor(entry).includes('record-id="rec-esc-1"')).length, 1,
      "the session holds the message exactly once");
  } finally {
    await instance.handlers.get("session_shutdown")({}, state.ctx);
  }
});

await test("an abort that keeps the queue waiting is not reinjected", async () => {
  const state = VerifySession();
  const instance = VerifyInstance(state);
  try {
    await verifyStarted(state, instance);
    fire(instance.sockets[0], { type: "notify", message: "plain abort keeps me", id: "rec-abort-1", from_peer: "amesh-codex" });
    assert.equal(instance.users.length, 1);
    /* a plain abort leaves the text queued inside pi: it delivers in the next run */
    state.flags.pending = true;
    await instance.handlers.get("agent_settled")({ aborted: true }, state.ctx);
    assert.equal(instance.users.length, 1, "no reinjection while pi's own queue holds the text");
    state.flags.pending = false;
    deliver(state, instance.users[0].content);
    await instance.handlers.get("message_end")({}, state.ctx);
    await new Promise((resolve) => setTimeout(resolve, 80));
    await instance.handlers.get("agent_settled")({}, state.ctx);
    assert.equal(instance.users.length, 1, "delivery out of pi's queue confirms the record");
    fire(instance.sockets[0], { type: "notify", message: "plain abort keeps me", id: "rec-abort-1", from_peer: "amesh-codex" });
    await instance.handlers.get("agent_settled")({}, state.ctx);
    assert.equal(instance.users.length, 1, "a replay of the confirmed record injects nothing");
  } finally {
    await instance.handlers.get("session_shutdown")({}, state.ctx);
  }
});

await test("a rewritten marker leaves the record unconfirmed", async () => {
  const state = VerifySession();
  const instance = VerifyInstance(state);
  try {
    await verifyStarted(state, instance);
    fire(instance.sockets[0], { type: "notify", message: "rewrite drops my marker", id: "rec-miss-1", from_peer: "amesh-codex" });
    assert.equal(instance.users.length, 1);
    /* an input extension delivered the text but the marker is gone: the entry cannot confirm it */
    deliver(state, instance.users[0].content.replace(/ record-id="rec-miss-1"/, ""));
    await instance.handlers.get("message_end")({}, state.ctx);
    await new Promise((resolve) => setTimeout(resolve, 80));
    await instance.handlers.get("agent_settled")({}, state.ctx);
    assert.equal(instance.users.length, 2, "an unconfirmed record is reinjected");
    fire(instance.sockets[0], { type: "notify", message: "rewrite drops my marker", id: "rec-miss-1", from_peer: "amesh-codex" });
    assert.equal(instance.users.length, 2, "the replay is acknowledged without a second injection");
  } finally {
    await instance.handlers.get("session_shutdown")({}, state.ctx);
  }
});

await test("reinjection stops after three attempts and other messages still deliver", async () => {
  const state = VerifySession();
  const instance = VerifyInstance(state);
  const logsBefore = ameshLogs.length;
  try {
    await verifyStarted(state, instance);
    fire(instance.sockets[0], { type: "notify", message: "never lands", id: "rec-cap-1", from_peer: "amesh-codex" });
    assert.equal(instance.users.length, 1);
    for (let round = 0; round < 5; round++) {
      await instance.handlers.get("agent_settled")({ aborted: true }, state.ctx);
    }
    assert.equal(instance.users.length, 4, "one send plus exactly three reinjections");
    const warns = ameshLogs.slice(logsBefore).filter((line) => line.includes("rec-cap-1 was never confirmed"));
    assert.equal(warns.length, 1, "the exhausted record warns once");
    fire(instance.sockets[0], { type: "notify", message: "still flows", id: "rec-cap-2", from_peer: "amesh-codex" });
    assert.equal(instance.users.length, 5, "other messages keep delivering");
    assert.match(instance.users[4].content, /record-id="rec-cap-2"/);
  } finally {
    await instance.handlers.get("session_shutdown")({}, state.ctx);
  }
});

await test("a replay whose journal was swept is checked against the session it was owed to", async () => {
  const dir = await InboxLog(cwd);
  const state = VerifySession();
  const first = VerifyInstance(state);
  let second = null;
  try {
    await verifyStarted(state, first);
    const connect = JSON.parse(first.sockets[0].sent[0]);
    assert.equal(connect.mark_replay, true, "the connect frame asks the hub to mark replays");
    for (const [id, message] of [["rec-swept-1", "landed marked"], ["rec-swept-2", "landed unmarked"]]) {
      fire(first.sockets[0], { type: "notify", message, id, from_peer: "amesh-codex", replay: false });
      deliver(state, first.users.at(-1).content);
      await first.handlers.get("message_end")({}, state.ctx);
      await new Promise((resolve) => setTimeout(resolve, 80));
      await first.handlers.get("agent_settled")({}, state.ctx);
    }
    assert.equal(first.users.length, 2);
    await first.handlers.get("session_shutdown")({}, state.ctx);
    /* what the hub's sweep leaves of a journal no window holds */
    rmSync(InboxLogFile(dir, connect.peer_id));
    second = VerifyInstance(state);
    await verifyStarted(state, second);
    fire(second.sockets[0], { type: "notify", message: "landed marked", id: "rec-swept-1", from_peer: "amesh-codex", replay: true });
    fire(second.sockets[0], { type: "notify", message: "landed unmarked", id: "rec-swept-2", from_peer: "amesh-codex" });
    fire(second.sockets[0], { type: "notify", message: "never landed", id: "rec-swept-3", from_peer: "amesh-codex", replay: true });
    assert.deepEqual(
      recvsOf(second.sockets[0]).map((frame) => frame.id),
      ["rec-swept-1", "rec-swept-2", "rec-swept-3"],
      "every replay is acknowledged once",
    );
    assert.equal(Injected(second, "landed marked"), 0, "a replay the session holds is not injected again");
    assert.equal(Injected(second, "landed unmarked"), 0, "a frame the hub did not mark is checked the same way");
    assert.equal(Injected(second, "never landed"), 1, "a replay the session lacks is injected");
    const done = readFileSync(InboxLogFile(dir, connect.peer_id), "utf8")
      .split("\n")
      .filter(Boolean)
      .map((line) => JSON.parse(line))
      .filter((row) => row.t === "d")
      .map((row) => row.id);
    assert.ok(done.includes("rec-swept-1") && done.includes("rec-swept-2"), "an answered replay leaves a done row");
  } finally {
    await second?.handlers.get("session_shutdown")({}, state.ctx);
    await first.handlers.get("session_shutdown")({}, state.ctx);
  }
});

await test("a replay is matched against the whole session file, in user messages only", async () => {
  const dir = await InboxLog(cwd);
  const state = VerifySession();
  const first = VerifyInstance(state);
  let second = null;
  try {
    await verifyStarted(state, first);
    const connect = JSON.parse(first.sockets[0].sent[0]);
    fire(first.sockets[0], { type: "notify", message: "deep plain", id: "rec-deep-1", from_peer: "amesh-codex", replay: false });
    deliver(state, first.users.at(-1).content);
    await first.handlers.get("message_end")({}, state.ctx);
    await new Promise((resolve) => setTimeout(resolve, 80));
    await first.handlers.get("agent_settled")({}, state.ctx);
    fire(first.sockets[0], { type: "notify", message: "deep escaped", id: 'rec-deep-2"&', from_peer: "amesh-codex", replay: false });
    deliver(state, first.users.at(-1).content);
    await first.handlers.get("message_end")({}, state.ctx);
    await new Promise((resolve) => setTimeout(resolve, 80));
    assert.equal(first.users.length, 2);
    /* a long run after both, then a tool that printed the header of a record pi never took */
    for (let i = 0; i < 450; i++) {
      state.history.push({ type: "message", message: { role: "assistant", content: [{ type: "text", text: `step ${i}` }] } });
    }
    state.history.push({ type: "message", message: { role: "toolResult", content: [{ type: "text", text: '<peer-message record-id="rec-deep-3">' }] } });
    await first.handlers.get("session_shutdown")({}, state.ctx);
    rmSync(InboxLogFile(dir, connect.peer_id));
    /* compaction leaves the old marker in the session file but outside the model's view. */
    state.ctx.sessionManager.buildContextEntries = () => [];
    second = VerifyInstance(state);
    await verifyStarted(state, second);
    fire(second.sockets[0], { type: "notify", message: "deep plain", id: "rec-deep-1", from_peer: "amesh-codex", replay: true });
    fire(second.sockets[0], { type: "notify", message: "deep escaped", id: 'rec-deep-2"&', from_peer: "amesh-codex", replay: true });
    fire(second.sockets[0], { type: "notify", message: "only quoted", id: "rec-deep-3", from_peer: "amesh-codex", replay: true });
    assert.equal(Injected(second, "deep plain"), 0, "a marker more than 400 entries back still answers the replay");
    assert.equal(Injected(second, "deep escaped"), 0, "the lookup escapes the id the way the marker was written");
    assert.equal(Injected(second, "only quoted"), 1, "a marker quoted outside a user message does not count");
  } finally {
    await second?.handlers.get("session_shutdown")({}, state.ctx);
    await first.handlers.get("session_shutdown")({}, state.ctx);
  }
});


function EntryTextFor(entry) {
  const content = entry?.message?.content;
  if (typeof content === "string") {
    return content;
  }
  if (Array.isArray(content)) {
    return content.map((part) => (typeof part?.text === "string" ? part.text : "")).join("");
  }
  return "";
}

await test("the confirmation fix adds no local database files", async () => {
  const stateDirectory = dirname(process.env.AMESH_STATE);
  const state = VerifySession();
  const instance = VerifyInstance(state);
  const before = readdirSync(stateDirectory).filter((name) => /\.(db|sqlite|sqlite3)$/i.test(name));
  try {
    await verifyStarted(state, instance);
    fire(instance.sockets[0], { type: "notify", message: "no db files", id: "rec-nodb-1", from_peer: "amesh-codex" });
    assert.equal(instance.users.length, 1);
    await instance.handlers.get("agent_settled")({ aborted: true }, state.ctx);
    deliver(state, instance.users[1].content);
    await instance.handlers.get("message_end")({}, state.ctx);
    await new Promise((resolve) => setTimeout(resolve, 80));
    await instance.handlers.get("agent_settled")({}, state.ctx);
    const after = readdirSync(stateDirectory).filter((name) => /\.(db|sqlite|sqlite3)$/i.test(name));
    assert.deepEqual(after, before, "the fix must not add *.db or *.sqlite files");
  } finally {
    await instance.handlers.get("session_shutdown")({}, state.ctx);
  }
});

} finally {
  await ShutdownAll();
}
