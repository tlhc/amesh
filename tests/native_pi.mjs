/* A native check's stand-in for Pi: loads the extension amesh setup wrote, starts a session the
way Pi does, and stays until something ends it, so the check can end it with its whole process
tree. The session start is where the extension starts a hub when none answers.

usage: node tests/native_pi.mjs <extension file> <working directory> */
import childProcess from "node:child_process";
import { readFile } from "node:fs/promises";
import { syncBuiltinESMExports } from "node:module";

/* tells apart a hub the extension starts itself from one amesh's own hook starts when the
extension's start fell through: only the extension spawns serve directly. The real child comes
back, so nothing the extension does changes */
const originalSpawn = childProcess.spawn;
childProcess.spawn = (...args) => {
  const child = originalSpawn(...args);
  if (JSON.stringify(args[1]) === JSON.stringify(["serve"])) {
    child.on("spawn", () => console.log("Pi directly spawned serve"));
  }
  return child;
};
syncBuiltinESMExports();

const [extension, cwd] = process.argv.slice(2);
const source = await readFile(extension, "utf8");
const { default: AmeshHooks } = await import(`data:text/javascript;base64,${Buffer.from(source).toString("base64")}`);
const handlers = new Map();
AmeshHooks({
  on(event, handler) {
    handlers.set(event, handler);
  },
  sendMessage() {},
  sendUserMessage() {},
  registerTool() {},
});
await handlers.get("session_start")({}, {
  cwd,
  sessionManager: { getSessionId: () => "native-pi-session", buildContextEntries: () => [] },
});
/* the extension keeps its own failures to itself, so the check asks the hub whether the
session registered */
console.log("session start returned");
setInterval(() => {}, 1 << 30);
