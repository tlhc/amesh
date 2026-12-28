import assert from "node:assert/strict";
import childProcess, { execFileSync } from "node:child_process";
import http from "node:http";
import net from "node:net";
import { syncBuiltinESMExports } from "node:module";
import { once } from "node:events";
import { mkdir, readFile } from "node:fs/promises";
import { join } from "node:path";
import { test } from "node:test";
import { Beats, CLOSED, Lengthen, NeverOpens, Patience, STUCK, Until } from "./node_fixture.mjs";

if (!process.env.AMESH_STATE || !process.env.AMESH_BIND) {
  console.error(
    "amesh harness: AMESH_STATE and AMESH_BIND must both point at a sandbox, or a hand-started run writes into your home or reaches your daemon on the default bind; run this harness through cargo test",
  );
  process.exit(1);
}
const [pluginPath, executable, cwd] = process.argv.slice(2);
/* the hub's greeting */
const source = Lengthen(await readFile(pluginPath, "utf8"), "setTimeout(() => socket.close(), 12000)");
const wsFrames = JSON.parse(await readFile(new URL("./ws_frames.json", import.meta.url), "utf8"));
const commands = [];
const Shipped = AbortSignal.timeout;
Patience();
const Beat = Beats();
const originalExecFile = childProcess.execFile;
let onRegistration, onClose, onLookup;
let running = 0;
let registrationBind;
childProcess.execFile = (...args) => {
  commands.push(args[1]);
  if (registrationBind && args[1][0] === "hook" && args[1][1] === "session") {
    args[2] = { ...args[2], env: { ...args[2].env, AMESH_BIND: registrationBind } };
  }
  running += 1;
  const child = originalExecFile(...args);
  if (onRegistration && args[1][0] === "hook" && args[1][1] === "session") {
    const end = child.stdin.end;
    child.stdin.end = function (input, ...rest) {
      const held = typeof input === "string" && onRegistration?.(JSON.parse(input).session_id);
      if (!held?.then) return end.call(this, input, ...rest);
      held.then(() => end.call(this, input, ...rest));
      return this;
    };
  }
  let settled = false;
  const settle = () => {
    if (settled) return;
    settled = true;
    running -= 1;
  };
  child.once("close", settle);
  child.once("error", settle);
  return child;
};
/* activity reports now go through the host process's own http stack, so the harness
watches that layer the way it watched spawned children: bodies, headers and the socket
each report used, plus fault injection for the failure boundaries */
const activityRequests = [];
const Said = (id) =>
  activityRequests.map(({ body }) => body).filter((body) => body?.session_id === `opencode:${id}`);
let activityBusy = 0;
/* a fault redirects one /activity request to a real loopback boundary: a port nothing
answers, a server that never replies, or one that cuts the connection; the request
itself stays real */
let activityFault;
/* only the report that no server ever answers keeps the second it gets */
const Patient = AbortSignal.timeout;
let faultBudget;
AbortSignal.timeout = (ms) => {
  if (activityFault) faultBudget = ms;
  return (activityFault?.silent ? Shipped : Patient).call(AbortSignal, ms);
};
const originalRequest = http.request;
http.request = (options, callback) => {
  const isActivity = options?.path === "/activity";
  const fault = isActivity ? activityFault : undefined;
  if (fault) activityFault = undefined;
  const request = originalRequest(
    fault ? { ...options, port: fault.port, agent: fault.agent ?? options.agent } : options,
    callback,
  );
  if (!isActivity) return request;
  const record = { headers: options.headers };
  activityRequests.push(record);
  activityBusy += 1;
  request.once("close", () => {
    activityBusy -= 1;
  });
  request.once("socket", (socket) => {
    const note = () => {
      record.localPort = socket.localPort;
    };
    if (socket.connecting) socket.once("connect", note);
    else note();
  });
  const end = request.end.bind(request);
  request.end = (body) => {
    if (typeof body === "string") record.body = JSON.parse(body);
    return end(body);
  };
  return request;
};
syncBuiltinESMExports();
const plugin = (
  await import(
    `data:text/javascript;base64,${Buffer.from(source).toString("base64")}`
  )
).default;
/* the only first-retry delay the plugin can have; windows that must outlast it derive
from this value instead of guessing */
const retryFirstMs = 1000;
assert(
  source.includes("1000 * 2 ** Math.min(root.attempts++, 5)"),
  "the retry backoff base changed, so the stopped-instance window is stale",
);
const logs = [];
const originalError = console.error;
console.error = (...values) => {
  logs.push(values.join(" "));
  originalError(...values);
};
const tools = new Map(),
  hooks = new Map(),
  sessions = new Map(),
  admitted = [];
const location = { directory: cwd };
for (const id of ["ses_a", "ses_b"]) sessions.set(id, { id, location });
sessions.set("ses_child", { id: "ses_child", parentID: "ses_a", location });
sessions.set("ses_cycle", { id: "ses_cycle", parentID: "ses_cycle", location });
const foreignDirectory = join(cwd, "foreign-location");
await mkdir(foreignDirectory, { recursive: true });
sessions.set("ses_other", { id: "ses_other", location: { directory: foreignDirectory } });
sessions.set("ses_gone_directory", {
  id: "ses_gone_directory",
  location: { directory: cwd + "/missing-location" },
});
const sockets = [];
/* an event counts as processed once the subscription resumes for the next one, which the
tests use instead of sleeping to let the drainer catch up */
let processed = 0;
const lookups = new Map();
const NativeWebSocket = globalThis.WebSocket;
globalThis.WebSocket = class extends NativeWebSocket {
  constructor(url) {
    super(url);
    this.frames = [];
    sockets.push(this);
    this.addEventListener("message", ({ data }) => {
      this.greeted ||= JSON.parse(data).type === "connected";
    });
    this.addEventListener("close", () => onClose?.(this));
  }
  send(text) {
    const frame = JSON.parse(text);
    this.frames.push(frame);
    if (this.dropReceipt && frame.type === "recv") {
      this.dropReceipt = false;
      queueMicrotask(() => this.close());
      return;
    }
    super.send(text);
  }
};
let queue = [],
  wake,
  ended = false,
  failAdmit = false;
