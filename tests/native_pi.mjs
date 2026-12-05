/* A native check's stand-in for Pi: loads the extension amesh setup wrote, starts a session the
way Pi does, and stays until something ends it, so the check can end it with its whole process
tree. The session start is where the extension starts a hub when none answers.

usage: node tests/native_pi.mjs <extension file> <working directory> */
import { readFile } from "node:fs/promises";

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
console.log("session started");
setInterval(() => {}, 1 << 30);
