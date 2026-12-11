import assert from "node:assert/strict";
import { existsSync } from "node:fs";
import { join } from "node:path";
import { test } from "node:test";
import { RunHarness } from "./node_fixture.mjs";

const root = process.argv[2];
assert(root);

test("a mutation verdict stops the lane and its child", async () => {
  const ready = join(root, "ready");
  const survived = join(root, "survived");
  const descendant = `
    const fs = require("node:fs");
    fs.writeFileSync(${JSON.stringify(ready)}, "");
    process.send("ready");
    setTimeout(() => {
      fs.writeFileSync(${JSON.stringify(survived)}, "");
      process.exit(0);
    }, 10000);
  `;
  const lane = `
    const child = require("node:child_process").spawn(
      process.execPath, ["-e", ${JSON.stringify(descendant)}],
      { stdio: ["ignore", "inherit", "inherit", "ipc"] });
    child.on("message", () => console.log("\\u2716 target (1ms)"));
  `;
  const run = await RunHarness(["-e", lane], { timeout: 30000 }, "target");
  assert.equal(run.verdict, true, run.stdout + run.stderr);
  assert(existsSync(ready), "the child ran before the verdict");
  assert(!existsSync(survived), "the child must die with the lane");
  assert.equal(run.signal, "SIGKILL", "the lane must be stopped");
});

test("a mutation timer stops a lane with no verdict", async () => {
  const run = await RunHarness(
    ["-e", "setTimeout(() => process.exit(0), 5000)"],
    { timeout: 500 },
    "target",
  );
  assert.equal(run.verdict, null);
  assert.equal(run.signal, "SIGKILL", "the timer must stop the lane");
});

test("an ending lane accepts its final verdict", async () => {
  const source = 'process.stdout.write("\\u2716 target (1ms)\\n", () => process.exit(0))';
  const lanes = Array.from({ length: 6 }, () =>
    RunHarness(["-e", source], { timeout: 10000 }, "target"),
  );
  /* Let the children print and exit while the parent's event loop is occupied. */
  Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 1000);
  const results = await Promise.allSettled(lanes);
  for (const result of results) {
    assert.equal(result.status, "fulfilled", String(result.reason));
    assert.equal(result.value.verdict, true);
  }
});
