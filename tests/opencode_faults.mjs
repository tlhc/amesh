import assert from "node:assert/strict";
import http from "node:http";
import { readFile, writeFile, mkdir } from "node:fs/promises";
import { WriteExecutable } from "./node_fixture.mjs";
import { resolve, join } from "node:path";
import { test } from "node:test";

const [pluginPath, directory] = process.argv.slice(2);
const original = await readFile(pluginPath, "utf8");
/* the fixture runs the plugin with short windows; pinning the production values keeps
this a measurement of the shipped timeouts instead of a fixture that quietly drifts */
const production = {
  timeouts: "AbortSignal.timeout(timeout)",
  disposer: "Delay(4000, undefined, { ref: false })",
};
for (const expression of Object.values(production))
  assert.equal(
    original.split(expression).length - 1,
    1,
    expression + " must appear exactly once in the hook source",
  );
const short = { disposer: 200 };
class Socket extends EventTarget {
  readyState = 0;
  constructor() {
    super();
    queueMicrotask(() => {
      this.readyState = 1;
      this.dispatchEvent(new Event("open"));
    });
  }
  send(text) {
    if (JSON.parse(text).type === "connect")
      queueMicrotask(() =>
        this.dispatchEvent(
          new MessageEvent("message", {
            data: JSON.stringify({
              type: "connected",
              peer_id: "fault-peer",
              session_id: "opencode:ses_fault",
            }),
          }),
        ),
      );
  }
  close() {
    if (this.readyState === 3) return;
    this.readyState = 3;
    this.dispatchEvent(new Event("close"));
  }
}
globalThis.WebSocket = Socket;
async function Until(predicate) {
  const deadline = performance.now() + 3000;
  while (performance.now() < deadline) {
    if (await predicate()) return;
    await new Promise((done) => setTimeout(done, 20));
  }
  assert.fail("fixture did not reach transport boundary");
}
async function Fixture(name, mode, dispose = () => {}, shipped = false) {
  const path = resolve(directory, name);
  await mkdir(path);
  const control = join(path, "mode");
  await writeFile(control, mode);
  const started = join(path, "started");
  const committed = join(path, "committed");
  const executable = WriteExecutable(
    join(path, "amesh-fixture.cjs"),
    `#!${process.execPath}
const fs=require("node:fs");
const mode=fs.readFileSync(${JSON.stringify(control)},"utf8");
let input="";process.stdin.on("data",chunk=>input+=chunk);process.stdin.on("end",()=>{
 if(process.argv[2]==="hook"){
  if(process.argv[3]==="session"){
   if(mode==="empty")return;
   if(mode==="malformed"){process.stdout.write("{");return;}
   console.log(JSON.stringify({peer_id:"fault-peer",circle:"fixture",context:"fixture primer"}));
  }
  return;
 }
 fs.appendFileSync(${JSON.stringify(committed)}, "cli\\n");
 console.log(JSON.stringify({jsonrpc:"2.0",id:1,result:{content:[{type:"text",text:"fault-peer"}]}}));
});
`,
  );
  /* only the cases that measure a deadline run the copy with short ones: the others
  answer as soon as their child reports, and a short deadline would turn a slow machine
  into a false timeout */
  const shortTimeouts = "AbortSignal.timeout(Math.ceil(timeout / 20))";
  let requests = 0, connectionsClosed = 0;
  const server = http.createServer(async (req, res) => {
    let text = "";
    for await (const chunk of req) text += chunk;
    if (req.url === "/activity") { res.end("{}"); return; }
    assert.equal(req.url, "/mcp");
    const call = JSON.parse(text);
    ++requests;
    res.once("close", () => ++connectionsClosed);
    switch (await readFile(control, "utf8")) {
      case "lost":
        await writeFile(committed, "created\n", { flag: "a" });
        req.socket.destroy();
        return;
      case "hang":
        await writeFile(started, "waiting");
        return;
      case "malformed-reply":
        res.end("{");
        return;
      default:
        res.end(JSON.stringify({ jsonrpc: "2.0", id: call.id, result: {
          content: [{ type: "text", text: call.params.arguments.from_peer }],
        } }));
    }
  });
  await new Promise(resolve => server.listen(0, "127.0.0.1", resolve));
  const shortDisposer = `Delay(${short.disposer}, undefined, { ref: false })`;
  const executableLine = /^const executable = .*;\r?$/gm;
  assert.equal((original.match(executableLine) ?? []).length, 1, "fixture must replace one baked executable");
  const withExecutable = original.replace(
    executableLine,
    `const executable = ${JSON.stringify(executable)};`,
  ).replace("env.AMESH_BIND || configuredBind", JSON.stringify("127.0.0.1:" + server.address().port));
  assert(withExecutable.includes(`const executable = ${JSON.stringify(executable)};`), "fixture must use its own executable");
  const source = shipped
    ? withExecutable
    : withExecutable
        .replace(production.timeouts, shortTimeouts)
        .replace(production.disposer, shortDisposer);
  /* the wide wall-clock bounds cannot tell a slow machine from a fixture that never
  substituted its deadlines, so the substitution itself is asserted */
  if (shipped) {
    assert(
      source.includes(production.timeouts),
      "a production fixture must keep the shipped timeouts",
    );
    assert(
      source.includes(production.disposer),
      "a production fixture must keep the shipped disposer deadline",
    );
  } else {
    assert(
      !source.includes(production.timeouts),
      "fixture must replace the production timeouts",
    );
    assert(
      !source.includes(production.disposer),
      "fixture must replace the production disposer deadline",
    );
    assert(
      source.includes(shortTimeouts),
      "fixture must carry the short timeouts",
    );
    assert(source.includes(shortDisposer), "fixture must carry the short disposer");
  }
  const plugin = (
    await import(
      `data:text/javascript;base64,${Buffer.from(source).toString("base64")}`
    )
  ).default;
  const tools = new Map();
  const cleanup = await plugin.setup({
    rpc: {
      async register() {
        return { dispose() {} };
      },
    },
    location: { directory: path },
    tool: {
      async transform(callback) {
        callback({ add: (tool) => tools.set(tool.name, tool) });
        return { dispose };
      },
    },
    session: {
      async get() {
        return { id: "ses_fault", location: { directory: path } };
      },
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
    stopServer: () => {
      if (server.listening) { server.closeAllConnections(); server.close(); }
    },
    requests: () => requests,
    closed: () => connectionsClosed,
    started,
    committed,
    mode: (next) => writeFile(control, next),
    invoke: (name) =>
      tools
        .get(name)
        .execute(
          {},
          { sessionID: "ses_fault", signal: new AbortController().signal },
        ),
  };
}
test("a refused connection uses the CLI cold-start path once", async () => {
  const fixture = await Fixture("refused", "ok", undefined, true);
  try {
    fixture.stopServer();
    assert.equal((await fixture.invoke("amesh_whoami")).content[0].text, "fault-peer");
    assert.equal(await readFile(fixture.committed, "utf8"), "cli\n");
  } finally {
    await fixture.cleanup();
    fixture.stopServer();
  }
});

test("a malformed HTTP reply never falls back to the CLI", async () => {
  const fixture = await Fixture("bad-reply", "malformed-reply", undefined, true);
  try {
    await assert.rejects(fixture.invoke("amesh_job_create"), /outcome unknown/);
    assert.equal(fixture.requests(), 1);
    await assert.rejects(readFile(fixture.committed), { code: "ENOENT" });
  } finally {
    await fixture.cleanup();
    fixture.stopServer();
  }
});

for (const mode of ["empty", "malformed"]) {
  test(
    `registration ${mode} output fails and recovers`,
    { concurrency: true },
    async () => {
      const fixture = await Fixture(mode, mode, undefined, true);
      try {
        await assert.rejects(
          fixture.invoke("amesh_whoami"),
          /registration returned empty or invalid JSON/,
        );
        await fixture.mode("ok");
        assert.equal(
          (await fixture.invoke("amesh_whoami")).content[0].text,
          "fault-peer",
        );
      } finally {
        await fixture.cleanup();
        fixture.stopServer();
      }
    },
  );
}
test(
  "committed creation with lost response is not retried",
  { concurrency: true },
  async () => {
    const fixture = await Fixture("lost", "lost", undefined, true);
    try {
      /* The server records the creation before dropping its reply. */
      await assert.rejects(
        fixture.invoke("amesh_job_create"),
        /response incomplete; outcome unknown/,
      );
      await new Promise((done) => setTimeout(done, 100));
      assert.equal(await readFile(fixture.committed, "utf8"), "created\n");
      assert.equal(fixture.requests(), 1);
    } finally {
      await fixture.cleanup();
      fixture.stopServer();
    }
  },
);
test(
  "cleanup aborts an in-flight tool request",
  { concurrency: true },
  async () => {
    const fixture = await Fixture("cleanup", "hang", undefined, true);
    /* a timeout ends the call too, so the matcher names the abort itself */
    const operation = assert.rejects(
      fixture.invoke("amesh_wait"),
      /operation (?:was )?aborted/,
    );
    try {
      await Until(async () => {
        try {
          return await readFile(fixture.started);
        } catch {
          return false;
        }
      });
      await fixture.cleanup();
      await operation;
      await Until(() => fixture.closed() === 1);
    } finally {
      await fixture.cleanup();
      fixture.stopServer();
    }
  },
);
for (const [name, timeout] of [
  ["amesh_whoami", 250],
  ["amesh_wait", 2750],
]) {
  test(
    `${name} timeout closes its request after ${timeout}ms`,
    { concurrency: true },
    async () => {
      const fixture = await Fixture(name, "hang");
      try {
        const before = performance.now();
        await assert.rejects(
          fixture.invoke(name),
          /response incomplete; outcome unknown/,
        );
        const elapsed = performance.now() - before;
        assert(elapsed >= timeout && elapsed < timeout + 5000);
        assert.equal(fixture.requests(), 1);
        await Until(() => fixture.closed() === 1);
      } finally {
        await fixture.cleanup();
        fixture.stopServer();
      }
    },
  );
}

test(
  "cleanup bounds a stalled registration disposer",
  { concurrency: true },
  async () => {
    const fixture = await Fixture(
      "stalled-disposer",
      "ok",
      () => new Promise(() => {}),
    );
    const before = performance.now();
    let timer;
    try {
      await Promise.race([
        fixture.cleanup(),
        new Promise((_, reject) => {
          timer = setTimeout(
            () => reject(new Error("cleanup exceeded 5s")),
            5000,
          );
        }),
      ]);
      assert(performance.now() - before < 5000);
    } finally {
      clearTimeout(timer);
      fixture.stopServer();
    }
  },
);
