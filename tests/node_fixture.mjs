import assert from "node:assert/strict";
import childProcess, { spawn } from "node:child_process";
import { syncBuiltinESMExports } from "node:module";
import { Socket } from "node:net";
import { StringDecoder } from "node:string_decoder";
import { chmodSync, copyFileSync, writeFileSync } from "node:fs";

/* how long a test waits for something that must happen: only a hang lasts this long, so the
   limit never measures the machine. The mutation sweep, whose plugins do hang, sets a shorter one */
const HANG = 120000;
export const STUCK = Number(process.env.AMESH_TEST_STUCK_MS) || HANG;

/* a port nobody listens on. Not 1: fetch and WebSocket refuse that one by themselves */
export const CLOSED = 2;

/* a connection that never opens, as to a hub whose machine is off: what an http.Agent creates */
export const NeverOpens = () => Object.assign(new Socket(), { connecting: true });

export async function Until(predicate, message) {
  const deadline = performance.now() + STUCK;
  while (!(await predicate())) {
    assert(performance.now() < deadline, message);
    await new Promise((done) => setTimeout(done, 20));
  }
}

/* A plugin does without a child process after 12 or 15 seconds and without the hub's answer after
   one or five. A slow machine uses that up, and what a test waits for then never comes, so a
   harness calls this before it loads the plugin: only a hang lasts that long */
export function Patience() {
  const { execFile } = childProcess;
  childProcess.execFile = (file, args, options, done) => {
    Known(options.timeout, args[0] === "hook" ? [12000] : [15000, 65000]);
    return execFile(file, args, { ...options, timeout: HANG }, done);
  };
  syncBuiltinESMExports();
  const { timeout } = AbortSignal;
  AbortSignal.timeout = (ms) => {
    Known(ms, [1000, 5000, 55000, 60000]);
    return timeout.call(AbortSignal, HANG);
  };
}
/* a plugin's beat runs when a test calls what this returns: one of its own, landing between two
   counts, would fail a test on a slow machine */
export function Beats() {
  const beats = new Set();
  globalThis.setInterval = (run, ms) => {
    Known(ms, [10000]);
    beats.add(run);
    return run;
  };
  globalThis.clearInterval = (run) => beats.delete(run);
  return () => beats.forEach((run) => run());
}
/* a longer limit would hide one that is too short for the work. The run ends here, because the
   plugin takes what is thrown at it for a failed call */
function Known(ms, limits) {
  if (limits.includes(ms)) return;
  process.stderr.write(`${new Error(`the plugin asks for ${ms}ms, not for one of ${limits}`).stack}\n`);
  process.exit(1);
}

/* the same for a limit that the plugin keeps with a timer of its own */
export function Lengthen(source, limit) {
  assert.equal(source.split(limit).length, 2, limit + " must appear exactly once in the plugin");
  return source.replace(limit, limit.replace(/\d+\)$/, HANG + ")"));
}

/* execFile needs a native executable on Windows; the launcher runs the sibling script
   with the original argv, standard streams and exit status. */
export function WriteExecutable(path, unixSource, windowsSource = unixSource) {
  if (process.platform !== "win32") {
    writeFileSync(path, unixSource);
    chmodSync(path, 0o755);
    return path;
  }
  const launcher = process.env.AMESH_TEST_NODE_FIXTURE;
  assert(launcher, "Windows Node fixture launcher must be supplied by the Rust harness");
  process.env.AMESH_TEST_NODE = process.execPath;
  writeFileSync(path + ".cjs", windowsSource);
  copyFileSync(launcher, path + ".exe");
  return path + ".exe";
}

/* the harness prints one line per subtest as soon as it finishes, so the sweep stops at
the target's own verdict instead of waiting for the subtests behind it */
export function RunHarness(args, { timeout, spawned, ...options }, target) {
  return new Promise((done, reject) => {
    const windows = process.platform === "win32";
    const launcher = windows ? process.env.AMESH_TEST_NODE_FIXTURE : process.execPath;
    assert(launcher, "Windows Node fixture launcher must be supplied by the Rust harness");
    const child = spawn(launcher, windows ? ["--amesh-lane", ...args] : args, {
      ...options,
      env: { ...(options.env ?? process.env), AMESH_TEST_NODE: process.execPath },
      stdio: ["ignore", "pipe", "pipe"],
      detached: !windows,
    });
    spawned?.(child);
    const out = new StringDecoder("utf8");
    const err = new StringDecoder("utf8");
    let stdout = "";
    let stderr = "";
    let pending = "";
    /* null until the target reports; true when it failed, false when it passed */
    let verdict = null;
    const fail = (error) => {
      if (timer) clearTimeout(timer);
      child.stdout.destroy();
      child.stderr.destroy();
      child.unref();
      reject(error);
    };
    const stop = () => {
      try {
        if (windows) child.kill("SIGKILL");
        else process.kill(-child.pid, "SIGKILL");
      } catch (error) {
        /* Darwin skips zombies when signalling our own, same-user process group. */
        if (windows || (error.code !== "ESRCH" &&
            !(process.platform === "darwin" && error.code === "EPERM"))) fail(error);
      }
    };
    const timer = timeout ? setTimeout(stop, timeout) : null;
    child.on("error", fail);
    const Line = (line) => {
      stdout += line + "\n";
      if (verdict !== null) return;
      const match = /^\s*([\u2716\u2714]) (.+?) \([\d.]+ms\)\s*$/.exec(line);
      if (!match || !match[2].includes(target)) return;
      verdict = match[1] === "\u2716";
      stop();
    };
    child.stdout.on("data", (chunk) => {
      pending += out.write(chunk);
      for (let at = pending.indexOf("\n"); at >= 0; ) {
        Line(pending.slice(0, at));
        pending = pending.slice(at + 1);
        at = pending.indexOf("\n");
      }
    });
    child.stderr.on("data", (chunk) => {
      stderr += err.write(chunk);
    });
    child.on("close", (status, signal) => {
      if (timer) clearTimeout(timer);
      stop();
      if (pending) Line(pending);
      done({ status, signal, stdout, stderr: stderr + err.end(), verdict });
    });
  });
}