let admissionError, admissionGate;
const attempts = [];
const stored = new Map();
const Emit = (event) => {
  queue.push(event);
  wake?.();
};
const rpcHandlers = new Map();
const ctx = {
  rpc: {
    async register(definition, handlers) {
      rpcHandlers.set(definition.id, handlers);
      return {
        async dispose() {
          rpcHandlers.delete(definition.id);
        },
      };
    },
  },
  location,
  tool: {
    async transform(callback) {
      callback({
        add(tool) {
          tools.set(tool.name, tool);
        },
      });
      return { async dispose() {} };
    },
  },
  session: {
    async get({ sessionID }) {
      lookups.set(sessionID, (lookups.get(sessionID) ?? 0) + 1);
      if (onLookup) await onLookup(sessionID);
      const info = sessions.get(sessionID);
      if (!info)
        throw Object.assign(new Error(""), {
          _tag: "Session.NotFoundError",
          name: "Session.NotFoundError",
        });
      return info;
    },
    async hook(name, callback) {
      hooks.set(name, callback);
      return {
        async dispose() {
          hooks.delete(name);
        },
      };
    },
    async synthetic(input) {
      attempts.push(input);
      if (admissionGate) await admissionGate;
      if (admissionError) throw admissionError;
      if (failAdmit) throw new Error("admission unavailable");
      if (stored.has(input.id)) return stored.get(input.id);
      admitted.push(input);
      stored.set(input.id, { id: input.id });
      return stored.get(input.id);
    },
  },
  event: {
    async *subscribe({ signal }) {
      signal.addEventListener(
        "abort",
        () => {
          ended = true;
          wake?.();
        },
        { once: true },
      );
      while (!ended) {
        while (queue.length) {
          yield queue.shift();
          processed += 1;
        }
        await new Promise((done) => {
          wake = done;
          if (ended || queue.length) done();
        });
      }
    },
  },
};
const Cli = (args, input) =>
  JSON.parse(
    execFileSync(executable, args, {
      cwd,
      env: process.env,
      input: input ? JSON.stringify(input) + "\n" : "",
      encoding: "utf8",
    }),
  );
const Invoke = async (name, sessionID, args = {}) =>
  tools
    .get(name)
    .execute(args, { sessionID, signal: new AbortController().signal });
const Text = (result) =>
  typeof result.content === "string" ? result.content : result.content[0].text;
const Processed = () => processed;
const Lookups = (id) => lookups.get(id) ?? 0;
const peers = () => Cli(["peer", "list"]);
function Watch(id) {
  if (!sessions.has(id)) sessions.set(id, { id, location });
  const controller = new AbortController();
  const ended = rpcHandlers.get("amesh").join(
    { sessionID: id, state: "idle", watch: true },
    { signal: controller.signal, error: (type, message) => ({ type, message }) },
  ).catch((error) => error);
  return { close: () => controller.abort(), ended };
}
/* the root's connection, once the hub has greeted it */
async function Connection(peer) {
  const live = () =>
    sockets.find((socket) =>
      socket.greeted && socket.readyState === 1 && socket.frames.some((frame) => frame.peer_id === peer));
  await Until(live, "the root is connected");
  return live();
}
async function OpenWindow(id) {
  const start = sockets.length;
  const window = Watch(id);
  const connected = () =>
    sockets.slice(start).find((socket) => socket.frames.some((frame) => frame.type === "connect"));
  await Until(connected, "window opens its root socket");
  return { ...window, socket: connected() };
}
function PauseLookups(id) {
  const entered = Promise.withResolvers(), release = Promise.withResolvers();
  onLookup = (sessionID) => {
    if (sessionID === id) {
      entered.resolve();
      return release.promise;
    }
  };
  return { entered: entered.promise, release: release.resolve };
}
const Details = async () =>
  JSON.parse(Text(await Invoke("amesh_list_peers", "ses_a", { detail: true })));
