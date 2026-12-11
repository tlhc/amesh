import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { StringDecoder } from "node:string_decoder";
import { chmodSync, copyFileSync, writeFileSync } from "node:fs";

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
export function RunHarness(args, { timeout, ...options }, target) {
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
