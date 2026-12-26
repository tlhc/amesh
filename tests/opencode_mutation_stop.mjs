import assert from "node:assert/strict";
import { existsSync } from "node:fs";
import { join } from "node:path";
import { test } from "node:test";
import { RunHarness, STUCK } from "./node_fixture.mjs";

const root = process.argv[2];
assert(root);

/* a lane that nothing ends but the harness */
const endless = "setInterval(() => {}, 1000);";
/* a lane the harness fails to stop would outlive this process, so whatever is left of it is
   ended here: its group or, on Windows, the launcher its job ends with */
async function StoppedRun(lane, options) {
  let child;
  let late;
  const left = new Promise((_, reject) => {
    late = setTimeout(() => reject(new Error("the lane or its child was left running")), STUCK);
  });
  const spawned = (started) => {
    child = started;
  };
  const run = RunHarness(["-e", lane], { ...options, spawned }, "target");
  try {
    return await Promise.race([run, left]);
  } finally {
    clearTimeout(late);
    try {
      if (process.platform === "win32") child.kill("SIGKILL");
      else process.kill(-child.pid, "SIGKILL");
    } catch {}
  }
}

test("a mutation verdict stops the lane and its child", async () => {
  const ready = join(root, "ready");
  const descendant = `
    const fs = require("node:fs");
    fs.writeFileSync(${JSON.stringify(ready)}, "");
    process.send("ready");
    setInterval(() => {}, 1000);
  `;
  const lane = `
    ${endless}
    const child = require("node:child_process").spawn(
      process.execPath, ["-e", ${JSON.stringify(descendant)}],
      { stdio: ["ignore", "inherit", "inherit", "ipc"] });
    child.on("message", () => console.log("\\u2716 target (1ms)"));
  `;
  /* without a timer only the verdict can stop the lane. The child holds the lane's output, so
     a run that ended proves the child is gone too */
  const run = await StoppedRun(lane, {});
  assert.equal(run.verdict, true, run.stdout + run.stderr);
  assert(existsSync(ready), "the child ran before the verdict");
  assert.equal(run.signal, "SIGKILL", "the lane must be stopped");
});

test("a mutation timer stops a lane with no verdict", async () => {
  const run = await StoppedRun(endless, { timeout: 500 });
  assert.equal(run.verdict, null);
  assert.equal(run.signal, "SIGKILL", "the timer must stop the lane");
});

test("an ending lane accepts its final verdict", async () => {
  const source = 'process.stdout.write("\\u2716 target (1ms)\\n", () => process.exit(0))';
  const lanes = Array.from({ length: 6 }, () =>
    RunHarness(["-e", source], { timeout: STUCK }, "target"),
  );
  /* Let the children print and exit while the parent's event loop is occupied. */
  Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 1000);
  const results = await Promise.allSettled(lanes);
  for (const result of results) {
    assert.equal(result.status, "fulfilled", String(result.reason));
    assert.equal(result.value.verdict, true);
  }
});