let cleanup;
await test("OpenCode plugin contracts against an isolated hub", async (t) => {
  t.afterEach(() => {
    failAdmit = false;
    admissionError = undefined;
  });
  try {
    cleanup = await plugin.setup(ctx);
    await t.test("catalog is directly visible with JSON schemas", () => {
      assert.equal(tools.size, 25);
      assert.deepEqual(tools.get("amesh_job_history").input.required, ["job_id"]);
      for (const action of ["publish", "search", "get", "revoke", "delete"]) {
        assert(tools.has(`amesh_knowledge_${action}`));
      }
      for (const tool of tools.values()) {
        assert.equal(tool.options.codemode, false);
        assert.equal(tool.input.type, "object");
      }
      assert.equal(
        tools.get("amesh_list_peers").input.properties.detail.type,
        "boolean",
      );
    });
    await t.test("context and child prompt do not enroll", async () => {
      await hooks.get("context")({ sessionID: "ses_a", system: [] });
      await hooks.get("prompt")({ sessionID: "ses_child" });
      assert.equal(peers().length, 0);
    });
    let a, b;
    await t.test(
      "two roots remain distinct and child shares root",
      async () => {
        [a, b] = await Promise.all([
          Invoke("amesh_whoami", "ses_a"),
          Invoke("amesh_whoami", "ses_b"),
        ]);
        a = Text(a);
        b = Text(b);
        assert.notEqual(a, b);
        assert.equal(Text(await Invoke("amesh_whoami", "ses_child")), a);
        assert.equal(peers().length, 2);
        assert(
          peers().every((peer) => peer.circle !== "inherited-wrong-circle"),
        );
      },
    );
    await t.test("bound tools use HTTP and stamp the root identity", async () => {
      const before = commands.length;
      assert.equal(
        Text(await Invoke("amesh_whoami", "ses_child", { from_peer: b, peer_id: b })),
        a,
      );
      assert.equal(commands.slice(before).filter(args => args[0] === "mcp").length, 0);
    });
    await t.test("baked catalog matches current MCP definitions", () => {
      const reply = Cli(["mcp", "--peer-id", a], {
        jsonrpc: "2.0",
        id: 1,
        method: "tools/list",
        params: {},
      });
      assert.equal(tools.size, reply.result.tools.length);
      for (const definition of reply.result.tools) {
        const tool = tools.get(definition.name);
        assert.equal(tool.description, definition.description);
        assert.deepEqual(tool.input, definition.inputSchema);
      }
    });
    await t.test("foreign location rejected before registration", async () => {
      await assert.rejects(Invoke("amesh_whoami", "ses_other"), /location/i);
      assert.equal(peers().length, 2);
    });
    await t.test("cyclic parent chain is rejected", async () => {
      await assert.rejects(Invoke("amesh_whoami", "ses_cycle"), /parent chain/);
    });
    await t.test(
      "opening a root enrolls without a prompt or model request",
      async () => {
        const handlers = rpcHandlers.get("amesh");
        assert(handlers, "session-open RPC must be registered");
        sessions.set("ses_open", { id: "ses_open", location });
        const result = await handlers.join({
          sessionID: "ses_open",
          state: "idle",
        });
        assert(result.peerID);
        await Until(
          () =>
            sockets.some((socket) =>
              socket.frames.some(
                (frame) =>
                  frame.type === "connect" && frame.peer_id === result.peerID,
              ),
            ),
          "opened root connects",
        );
        assert.equal(admitted.length, 0);
        const peer = (await Details()).find(
          (peer) => peer.peer_id === result.peerID,
        );
        assert.equal(peer.activity.state, "idle");
        assert.equal(peer.stale, false, "the plugin names the build the hub runs");
        const reports = () =>
          activityRequests.filter(
            (request) => request.body?.session_id === "opencode:ses_open" && request.body?.state === "idle",
          ).length;
        /* Both the join and connected reports must land before measuring a refresh. */
        await Until(() => reports() >= 2, "both opening activity reports must land");
        const beforeRefresh = reports();
        await handlers.join({ sessionID: "ses_open", state: "idle" });
        await handlers.join({ sessionID: "ses_open", state: "idle" });
        assert.equal(
          reports(),
          beforeRefresh,
          "healthy foreground refresh must not spawn activity hooks",
        );
        assert.equal(
          (await handlers.join({ sessionID: "ses_child", state: "idle" }))
            .peerID,
          a,
        );
        const rejected = await handlers.join(
          { sessionID: "ses_other", state: "idle" },
          { error: (type, message, data) => ({ type, message, data }) },
        );
        assert.equal(rejected.type, "location");
      },
    );
    await t.test("child context describes shared identity", async () => {
      const input = { sessionID: "ses_child", system: [] };
      await hooks.get("context")(input);
      assert(
        input.system.some(
          (part) =>
            part.type === "text" &&
            part.text.includes(a) &&
            part.text.includes("ses_a"),
        ),
      );
    });
    await t.test(
      "admission failure retains notification until replay",
      async () => {
        const orders = [], timers = [];
        onClose = (socket) => {
          if (orders.length === 2 || !socket.frames.some((frame) => frame.peer_id === a))
            return;
          const order = [];
          orders.push(order);
          /* both timers start in this close dispatch; their expiry order survives
          a busy event loop */
          timers.push(setTimeout(() => order.push("marker"), 1500));
        };
        onRegistration = (session) => {
          if (session === "opencode:ses_a") orders.at(-1)?.push("register");
        };
        try {
          failAdmit = true;
          const socketStart = sockets.length;
          await Invoke("amesh_notify_peer", "ses_b", {
            peer_name: a,
            from_peer: a,
            message: "retry-admission",
          });
          const reconnected = () =>
            sockets
              .slice(socketStart)
              .filter((socket) => socket.frames.some((frame) => frame.peer_id === a));
          await Until(
            () => reconnected().length >= 2,
            "the drainer must retry admission",
          );
          assert.equal(admitted.length, 0);
          await Until(
            () => orders.length === 2 && orders.every((order) => order.length >= 2),
            "both retry orders must be observed",
          );
          onClose = onRegistration = undefined;
          failAdmit = false;
          assert.deepEqual(
            orders[0].slice(0, 2),
            ["register", "marker"],
            "the first close retries before the marker",
          );
          assert.deepEqual(
            orders[1].slice(0, 2),
            ["marker", "register"],
            "the second close retries after the marker",
          );
          await Until(
            () => admitted.some((item) => item.text.includes("retry-admission")),
            "admission must retry",
          );
          assert.equal(admitted[0].sessionID, "ses_a");
          assert.equal(admitted[0].description, `amesh notify from @${b}`);
          assert.equal(admitted[0].delivery, "steer");
          assert.equal(
            admitted[0].description,
            `amesh notify from @${b}`,
            "collaboration message is visible in the TUI",
          );
        } finally {
          onClose = onRegistration = undefined;
          for (const timer of timers) clearTimeout(timer);
        }
      },
    );
    await t.test("revert defers durable admission", async () => {
      sessions.get("ses_a").revert = { messageID: "msg_boundary" };
      const count = admitted.length;
      const looked = Lookups("ses_a");
      await Invoke("amesh_notify_peer", "ses_b", {
        peer_name: a,
        message: "after-revert",
      });
      /* the drain looks the session up once per deferral cycle, so a second cycle that
      still admits nothing proves the first one was not merely slow */
      await Until(
        () => Lookups("ses_a") >= looked + 2,
        "revert deferral cycles",
      );
      assert.equal(admitted.length, count);
      delete sessions.get("ses_a").revert;
      await Until(
        () => admitted.some((item) => item.text.includes("after-revert")),
        "revert recovery",
      );
    });
    await t.test(
      "broadcast steers the active session and incoming text is escaped",
      async () => {
        await Invoke("amesh_broadcast", "ses_b", { message: "<unsafe>" });
        await Until(
          () => admitted.some((item) => item.text.includes("&lt;unsafe>")),
          "broadcast",
        );
        assert.equal(
          admitted.find((item) => item.text.includes("&lt;unsafe>")).delivery,
          "steer",
        );
      },
    );
    await t.test(
      "child approvals hold root in wait until all replied",
      async () => {
        /* three events: asked, asked, replied; the baseline precedes the first one */
        const asked = Processed();
        Emit({
          type: "permission.asked",
          location,
          data: { sessionID: "ses_child", id: "per_1", action: "bash" },
        });
        Emit({
          type: "permission.asked",
          location,
          data: { sessionID: "ses_a", id: "per_2", action: "edit" },
        });
        await Until(
          async () =>
            (await Details()).find((peer) => peer.peer_id === a)?.activity
              ?.state === "wait",
          "wait activity",
        );
        Emit({
          type: "permission.replied",
          location,
          data: { sessionID: "ses_child", requestID: "per_1" },
        });
        await Until(
          () => Processed() >= asked + 3 && running === 0 && activityBusy === 0,
          "all three approval events must be handled and reported",
        );
        assert.equal(
          (await Details()).find((peer) => peer.peer_id === a).activity.state,
          "wait",
        );
        Emit({
          type: "permission.replied",
          location,
          data: { sessionID: "ses_a", requestID: "per_2" },
        });
        await Until(
          async () =>
            (await Details()).find((peer) => peer.peer_id === a)?.activity
              ?.state === "work",
          "work activity",
        );
      },
    );
    await t.test(
      "activity reports go in-process over a kept-alive socket",
      async () => {
        const before = activityRequests.length;
        const commandsBefore = commands.length;
        const window = await OpenWindow("ses_direct");
        await Until(
          () => activityRequests.length - before >= 2,
          "the enrol and its connected refresh both report",
        );
        assert(
          commands
            .slice(commandsBefore)
            .every(
              (args) =>
                !(
                  args[0] === "hook" &&
                  ["work", "idle", "wait"].includes(args[1])
                ),
            ),
          "activity must not spawn the CLI",
        );
        const last = activityRequests.slice(-2);
        for (const request of last) {
          assert.deepEqual(request.body, {
            session_id: "opencode:ses_direct",
            state: "idle",
            source: "opencode-event",
            reason: "session opened",
            check: true,
          });
          assert.equal(request.headers.Authorization, "Bearer cli-test-token");
        }
        assert(last[0].localPort, "the first report connected a socket");
        assert.equal(last[0].localPort, last[1].localPort, "activity reuses the hub socket");
        window.close();
        await window.ended;
      },
    );
    await t.test("activity failures classify without retry", async () => {
      const window = await OpenWindow("ses_fault");
      await Until(() =>
        activityRequests.filter(r => r.body?.session_id === "opencode:ses_fault").length >= 2 &&
        activityBusy === 0, "both opening reports settled");
      /* real loopback boundaries: a dead port refuses, a silent server never answers
      (the one-second budget must abandon it), a cutting server loses the response
      after the request landed, and a kept connection after it has carried one report.
      Only the connection that never opens is made up */
      const silent = net.createServer((socket) => socket.resume());
      silent.listen(0, "127.0.0.1");
      await once(silent, "listening");
      const cutting = net.createServer((socket) => {
        socket.on("data", () => socket.destroy());
      });
      cutting.listen(0, "127.0.0.1");
      await once(cutting, "listening");
      let answered = 0;
      const kept = http.createServer(async (request, response) => {
        await once(request.resume(), "end");
        if (answered++) response.destroy();
        else response.end("{}");
      });
      kept.keepAliveTimeout = 0;
      kept.listen(0, "127.0.0.1");
      await once(kept, "listening");
      const unopened = new http.Agent();
      unopened.createConnection = NeverOpens;
      try {
        const sent = activityRequests.length;
        activityFault = { port: kept.address().port };
        Emit({
          type: "session.execution.started",
          data: { sessionID: "ses_fault" },
        });
        await Until(
          () => activityRequests.length > sent && activityBusy === 0,
          "the kept connection carries a report",
        );
        const before = activityRequests.length;
        const cases = [
          { port: kept.address().port, match: "outcome unknown" },
          { port: CLOSED, match: "amesh daemon unreachable" },
          { port: CLOSED, agent: unopened, match: "amesh daemon unreachable", silent: true },
          { port: silent.address().port, match: "outcome unknown", silent: true },
          { port: cutting.address().port, match: "outcome unknown" },
        ];
        for (const [index, fault] of cases.entries()) {
          const beforeLogs = logs.length;
          faultBudget = undefined;
          activityFault = fault;
          Emit({
            type: "session.execution.started",
            data: { sessionID: "ses_fault" },
          });
          await Until(
            () =>
              logs.slice(beforeLogs).some((line) => line.includes(fault.match)),
            "failure " + index + " logs its diagnosis",
          );
          assert.equal(faultBudget, 1000, "a report is given up after a second");
          assert.equal(
            activityRequests.length,
            before + index + 1,
            "failure " + index + " is not retried",
          );
        }
        assert.equal(
          activityRequests[before].localPort,
          activityRequests[sent].localPort,
          "the report was lost on the kept connection",
        );
        activityFault = undefined;
        Emit({
          type: "permission.replied",
          data: { sessionID: "ses_fault", requestID: "nothing" },
        });
        await Until(
          () => activityRequests.length === before + cases.length + 1,
          "a later event reports again",
        );
        await Until(
          async () => {
            const activity = (
              await Details()
            ).find((peer) => peer.peer_id === window.socket.frames[0].peer_id)
              ?.activity;
            return (
              activity?.state === "work" &&
              activity?.reason === "permission resolved"
            );
          },
          "the recovered report reaches the hub",
        );
      } finally {
        activityFault = undefined;
        silent.close();
        cutting.close();
        kept.close();
        window.close();
        await window.ended;
      }
    });
    await t.test("a beat says the last state again", async () => {
      const window = await OpenWindow("ses_beat");
      const said = () => Said("ses_beat");
      await Until(() => said().length === 2 && activityBusy === 0, "both opening reports settled");
      activityFault = { port: CLOSED };
      Emit({ type: "session.execution.started", data: { sessionID: "ses_beat" } });
      await Until(() => said().length === 3 && activityBusy === 0, "the report is lost");
      Beat();
      await Until(() => said().length === 4 && activityBusy === 0, "the beat reports");
      assert.deepEqual(said()[3], {
        session_id: "opencode:ses_beat",
        state: "work",
        source: "opencode-event",
        reason: "session.execution.started",
        check: true,
      });
      window.close();
      await window.ended;
    });
    /* OpenCode answers no request that was interrupted */
    await t.test("what a child asked ends with the child's run", async () => {
      const window = await OpenWindow("ses_asker");
      const said = () => Said("ses_asker");
      await Until(() => said().length === 2 && activityBusy === 0, "both opening reports settled");
      sessions.set("ses_asked", { id: "ses_asked", parentID: "ses_asker", location });
      for (const [type, sessionID, next] of [
        ["session.execution.interrupted", "ses_missing", "wait"],
        ["session.execution.interrupted", "ses_asked", "work"],
        ["session.deleted", "ses_asked", "work"],
      ]) {
        const handled = Processed(), told = said().length;
        Emit({ type: "permission.asked", data: { sessionID: "ses_asked", id: "per_child", action: "edit" } });
        Emit({ type, data: { sessionID } });
        await Until(() => Processed() >= handled + 2, "the request and the end are handled");
        await hooks.get("prompt")({ sessionID: "ses_asker" });
        await Until(() => said().length === told + 2, "the request and the next prompt are told");
        assert.equal(said().at(-1).state, next, `${type} of ${sessionID}`);
      }
      window.close();
      await window.ended;
    });
    await t.test("what a turn says before its prompt has joined is not undone", async () => {
      const turns = [
        ["ses_cold_wait", "permission.asked", "wait", "wait"],
        ["ses_cold_idle", "session.execution.succeeded", "idle", "work"],
      ];
      const registered = Promise.withResolvers();
      onRegistration = () => registered.promise;
      try {
        const handled = Processed();
        for (const [id, type] of turns) {
          sessions.set(id, { id, location });
          await hooks.get("prompt")({ sessionID: id });
          Emit({ type, data: { sessionID: id, id: "per_cold", action: "edit" } });
        }
        await Until(() => Processed() >= handled + turns.length, "both events came first");
        registered.resolve();
        for (const [id, , state, next] of turns) {
          await Until(() => Said(id).some((body) => body.check) && activityBusy === 0, "the connection reports");
          assert.deepEqual(new Set(Said(id).map((body) => body.state)), new Set([state]));
          const count = Said(id).length;
          await hooks.get("prompt")({ sessionID: id });
          await Until(() => Said(id).length > count, "the next prompt reports");
          assert.equal(Said(id).at(-1).state, next, "a prompt answers no permission");
        }
      } finally {
        onRegistration = undefined;
        registered.resolve();
        for (const [id] of turns) Emit({ type: "session.deleted", data: { sessionID: id } });
      }
    });
    await t.test("foreign and missing session events are silent", async () => {
      const before = logs.length;
      /* five events are emitted below and the plugin drops each for a different reason, so
      the baseline is taken before the first one and the barrier waits for all five */
      const silent = Processed();
      Emit({
        type: "session.execution.started",
        data: { sessionID: "ses_other" },
      });
      Emit({
        type: "permission.asked",
        data: { sessionID: "ses_other", id: "foreign", action: "bash" },
      });
      Emit({
        type: "session.execution.started",
        data: { sessionID: "ses_missing" },
      });
      Emit({
        type: "session.execution.started",
        data: { sessionID: "ses_gone_directory" },
      });
      Emit({
        type: "session.execution.succeeded",
        data: { sessionID: "ses_child" },
      });
      await Until(
        () => Processed() >= silent + 5 && running === 0 && activityBusy === 0,
        "the silent events must be handled with no report in flight",
      );
      assert.equal(logs.length, before);
      assert.equal(
        (await Details()).find((peer) => peer.peer_id === a).activity.state,
        "work",
      );
    });
    await t.test("tool errors propagate", async () => {
      await assert.rejects(
        Invoke("amesh_ack", "ses_a", {
          correlation_id: "missing",
          message: "bad",
        }),
        /./,
      );
    });
    await t.test("tool validation errors expose the JSON payload", async () => {
      await assert.rejects(
        Invoke("amesh_job_create", "ses_a", { title: "invalid", assigned_peer: 42 }),
        (error) => {
          const detail = JSON.parse(error.message);
          assert.equal(detail.code, "INVALID_ARGUMENT");
          assert.equal(detail.field, "assigned_peer");
          assert.equal(typeof detail.hint, "string");
          return true;
        },
      );
    });
    await t.test("recv waits for durable admission", async (t) => {
      let release;
      admissionGate = new Promise((done) => (release = done));
      t.after(() => {
        release();
        admissionGate = undefined;
      });
      const socket = await Connection(a);
      const count = attempts.length;
      await Invoke("amesh_notify_peer", "ses_b", {
        peer_name: a,
        message: "receipt-barrier",
      });
      await Until(() => attempts.length > count, "admission started");
      const eventID = attempts.at(-1).metadata.ameshEventID;
      assert(
        !socket.frames.some(
          (frame) => frame.type === "recv" && frame.id === eventID,
        ),
      );
      release();
      admissionGate = undefined;
      await Until(
        () =>
          socket.frames.some(
            (frame) => frame.type === "recv" && frame.id === eventID,
          ),
        "recv after admission",
      );
    });
    await t.test(
      "successful admission survives lost recv with one stored message",
      async () => {
        const socket = await Connection(a);
        socket.dropReceipt = true;
        await Invoke("amesh_notify_peer", "ses_b", {
          peer_name: a,
          message: "lost-receipt",
        });
        await Until(
          () =>
            attempts.filter((item) => item.text.includes("lost-receipt"))
              .length >= 2,
          "successful admission replay",
        );
        const replay = attempts.filter((item) =>
          item.text.includes("lost-receipt"),
        );
        assert.equal(replay[0].id, replay[1].id);
        assert.equal(
          admitted.filter((item) => item.text.includes("lost-receipt")).length,
          1,
        );
      },
    );
    await t.test(
      "409 remains unconfirmed and later frames proceed",
      async () => {
        const socket = await Connection(a);
        admissionError = Object.assign(new Error(""), {
          _tag: "Session.SyntheticConflictError",
          name: "Session.SyntheticConflictError",
        });
        const before = attempts.length;
        await Invoke("amesh_notify_peer", "ses_b", {
          peer_name: a,
          message: "conflict-replay",
        });
        await Until(() => attempts.length >= before + 2, "one delayed retry");
        const failed = attempts.slice(before);
        assert.equal(failed.length, 2);
        assert.equal(failed[0].id, failed[1].id);
        assert(
          !socket.frames.some(
            (frame) =>
              frame.type === "recv" &&
              frame.id === failed[0].metadata.ameshEventID,
          ),
        );
        assert(
          logs.some(
            (line) =>
              line.includes("Session.SyntheticConflictError") &&
              line.includes("ses_a/"),
          ),
          "conflict diagnostic identifies session and event",
        );
        admissionError = undefined;
        await Invoke("amesh_notify_peer", "ses_b", {
          peer_name: a,
          message: "after-conflict",
        });
        await Until(
          () => admitted.some((item) => item.text.includes("after-conflict")),
          "later frame",
        );
        socket.close();
        await Until(
          () => admitted.some((item) => item.text.includes("conflict-replay")),
          "conflict reconnect replay",
        );
        assert.equal(
          admitted.find((item) => item.text.includes("conflict-replay")).id,
          failed[0].id,
        );
      },
    );
    await t.test("old generation control frame is ignored", async () => {
      const old = sockets.find(
        (socket) =>
          socket.readyState === 3 &&
          socket.frames.some((frame) => frame.peer_id === a),
      );
      assert(old);
      old.dispatchEvent(
        new MessageEvent("message", {
          data: JSON.stringify({ type: "displaced", peer_id: a }),
        }),
      );
      assert.equal(Text(await Invoke("amesh_whoami", "ses_a")), a);
    });
    await t.test("reconnect reports last idle state", async () => {
      Emit({
        type: "session.execution.succeeded",
        data: { sessionID: "ses_a" },
      });
      await Until(
        async () =>
          (await Details()).find((peer) => peer.peer_id === a)?.activity
            ?.state === "idle",
        "recorded idle",
      );
      const before = activityRequests.length;
      (await Connection(a)).close();
      await Connection(a);
      /* the hub may not have dropped the old state yet, so the report itself counts */
      await Until(
        () =>
          activityRequests.slice(before).some(
            ({ body }) => body?.session_id === "opencode:ses_a" && body.state === "idle" && body.check,
          ),
        "the new connection reports the last state",
      );
      await Until(
        async () =>
          (await Details()).find((peer) => peer.peer_id === a)?.activity
            ?.state === "idle",
        "restored idle",
      );
    });
    await t.test(
      "transferred backlog keeps original recipient spelling",
      async () => {
        const socket = await Connection(a);
        const connect = socket.frames.find((frame) => frame.type === "connect");
        assert.equal(connect.recv, true);
        assert.equal(connect.mark_replay, undefined);
        socket.dispatchEvent(
          new MessageEvent("message", {
            data: JSON.stringify({ ...wsFrames.bound, session_id: "opencode:ses_a" }),
          }),
        );
        socket.dispatchEvent(
          new MessageEvent("message", { data: JSON.stringify(wsFrames.ask) }),
        );
        await Until(
          () => socket.frames.some((frame) => frame.type === "recv" && frame.id === wsFrames.ask.id),
          "backlog receipt",
        );
        assert.ok(admitted.some((item) =>
          item.metadata.ameshEventID === wsFrames.ask.id && item.text.includes(wsFrames.ask.text),
        ));
      },
    );
    await t.test(
      "display sender rejects terminal control characters",
      async () => {
        const socket = await Connection(a);
        socket.dispatchEvent(
          new MessageEvent("message", {
            data: JSON.stringify({
              type: "notify",
              id: "evt_control_sender",
              from_peer: "evil\u001b[2J\u001b]0;pwned\u0007",
              message: "payload",
            }),
          }),
        );
        await Until(
          () =>
            admitted.some(
              (item) => item.metadata.ameshEventID === "evt_control_sender",
            ),
          "control sender admitted",
        );
        assert.equal(
          admitted.find(
            (item) => item.metadata.ameshEventID === "evt_control_sender",
          ).description,
          "amesh notify from @anonymous",
        );
      },
    );
    await t.test("queue capacity includes the active admission", async () => {
      const socket = await Connection(a);
      /* a frame of the hub's own would make up for a budget that is one too large */
      await Until(
        async () => (await Details()).find((peer) => peer.peer_id === a).queued === 0,
        "the hub has nothing left to send",
      );
      let release;
      admissionGate = new Promise((done) => (release = done));
      try {
        for (let n = 0; n < 129; n++)
          socket.dispatchEvent(
            new MessageEvent("message", {
              data: JSON.stringify({
                type: "notify",
                id: `evt_capacity_${n}`,
                to_peer: a,
                message: "capacity",
              }),
            }),
          );
        assert(
          socket.readyState >= 2,
          "129 total frames exceed the 128 frame budget",
        );
      } finally {
        release();
        admissionGate = undefined;
      }
      await Connection(a);
    });
    await t.test(
      "aggregate byte budget closes connection before admission",
      async () => {
        let release;
        admissionGate = new Promise((done) => (release = done));
        const socket = await Connection(b);
        try {
          for (let n = 0; n < 3; n++)
            socket.dispatchEvent(
              new MessageEvent("message", {
                data: JSON.stringify({
                  type: "notify",
                  id: `evt_bytes_${n}`,
                  message: "x".repeat(12 * 1024 * 1024),
                }),
              }),
            );
          assert(
            socket.readyState >= 2,
            "36 MiB exceeds the 32 MiB aggregate budget",
          );
        } finally {
          release();
          admissionGate = undefined;
        }
        await Connection(b);
      },
    );
    for (const kind of ["oversized", "identity", "replaced", "displaced"]) {
      await t.test(`${kind} frame terminates only its root`, async () => {
        const id = "ses_" + kind;
        sessions.set(id, { id, location });
        const peer = Text(await Invoke("amesh_whoami", id));
        const socket = await Connection(peer);
        const event =
          kind === "oversized"
            ? {
                type: "notify",
                id: "evt_oversized",
                message: "x".repeat(16 * 1024 * 1024),
              }
            : kind === "replaced" || kind === "displaced"
              ? wsFrames[kind]
              : {
                  ...wsFrames.connected,
                  peer_id: peer,
                  session_id: "opencode:wrong",
                };
        socket.dispatchEvent(
          new MessageEvent("message", { data: JSON.stringify(event) }),
        );
        await assert.rejects(Invoke("amesh_whoami", id), /reload/);
        assert(!socket.frames.some((frame) => frame.type === "recv"));
        assert.equal(Text(await Invoke("amesh_whoami", "ses_b")), b);
      });
    }
    await t.test(
      "tool cancellation rejects an in-flight wait",
      async () => {
        const ask = JSON.parse(
          Text(
            await Invoke("amesh_ask", "ses_a", {
              peer_name: b,
              query: "leave this unanswered",
              /* a watched one that a slow run leaves open makes the hub remind the other root */
              watch: false,
            }),
          ),
        );
        const abort = new AbortController();
        const waiting = tools
          .get("amesh_wait")
          .execute(
            { correlation_id: ask.correlation_id, timeout_seconds: 50 },
            { sessionID: "ses_a", signal: abort.signal },
          );
        setTimeout(() => abort.abort(), 100);
        await assert.rejects(waiting, /abort|unknown/i);
        /* still on its way, it would meet the admission error a later test sets for another root */
        await Until(
          () => admitted.some((item) => item.text.includes("leave this unanswered")),
          "the other root takes the ask",
        );
      },
    );
    await t.test(
      "displaced root stops while other root still works",
      async () => {
        const socket = new WebSocket(`ws://${process.env.AMESH_BIND}/ws`);
        await new Promise((resolve, reject) => {
          socket.addEventListener("open", () =>
            socket.send(
              JSON.stringify({
                type: "connect",
                peer_id: a,
                recv: true,
                auth_token: process.env.AMESH_TOKEN,
              }),
            ),
          );
          socket.addEventListener("message", () => resolve(), { once: true });
          socket.addEventListener("error", reject, { once: true });
        });
        try {
          await Until(async () => {
            try {
              await Invoke("amesh_whoami", "ses_a");
              return false;
            } catch (error) {
              return /reload/.test(error.message);
            }
          }, "displaced terminates root");
          const stopped = await rpcHandlers
            .get("amesh")
            .join(
              { sessionID: "ses_a", state: "idle" },
              { error: (type, message, data) => ({ type, message, data }) },
            );
          assert.equal(stopped.type, "stopped");
          assert.match(stopped.message, /opencode reload/);
          assert.equal(Text(await Invoke("amesh_whoami", "ses_b")), b);
        } finally {
          socket.close();
        }
      },
    );
    await t.test(
      "stopped and missing sessions do not reject user prompts",
      async () => {
        await assert.doesNotReject(hooks.get("prompt")({ sessionID: "ses_a" }));
        await assert.doesNotReject(
          hooks.get("prompt")({ sessionID: "ses_missing" }),
        );
      },
    );
    for (const type of [
      "session.deleted",
      "session.moved",
      "Session.NotFoundError",
    ]) {
      await t.test(`${type} terminates only its root`, async () => {
        const id = "ses_" + type.replaceAll(".", "_");
        sessions.set(id, { id, location });
        const peer = Text(await Invoke("amesh_whoami", id));
        await Until(() => sockets.some(socket =>
          socket.frames.some(frame => frame.type === "connect" && frame.peer_id === peer)
        ), "the root has sent its connect frame");
        if (type === "Session.NotFoundError") {
          admissionError = Object.assign(new Error(""), {
            _tag: type,
            name: type,
          });
          await Invoke("amesh_notify_peer", "ses_b", {
            peer_name: peer,
            message: "missing-session-admission",
          });
        } else Emit({ type, data: { sessionID: id } });
        await Until(async () => {
          try {
            await Invoke("amesh_whoami", id);
            return false;
          } catch (error) {
            return /reload/.test(error.message);
          }
        }, "root terminated");
        admissionError = undefined;
        const socket = sockets.find((socket) =>
          socket.frames.some((frame) => frame.peer_id === peer),
        );
        assert(socket);
        assert(!socket.frames.some((frame) => frame.type === "recv"));
        await assert.doesNotReject(hooks.get("prompt")({ sessionID: id }));
        assert.equal(Text(await Invoke("amesh_whoami", "ses_b")), b);
      });
    }
    await t.test("closing a window takes only its peer offline and reopening restores it", async () => {
      const a = await OpenWindow("ses_window_a");
      const b = await OpenWindow("ses_window_b");
      try {
        a.close();
        await a.ended;
        assert(a.socket.readyState >= 2, "closing A must immediately close its socket");
        assert.equal(b.socket.readyState, 1, "B must stay connected");
        const status = (socket) => peers().find((peer) => peer.peer_id === socket.frames[0].peer_id)?.status;
        await Until(() => status(a.socket) === "offline", "the hub must report A offline");
        assert.equal(status(b.socket), "online");
        const reopened = await OpenWindow("ses_window_a");
        try {
          assert.equal(reopened.socket.frames[0].peer_id, a.socket.frames[0].peer_id);
        } finally {
          reopened.close();
          await reopened.ended;
        }
      } finally {
        b.close();
        await b.ended;
      }
    });
    await t.test("a quiet second window does not keep the shared peer online or redial it", async () => {
      const id = "ses_shared_window";
      const first = await OpenWindow(id);
      const second = Watch(id);
      let finished = false;
      second.ended.then(() => { finished = true; });
      try {
        await rpcHandlers.get("amesh").join({ sessionID: id, state: "idle" });
        first.close();
        await first.ended;
        assert(first.socket.readyState >= 2);
        assert.equal(finished, false, "the other window keeps observing without a retry");
        const start = sockets.length;
        await new Promise((done) => setTimeout(done, retryFirstMs + 150));
        assert.equal(sockets.length, start, "a quiet window must not redial");
        await hooks.get("prompt")({ sessionID: id });
        await Until(() => sockets.length > start && sockets.at(-1).readyState === 1, "a new prompt rejoins");
        const reopened = sockets.at(-1);
        second.close();
        await second.ended;
        assert(reopened.readyState >= 2, "the second window's own exit must take the peer offline again");
      } finally {
        first.close();
        second.close();
      }
    });
    await t.test("a watch already resolving when another window closes cannot reopen its peer", async () => {
      const id = "ses_resolving_window";
      const first = await OpenWindow(id);
      const lookup = PauseLookups(id);
      const second = Watch(id);
      try {
        await lookup.entered;
        first.close();
        await first.ended;
        assert(first.socket.readyState >= 2);
        const start = sockets.length;
        const registrations = [];
        onRegistration = (session) => registrations.push(session);
        lookup.release();
        await new Promise((done) => setTimeout(done, 150));
        assert(!registrations.includes(`opencode:${id}`), "an earlier watch tried to register again");
        assert.equal(sockets.length, start);
      } finally {
        onLookup = onRegistration = undefined;
        lookup.release();
        second.close();
        await second.ended;
      }
    });
    await t.test("old tools, activity and an in-flight prompt cannot wake a closed window", async () => {
      const id = "ses_background_window";
      const window = await OpenWindow(id);
      const lookup = PauseLookups(id);
      const previousPrompt = hooks.get("prompt")({ sessionID: id });
      await lookup.entered;
      try {
        window.close();
        await window.ended;
        const start = sockets.length;
        lookup.release();
        await previousPrompt;
        const handled = Processed();
        Emit({ type: "session.execution.started", data: { sessionID: id } });
        await Until(
          () => Processed() > handled && running === 0 && activityBusy === 0,
          "old activity settled",
        );
        await assert.rejects(Invoke("amesh_whoami", id), /offline|closed/i);
        assert.equal(sockets.length, start, "old work must not reconnect");
        await hooks.get("prompt")({ sessionID: id });
        await Until(() => sockets.length > start && sockets.at(-1).readyState === 1, "a later root prompt rejoins");
        assert.equal(Text(await Invoke("amesh_whoami", id)), window.socket.frames[0].peer_id);
      } finally {
        onLookup = undefined;
        lookup.release();
        window.close();
      }
    });
    await t.test("closing a window during registration prevents its pending connection", async () => {
      const id = "ses_closing_registration";
      const start = sockets.length;
      let window;
      onRegistration = (session) => {
        if (session === `opencode:${id}`) window.close();
      };
      try {
        window = Watch(id);
        await window.ended;
        await Until(() => running === 0, "the registration child exited");
        await new Promise((done) => setTimeout(done, retryFirstMs + 150));
        assert.equal(sockets.length, start, "the cancelled registration must not connect or retry");
      } finally {
        onRegistration = undefined;
        window?.close();
      }
    });
    await t.test("closing a window drops queued delivery and replays it when reopened", async () => {
      const id = "ses_closing_delivery";
      const window = await OpenWindow(id);
      const recipient = window.socket.frames[0].peer_id;
      const release = Promise.withResolvers();
      admissionGate = release.promise;
      const send = (message) => Invoke("amesh_notify_peer", "ses_b", { peer_name: recipient, message });
      const records = (items) => items.filter((item) => item.sessionID === id);
      try {
        await send("already in flight");
        await Until(() => records(attempts).length === 1, "first delivery has entered synthetic");
        await send("queued behind it");
        window.close();
        await window.ended;
        admissionGate = undefined;
        release.resolve();
        await Until(() => records(admitted).length > 0, "in-flight synthetic settles");
        assert.equal(records(attempts).length, 1, "the queued delivery must wait for a reopened window");
        assert(!window.socket.frames.some((frame) => frame.type === "recv"));
        const reopened = await OpenWindow(id);
        try {
          await Until(() => records(admitted).length === 2, "the hub replays the queued delivery");
          await Until(() => reopened.socket.frames.filter((frame) => frame.type === "recv").length === 2,
            "both records have been durably received");
          assert.equal(new Set(records(admitted).map((item) => item.id)).size, 2);
        } finally {
          reopened.close();
          await reopened.ended;
        }
      } finally {
        admissionGate = undefined;
        release.resolve();
        window.close();
      }
    });
    await t.test("displacing a watched root terminates its open RPC and future watches", async () => {
      const id = "ses_displaced_window";
      const window = await OpenWindow(id);
      try {
        window.socket.dispatchEvent(new MessageEvent("message", { data: JSON.stringify({ type: "displaced" }) }));
        assert.equal((await window.ended).type, "stopped");
        assert.equal((await Watch(id).ended).type, "stopped");
      } finally {
        window.close();
      }
    });
    await t.test(
      "location shutdown cleans up only the matching instance",
      async () => {
        /* two events: the foreign shutdown and the matching one */
        const shutdown = Processed();
        Emit({
          type: "location.shutdown",
          location: { directory: foreignDirectory },
          data: {},
        });
        await Until(
          () => Processed() >= shutdown + 1 && running === 0,
          "the foreign shutdown must be handled",
        );
        assert.equal(Text(await Invoke("amesh_whoami", "ses_b")), b);
        Emit({ type: "location.shutdown", location, data: {} });
        await Until(
          () => Processed() >= shutdown + 2 && running === 0,
          "both shutdown events must be handled",
        );
        await Until(() => hooks.size === 0, "shutdown disposes registrations");
        await assert.rejects(Invoke("amesh_whoami", "ses_b"), /stopped|reload/);
      },
    );
  } finally {
    await cleanup?.();
  }
  await t.test("cleanup removes hook registrations", () => {
    assert.equal(hooks.size, 0);
    assert(ended);
    assert(sockets.every((socket) => socket.readyState >= 2));
  });
  await t.test("failed setup aborts its event subscription", async () => {
    let signal;
    const broken = {
      ...ctx,
      tool: {
        async transform() {
          throw new Error("registration failed");
        },
      },
      event: {
        async *subscribe(options) {
          signal = options.signal;
          await new Promise((done) =>
            signal.addEventListener("abort", done, { once: true }),
          );
        },
      },
    };
    await assert.rejects(plugin.setup(broken), /registration failed/);
    assert(signal.aborted, "setup failure must release its event iterator");
  });
  await t.test(
    "cleanup is bounded when an in-process session read stalls",
    async () => {
      let release,
        entered = false;
      const pending = new Promise((done) => (release = done));
      const stopCleanup = await plugin.setup({
        ...ctx,
        session: {
          ...ctx.session,
          async get() {
            entered = true;
            await pending;
            return sessions.get("ses_b");
          },
        },
        event: {
          async *subscribe() {
            yield {
              type: "session.execution.started",
              data: { sessionID: "ses_b" },
            };
          },
        },
      });
      await Until(() => entered, "event read started");
      try {
        /* the read ends only after this, so a cleanup that waits for it never returns. The timers
           that bound it do not keep the process alive, so awaiting it alone would end the run */
        let ended = false;
        stopCleanup().then(() => (ended = true));
        await Until(() => ended, "the cleanup ends");
      } finally {
        release();
      }
    },
  );

  await t.test(
    "two complete plugin instances do not fight for one root",
    async () => {
      const id = "ses_contended";
      sessions.set(id, { id, location });
      async function Instance() {
        const definitions = new Map();
        const cleanup = await plugin.setup({
          ...ctx,
          tool: {
            async transform(callback) {
              callback({ add: (tool) => definitions.set(tool.name, tool) });
              return { dispose() {} };
            },
          },
          session: {
            ...ctx.session,
            async hook() {
              return { dispose() {} };
            },
          },
          event: {
            async *subscribe({ signal }) {
              await new Promise((done) =>
                signal.addEventListener("abort", done, { once: true }),
              );
            },
          },
        });
        return {
          cleanup,
          invoke: () =>
            definitions
              .get("amesh_whoami")
              .execute(
                {},
                { sessionID: id, signal: new AbortController().signal },
              ),
        };
      }
      const first = await Instance(),
        second = await Instance();
      try {
        const peer = Text(await first.invoke());
        assert.equal(Text(await second.invoke()), peer);
        await Until(async () => {
          try {
            await first.invoke();
            return false;
          } catch (error) {
            return /reload/.test(error.message);
          }
        }, "first instance terminates");
        const count = sockets.length;
        const registrations = () =>
          commands.filter(
            (args) => args[0] === "hook" && args[1] === "session",
          ).length;
        const started = registrations();
        /* a stopped instance that retries starts its registration synchronously from its
        retry timer, which fires inside this window; the command count sees that retry
        before a socket could appear, since the socket waits for the registration child */
        await new Promise((done) => setTimeout(done, retryFirstMs + 200));
        assert.equal(
          registrations(),
          started,
          "a stopped instance must not register again",
        );
        assert.equal(
          sockets.length,
          count,
          "terminated instance stays stopped",
        );
        assert.equal(Text(await second.invoke()), peer);
      } finally {
        await first.cleanup();
        await second.cleanup();
      }
    },
  );
  await t.test("a zero port never becomes the http default", async () => {
    const savedBind = process.env.AMESH_BIND;
    sessions.set("ses_bad", { id: "ses_bad", location });
    const before = activityRequests.length;
    const beforeLogs = logs.length;
    // The registration goes to the sandbox hub. The plugin keeps its original bind.
    registrationBind = savedBind;
    process.env.AMESH_BIND = "127.0.0.1:0";
    let cleanup;
    try {
      cleanup = await plugin.setup(ctx);
      await hooks.get("prompt")({ sessionID: "ses_bad" });
      await Until(
        () =>
          logs.slice(beforeLogs).some((line) =>
            line.includes("invalid AMESH_BIND: 127.0.0.1:0"),
          ),
        "the zero port refuses before any request",
      );
      assert.equal(
        activityRequests.length,
        before,
        "no request left the host process",
      );
    } finally {
      registrationBind = undefined;
      process.env.AMESH_BIND = savedBind;
      await cleanup?.();
    }
  });
});
