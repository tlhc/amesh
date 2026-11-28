import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { test } from "node:test";
const source = await readFile(process.argv[2], "utf8");
const plugin = (
  await import(
    `data:text/javascript;base64,${Buffer.from(source).toString("base64")}`
  )
).default;
const Flush = () => new Promise((resolve) => setImmediate(resolve));
function Fixture(route = { type: "session", sessionID: "root-a" }) {
  const originalInterval = globalThis.setInterval;
  const originalClear = globalThis.clearInterval;
  let tick,
    listener,
    cleared = false,
    unlistened = false;
  const calls = [],
    toasts = [];
  let perform = (_input, { signal }) =>
    new Promise((_resolve, reject) => {
      signal.addEventListener("abort", () => reject(signal.reason), { once: true });
    });
  globalThis.setInterval = (callback) => {
    tick = callback;
    return { unref() {} };
  };
  globalThis.clearInterval = () => {
    cleared = true;
  };
  const sessions = new Map(
    ["root-a", "root-b", "child"].map((id) => [
      id,
      {
        id,
        parentID: id === "child" ? "root-a" : undefined,
        location: { directory: "/" + (id === "root-b" ? "b" : "a") },
        time: { idle: 1, viewed: 1 },
      },
    ]),
  );
  const ctx = {
    ui: {
      router: { current: () => route },
      toast: { show: (value) => toasts.push(value) },
    },
    data: {
      session: {
        root: (id) => (id === "child" ? "root-a" : id),
        get: (id) => sessions.get(id),
        status: () => "idle",
        family: (id) => [id],
        permission: { list: () => [] },
      },
      listen: (callback) => {
        listener = callback;
        return () => {
          unlistened = true;
        };
      },
    },
    client: {
      rpc: {
        call: (input, options) => {
          calls.push({ input, options });
          return perform(input, options);
        },
      },
    },
  };
  const cleanup = plugin.setup(ctx);
  return {
    ctx,
    calls,
    toasts,
    route: (next) => {
      route = next;
    },
    perform: (next) => {
      perform = next;
    },
    event: (event) => listener({ details: event }),
    tick: async () => {
      tick();
      await Flush();
    },
    cleanup,
    closed: () => cleared && unlistened,
    dispose() {
      cleanup();
      globalThis.setInterval = originalInterval;
      globalThis.clearInterval = originalClear;
    },
  };
}
test("home does not create or enroll historical sessions", async () => {
  const f = Fixture({ type: "home" });
  try {
    await f.tick();
    assert.equal(f.calls.length, 0);
  } finally {
    f.dispose();
  }
});
test("opening an already-read root immediately joins its own location", async () => {
  const f = Fixture();
  try {
    await Flush();
    assert.equal(f.calls.length, 1);
    assert.deepEqual(f.calls[0].input, {
      rpcID: "amesh",
      method: "join",
      input: { sessionID: "root-a", state: "idle", watch: true },
      location: { directory: "/a" },
    });
    await f.tick();
    assert.equal(f.calls.length, 1);
    f.route({ type: "session", sessionID: "child" });
    await f.tick();
    assert.equal(f.calls.length, 1);
    f.route({ type: "session", sessionID: "root-b" });
    await f.tick();
    assert.equal(f.calls.length, 2);
    assert.equal(f.calls[1].input.location.directory, "/b");
    assert.equal(f.calls[0].options.signal.aborted, false);
    f.cleanup();
    assert(f.calls.every((call) => call.options.signal.aborted));
  } finally {
    f.dispose();
  }
});
test("only matching shutdown and reconnection reset an open watch", async () => {
  const f = Fixture();
  try {
    await Flush();
    f.event({
      type: "location.shutdown",
      location: { directory: "/unrelated" },
    });
    await f.tick();
    assert.equal(f.calls.length, 1);
    f.event({ type: "location.shutdown", location: { directory: "/a" } });
    await f.tick();
    assert.equal(f.calls.length, 2);
    f.event({ type: "server.connected" });
    await f.tick();
    assert.equal(f.calls.length, 3);
  } finally {
    f.dispose();
  }
});
test("shutdown during an in-flight join cannot suppress rejoining", async () => {
  const f = Fixture({ type: "home" });
  let done;
  try {
    f.perform(
      () =>
        new Promise((resolve) => {
          done = resolve;
        }),
    );
    f.route({ type: "session", sessionID: "root-a" });
    await f.tick();
    f.event({ type: "location.shutdown", location: { directory: "/a" } });
    done({ output: {} });
    await Flush();
    f.perform(async () => ({ output: {} }));
    await f.tick();
    assert.equal(f.calls.length, 2);
  } finally {
    f.dispose();
  }
});
test("RPC failure backs off and cleanup stops the observer", async () => {
  const f = Fixture({ type: "home" });
  try {
    f.perform(async () => {
      throw new Error("unavailable");
    });
    f.route({ type: "session", sessionID: "root-a" });
    await f.tick();
    await f.tick();
    assert.equal(f.calls.length, 1);
    assert.equal(f.toasts.length, 1);
    f.cleanup();
    assert(f.closed());
    await f.tick();
    assert.equal(f.calls.length, 1);
  } finally {
    f.dispose();
  }
});

