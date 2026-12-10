import assert from "node:assert/strict";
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