test("a failed join retries after its backoff even when the wall clock steps back", async () => {
  const originalNow = performance.now;
  const originalDateNow = Date.now;
  let now = performance.now();
  performance.now = () => now;
  const f = Fixture({ type: "home" });
  try {
    f.perform(async () => {
      throw new Error("unavailable");
    });
    f.route({ type: "session", sessionID: "root-a" });
    await f.tick();
    await f.tick();
    assert.equal(f.calls.length, 1);
    const wall = originalDateNow();
    Date.now = () => wall - 3600 * 1000;
    now += 1001;
    await f.tick();
    await f.tick();
    assert.equal(f.calls.length, 2, "the first backoff is 1 s of monotonic time");
  } finally {
    f.dispose();
    performance.now = originalNow;
    Date.now = originalDateNow;
  }
});

test("opening reports running and child approval states", async () => {
  const f = Fixture({ type: "home" });
  try {
    f.ctx.data.session.status = () => "running";
    f.route({ type: "session", sessionID: "root-a" });
    await f.tick();
    assert.equal(f.calls[0].input.input.state, "work");
    f.ctx.data.session.family = () => ["child"];
    f.ctx.data.session.permission.list = (id) =>
      id === "child" ? [{ id: "approval" }] : [];
    f.route({ type: "session", sessionID: "root-b" });
    await f.tick();
    assert.equal(f.calls[1].input.input.state, "wait");
  } finally {
    f.dispose();
  }
});

test("terminal join failure shows reload once and stops retrying", async () => {
  const f = Fixture({ type: "home" });
  try {
    f.perform(async () => {
      throw {
        type: "stopped",
        message: "amesh root is stopped; run opencode reload",
      };
    });
    f.route({ type: "session", sessionID: "root-a" });
    await f.tick();
    assert.match(f.toasts[0].message, /opencode reload/);
    f.event({ type: "server.connected" });
    await new Promise((resolve) => setTimeout(resolve, 1100));
    await f.tick();
    assert.equal(f.calls.length, 1);
    f.event({ type: "location.shutdown", location: { directory: "/a" } });
    await f.tick();
    assert.equal(f.calls.length, 2);
  } finally {
    f.dispose();
  }
});

test("a settled watch reconnects after server-only plugin replacement", async () => {
  const f = Fixture({ type: "home" });
  let finish;
  try {
    f.perform(
      () => new Promise((resolve) => {
        finish = resolve;
      }),
    );
    f.route({ type: "session", sessionID: "root-a" });
    await f.tick();
    finish({ output: {} });
    await Flush();
    await new Promise((resolve) => setTimeout(resolve, 1100));
    await f.tick();
    assert.equal(f.calls.length, 2);
  } finally {
    f.dispose();
  }
});

test("closing an internal tab cancels only its watch and never enrolls unvisited tabs", async () => {
  const f = Fixture({ type: "home" });
  let open = ["root-a", "root-b"];
  f.ctx.ui.tabs = {
    enabled: () => true,
    list: () => open.map((sessionID) => ({ sessionID })),
  };
  try {
    await f.tick();
    assert.equal(f.calls.length, 0);
    f.route({ type: "session", sessionID: "root-a" });
    await f.tick();
    assert.equal(f.calls.length, 1);
    f.route({ type: "session", sessionID: "root-b" });
    await f.tick();
    assert.equal(f.calls.length, 2);
    assert(!f.calls[0].options.signal.aborted);
    open = ["root-b"];
    await f.tick();
    assert(f.calls[0].options.signal.aborted);
    assert(!f.calls[1].options.signal.aborted);
    open.push("root-a");
    f.route({ type: "session", sessionID: "root-a" });
    await f.tick();
    assert.equal(f.calls.length, 3);
  } finally {
    f.dispose();
  }
});

test("a stale aborted request cannot block a replacement or overwrite it with a late error", async () => {
  const f = Fixture({ type: "home" });
  let rejectOld;
  try {
    f.perform(
      () => new Promise((_resolve, reject) => {
        rejectOld = reject;
      }),
    );
    f.route({ type: "session", sessionID: "root-a" });
    await f.tick();
    f.event({ type: "server.connected" });
    f.perform(() => new Promise(() => {}));
    await f.tick();
    assert.equal(f.calls.length, 2);
    assert(f.calls[0].options.signal.aborted);
    rejectOld({ type: "stopped", message: "outdated" });
    await Flush();
    await f.tick();
    assert.equal(f.toasts.length, 0);
    assert.equal(f.calls.length, 2);
    assert(!f.calls[1].options.signal.aborted);
  } finally {
    f.dispose();
  }
});

test("terminal failure after a transient error still shows its action", async () => {
  const f = Fixture({ type: "home" });
  try {
    f.perform(async () => {
      throw new Error("temporary");
    });
    f.route({ type: "session", sessionID: "root-a" });
    await f.tick();
    f.perform(async () => {
      throw { type: "stopped", message: "run opencode reload" };
    });
    await new Promise((resolve) => setTimeout(resolve, 1100));
    await f.tick();
    assert.equal(f.toasts.length, 2);
    assert.match(f.toasts[1].message, /opencode reload/);
  } finally {
    f.dispose();
  }
});
