import { execFile, spawn } from "node:child_process";
import { randomUUID } from "node:crypto";
import {
  closeSync,
  fsyncSync,
  mkdirSync,
  openSync,
  readFileSync,
  readSync,
  renameSync,
  statSync,
  truncateSync,
  writeSync,
} from "node:fs";
import http from "node:http";
import net from "node:net";
import { homedir } from "node:os";
import { dirname, isAbsolute, join, resolve } from "node:path";

function EscapeAttr(value) {
  return String(value)
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;");
}

function EscapeBody(value) {
  return String(value).replaceAll("&", "&amp;").replaceAll("<", "&lt;");
}

export function ExecError(error, stdout, stderr, timeoutMs) {
  const detail = String(stderr || stdout || "").trim();
  let reason = "";
  if (error.killed) {
    reason = ` (killed by ${error.signal || "timeout"} after ${timeoutMs}ms)`;
  } else if (error.signal) {
    reason = ` (terminated by ${error.signal})`;
  } else if (error.code !== undefined && error.code !== null) {
    reason = ` (exit ${error.code})`;
  }
  return new Error((detail || error.message) + reason);
}

function BindParts() {
  const bind = process.env.AMESH_BIND || "127.0.0.1:8378";
  if (bind.startsWith("[")) {
    const end = bind.indexOf("]");
    return { bind, host: bind.slice(1, end), port: Number(bind.slice(end + 2)) };
  }
  const i = bind.lastIndexOf(":");
  return { bind, host: bind.slice(0, i), port: Number(bind.slice(i + 1)) };
}

function StateFile() {
  const state = process.env.AMESH_STATE;
  let file;
  if (state) {
    file = isAbsolute(state) ? state : resolve(process.cwd(), state);
    if (file.endsWith(".json")) {
      file = `${file.slice(0, -5)}.db`;
    }
  } else {
    file = join(homedir(), ".amesh", "state.db");
  }
  return file;
}

function StateDir() {
  return dirname(StateFile());
}

function LocalBind(host) {
  return host === "127.0.0.1" || host === "::1" || host === "0.0.0.0" || host === "::";
}

function ProbeHealth(ms) {
  const { host, port } = BindParts();
  const cap = Math.min(300, Math.max(1, ms));
  return new Promise((resolveHealth) => {
    let done = false;
    const finish = (value) => {
      if (done) {
        return;
      }
      done = true;
      resolveHealth(value);
    };
    const req = http.get({ host, port, path: "/health" }, (res) => {
      let body = "";
      res.on("data", (chunk) => {
        body += chunk;
        if (body.length > 4096) {
          req.destroy();
          finish(false);
        }
      });
      res.on("end", () => {
        try {
          const json = JSON.parse(body);
          finish(json.ok === true && json.name === "amesh");
        } catch {
          finish(false);
        }
      });
    });
    req.on("error", () => finish(false));
    const timer = setTimeout(() => {
      req.destroy();
      finish(false);
    }, cap);
    timer.unref?.();
  });
}

function PortOpen() {
  const { host, port } = BindParts();
  return new Promise((resolve) => {
    const socket = net.connect({ host, port }, () => {
      socket.end();
      resolve(true);
    });
    socket.setTimeout(200, () => {
      socket.destroy();
      resolve(false);
    });
    socket.on("error", () => resolve(false));
  });
}

/* the accept log: a record is written and flushed here before its recv leaves, so a crash
before the injection replays it instead of losing it. the same file carries the ids already
handed to pi, which is what turns a replay into an acknowledgement instead of a second
message */
const heldSeconds = 24 * 3600;
const doneKeep = 512;
const logLimit = 8 * 1024 * 1024;

/* The installed profile owns this log even when Pi loads a copy elsewhere. */
function LogDir() {
  return join(agentDir, "amesh-inbox");
}

function LogFile(peer, directory) {
  return join(directory, `${String(peer || "unbound").replace(/[^A-Za-z0-9._-]/g, "_")}.jsonl`);
}

function ReadLog(file) {
  let raw;
  try {
    raw = readFileSync(file, "utf8");
  } catch (error) {
    if (error.code !== "ENOENT") {
      throw error;
    }
    return [];
  }
  const rows = [];
  for (const line of raw.split("\n")) {
    if (!line) {
      continue;
    }
    try {
      const row = JSON.parse(line);
      if (row && typeof row.id === "string") {
        rows.push(row);
      }
    } catch {
      /* a torn tail means its append never finished, so no recv ever named that id */
    }
  }
  return rows;
}

function TornTail(file) {
  let size = 0;
  try {
    size = statSync(file).size;
  } catch {
    return false;
  }
  if (size === 0) {
    return false;
  }
  const fd = openSync(file, "r");
  try {
    const last = Buffer.alloc(1);
    readSync(fd, last, 0, 1, size - 1);
    return last[0] !== 0x0a;
  } finally {
    closeSync(fd);
  }
}

function SyncDir(path) {
  try {
    const fd = openSync(path, "r");
    try {
      fsyncSync(fd);
    } finally {
      closeSync(fd);
    }
  } catch {
    /* a filesystem that cannot sync a directory has nothing extra to offer */
  }
}

/* appending onto a torn tail would weld the new row to the broken one and lose both, so the
tail is closed first; a short write means the row is not on disk and the caller must not ack */
function WriteLog(file, rows, truncate = false) {
  mkdirSync(dirname(file), { recursive: true });
  if (!truncate && TornTail(file)) {
    const tail = openSync(file, "a");
    try {
      writeSync(tail, "\n");
      fsyncSync(tail);
    } finally {
      closeSync(tail);
    }
  }
  const text = rows.map((row) => `${JSON.stringify(row)}\n`).join("");
  const fd = openSync(file, truncate ? "w" : "a");
  try {
    if (text.length > 0) {
      const wrote = writeSync(fd, text);
      if (wrote !== Buffer.byteLength(text)) {
        throw new Error(`short log write: ${wrote} of ${Buffer.byteLength(text)} bytes`);
      }
    }
    fsyncSync(fd);
  } finally {
    closeSync(fd);
  }
}

async function Ensure() {
  const deadline = performance.now() + 2000;
  const left = () => Math.max(0, deadline - performance.now());
  if (await ProbeHealth(left())) {
    return;
  }
  if (left() === 0) {
    return;
  }
  const { host } = BindParts();
  if (!LocalBind(host) || (await PortOpen())) {
    return;
  }
  const file = StateFile();
  const dir = StateDir();
  let log;
  try {
    mkdirSync(dir, { recursive: true });
    const logFile = join(dir, "serve.log");
    /* cut by path: Windows shortens a file only through a handle that may write anywhere in it,
    which a handle opened for appending may not */
    if ((statSync(logFile, { throwIfNoEntry: false })?.size ?? 0) > 1_000_000) {
      truncateSync(logFile, 0);
    }
    log = openSync(logFile, "a");
    const child = spawn(executable, ["serve"], {
      detached: true,
      stdio: ["ignore", log, log],
      cwd: dir,
      /* on Windows the hub would stay in Pi's process tree and end with it; amesh starts itself
      anew outside the tree when it finds this, the handshake its own detached start uses */
      env: { ...process.env, AMESH_STATE: file, AMESH_RELAUNCH_DETACHED: "1" },
    });
    child.on("error", () => {});
    child.unref();
  } catch {
    return;
  } finally {
    if (log !== undefined) {
      try {
        closeSync(log);
      } catch {
        /* already closed */
      }
    }
  }
  while (left() > 0) {
    if (await ProbeHealth(left())) {
      return;
    }
    await new Promise((resolve) => setTimeout(resolve, Math.min(50, left())));
  }
}

export default function AmeshHooks(pi) {
  let socket;
  let wantsSocket = false;
  let intro = false;
  let selfId = peerId;
  let dead = false;
  let inflight = false;
  /* the batch handed to pi; message_start clears the gate only when that same text arrives
  as a user message */
  let inflightText = null;
  let reminded = false;
  let pendingSeen = false;
  let landedAsk = false;
  let warned = false;
  let localSession;
  let treeGeneration = 0;
  let inboundSessionId;
  const pending = [];
  const accepted = new Map();
  const logDirectory = LogDir();
  let logFile = null;
  let logLoaded = false;
  let logStale = false;
  let owner = null;
  let nextOwner = null;
  let ownerRetry = null;
  let resumeSession = false;
  let recoveryFile = null;
  const ownerLogs = new Set();
  let ownerErrorLogged = false;
  const httpInbox = [];

  function CloseSocket() {
    const previous = socket;
    socket = null;
    clearTimeout(retry);
    retry = null;
    clearInterval(beat);
    beat = null;
    previous?.close();
  }

  function Release(held) {
    if (!held) {
      return Promise.resolve();
    }
    held.stopping = true;
    if (held.closed || held.child.exitCode !== null || held.child.signalCode !== null) {
      return Promise.resolve();
    }
    return new Promise((resolve) => {
      held.child.once("close", resolve);
      held.child.stdin.end();
    });
  }

  function OwnerError(message) {
    if (!ownerErrorLogged) {
      ownerErrorLogged = true;
      console.error(`[amesh] log owner: ${message}`);
    }
  }

  function Acquire(file) {
    mkdirSync(dirname(file), { recursive: true });
    const child = spawn(executable, ["hook", "hold", `${file}.owner`], {
      stdio: ["pipe", "pipe", "pipe"],
    });
    let started;
    const held = { file, child, ready: false, stopping: false,
      started: new Promise((resolve) => { started = resolve; }) };
    child.stdin.on("error", () => {});
    let output = "";
    child.stdout.setEncoding("utf8");
    child.stdout.on("data", (part) => {
      output += part;
      while (output.includes("\n")) {
        const end = output.indexOf("\n");
        const line = output.slice(0, end);
        output = output.slice(end + 1);
        if (line.startsWith("waiting ") && !ownerLogs.has(file)) {
          ownerLogs.add(file);
          console.error(`[amesh] delivery for ${file} is owned by pid ${line.slice(8) || "unknown"}; this window is not receiving amesh messages as its new identity while waiting`);
        }
        if (line !== "owner" || held.ready || held.stopping || dead) {
          started();
          continue;
        }
        held.ready = true;
        ownerErrorLogged = false;
        started();
        if (EnsureLog()) {
          if (resumeSession && lastCtx) {
            resumeSession = false;
            void SessionStart({}, lastCtx);
          } else {
            EnqueueInbox({});
            if (wantsSocket) {
              Connect(selfId);
            }
            Flush();
          }
        }
      }
    });
    child.stderr.on("data", (part) => OwnerError(String(part).trim()));
    child.on("error", (error) => OwnerError(error.message));
    child.on("close", (code, signal) => {
      held.closed = true;
      held.ready = false;
      started();
      if (held.stopping || dead) {
        return;
      }
      OwnerError(`${file}: holder exited (${signal || code})`);
      CloseSocket();
      if (owner === held) {
        recoveryFile = held.file;
        owner = null;
        logLoaded = false;
      }
      if (nextOwner === held) {
        nextOwner = null;
      }
      clearTimeout(ownerRetry);
      ownerRetry = setTimeout(() => EnsureLog(), Backoff());
      ownerRetry.unref?.();
    });
    return held;
  }

  function RetryDelivery() {
    CloseSocket();
    retry = setTimeout(() => {
      EnqueueInbox({});
      Connect(selfId);
    }, Backoff());
    retry.unref?.();
  }

  /* entries the batch carried that no session entry has confirmed yet; Esc leaves them
  nowhere in pi, while an abort without Esc keeps them queued inside pi until a later run */
  let inflightBatch = null;
  let awaitingQueue = [];
  let verifyTimer = null;
  const REINJECT_MAX = 3;

  function ScheduleVerify(delay) {
    clearTimeout(verifyTimer);
    verifyTimer = setTimeout(() => {
      verifyTimer = null;
      Verify(lastCtx);
    }, delay ?? 25);
    verifyTimer.unref?.();
  }

  function EntryText(entry) {
    const content = entry?.message?.content;
    if (typeof content === "string") {
      return content;
    }
    if (Array.isArray(content)) {
      return content.map((part) => (typeof part?.text === "string" ? part.text : "")).join("");
    }
    return "";
  }

  /* a record enters the session as a user message; a tool result or a reply can quote its
  marker without pi ever having taken the record */
  function MarkerIn(entries, id, depth = 400) {
    const marker = `record-id="${EscapeAttr(id)}"`;
    for (let i = entries.length - 1; i >= 0 && i >= entries.length - depth; i--) {
      const entry = entries[i];
      if (entry?.type === "message" && entry.message?.role === "user" && EntryText(entry).includes(marker)) {
        return true;
      }
    }
    return false;
  }

  function Verify(ctx) {
    if (dead || !ctx?.sessionManager || ctx.sessionManager.getSessionId() !== localSession) {
      return;
    }
    const candidates = [...(inflightBatch ?? []), ...awaitingQueue].filter(Mine);
    if (!candidates.length && !wholePending.length) {
      return;
    }
    /* the model sees the current compacted branch. Transport can be confirmed by an entry
    anywhere in the tree, even one the current branch no longer carries. Avoid copying the
    whole tree unless a record still needs that fallback. */
    let current = [];
    if (wholePending.length || candidates.some((item) => item.type === "ask" && item.cid)) {
      try {
        const view = ctx.sessionManager.buildContextEntries?.();
        if (Array.isArray(view)) current = view;
      } catch (error) {
        console.error(`[amesh] read current context for shown: ${error.message}`);
      }
    }
    const visible = new Set(candidates.filter((item) => item.id && MarkerIn(current, item.id, Infinity)));
    let history;
    const landed = (item) => {
      if (!Mine(item)) return false;
      if (!item.id || visible.has(item)) return true;
      history ??= ctx.sessionManager.getEntries?.() ?? [];
      return Array.isArray(history) && MarkerIn(history, item.id, Infinity);
    };
    const batch = inflightBatch ? inflightBatch.filter(landed) : [];
    const waiting = awaitingQueue.filter(landed);
    const cids = [...visible].filter((item) => item.type === "ask" && item.cid).map((item) => item.cid);
    if (cids.length) {
      landedAsk = true;
      ReportShown(cids);
    }
    if (batch.length) {
      Complete(batch);
      inflightBatch = inflightBatch.filter((item) => !batch.includes(item));
      if (!inflightBatch.length) {
        inflightBatch = null;
      }
    }
    if (waiting.length) {
      Complete(waiting);
      awaitingQueue = awaitingQueue.filter((item) => !waiting.includes(item));
    }
    ReportWhole(current);
  }

  /* a hook that reads pending must wait for native presentations already proved here to
  reach the hub; the model and the next hook can both run before a timer fires */
  let showing = Promise.resolve();
  function ReportShown(cids, generation) {
    const peer = selfId;
    const session = localSession;
    if (!cids.length || !peer || !session) {
      return;
    }
    showing = showing.then(async () => {
      if (!dead && peer === selfId && session === localSession &&
          (generation === undefined || generation === treeGeneration)) {
        await PostHub("/asks/shown", {
          peer_id: peer,
          session_id: session,
          correlation_ids: cids,
        }, 5000);
      }
    }).catch((error) => console.error(`[amesh] report shown: ${error.message}`));
  }

  /* a stuck hub must not make the hook wait for an entire queue of presentation hints.
  If the report hasn't reached it yet, the normal hook read can still show the full ask. */
  async function WaitShown() {
    let timer;
    try {
      await Promise.race([showing, new Promise((resolve) => { timer = setTimeout(resolve, 2000); })]);
    } finally {
      clearTimeout(timer);
    }
  }

  /* a draft can be discarded, or appended after the hook returns. Only its own entry
  proves presentation; an older reminder of the same kind cannot prove this one. */
  let wholePending = [];
  function WholeMessage(customType, content, cids, generation) {
    const message = { customType, content, display: true };
    if (cids.length) {
      const id = randomUUID();
      message.details = { ameshPresentation: id };
      wholePending.push({ id, cids, customType, content, generation });
    }
    return message;
  }

  function ReportWhole(entries) {
    const waiting = [];
    const cids = [];
    const restored = [];
    for (const item of wholePending) {
      if (item.generation !== undefined && item.generation !== treeGeneration) {
        continue;
      }
      if (entries.some((entry) => entry?.type === "custom_message" && entry.customType === item.customType &&
          entry.details?.ameshPresentation === item.id && entry.content === item.content)) {
        (item.generation === undefined ? cids : restored).push(...item.cids);
      } else {
        waiting.push(item);
      }
    }
    wholePending = waiting;
    ReportShown(cids);
    ReportShown(restored, treeGeneration);
  }

  function SettleUnverified(batch, ctx) {
    /* pi's own queue may still hold the text an abort left there; it delivers in the next
    run, so a reinjection now would enter the session twice */
    const queueHeld = ctx?.hasPendingMessages?.() === true;
    for (const item of batch) {
      if (!item.id) {
        continue;
      }
      if (queueHeld) {
        awaitingQueue.push(item);
        continue;
      }
      const held = accepted.get(item.id);
      const attempts = held?.entry?.attempts ?? 0;
      if (attempts >= REINJECT_MAX) {
        if (held && !held.warned) {
          held.warned = true;
          console.error(`[amesh] ${item.id} was never confirmed in the session after ${REINJECT_MAX} reinjections; left unconfirmed`);
        }
        continue;
      }
      if (held) {
        held.entry.attempts = attempts + 1;
      }
      pending.push(item);
    }
    Rewrite();
  }

  const hubAgent = new http.Agent({ keepAlive: true });

  function PostHub(path, body, timeout) {
    const { bind, host, port } = BindParts();
    const headers = { "Content-Type": "application/json" };
    const token = process.env.AMESH_TOKEN;
    if (token) headers.Authorization = `Bearer ${token}`;
    return new Promise((resolve, reject) => {
      const family = net.isIP(host);
      const address = family === 6 ? `[${host}]` : host;
      if (!family || process.env.AMESH_BIND === "" || !bind.startsWith(`${address}:`) ||
          !/:\d+$/.test(bind) || port > 65535) {
        throw new Error(`invalid AMESH_BIND: ${bind}`);
      }
      /* until the connection opens nothing has been sent, whatever the error is */
      let connected = false;
      const failed = (error) => {
        const reason = connected
          ? "amesh hub response incomplete; outcome unknown"
          : "amesh daemon unreachable";
        reject(new Error(`${reason} at ${bind}: ${error.message}`));
      };
      const req = http.request({
        host, port, path, method: "POST", headers, agent: hubAgent, signal: AbortSignal.timeout(timeout),
      }, (res) => {
        let text = "";
        let bytes = 0;
        res.setEncoding("utf8");
        res.on("data", (chunk) => {
          bytes += Buffer.byteLength(chunk);
          if (bytes > 1024 * 1024) res.destroy(new Error("hub response exceeds 1 MiB"));
          else text += chunk;
        });
        res.on("error", failed);
        res.on("end", () => {
          if (res.statusCode >= 400) {
            reject(new Error(text.trim() || `HTTP ${res.statusCode}`));
            return;
          }
          try {
            resolve(JSON.parse(text));
          } catch (error) {
            failed(error);
          }
        });
      });
      req.on("error", failed);
      req.on("socket", (socket) => {
        connected = !socket.connecting;
        if (connected) return;
        const timer = setTimeout(() => req.destroy(new Error("connection timed out")), 2000);
        socket.once("connect", () => {
          connected = true;
          clearTimeout(timer);
        });
        req.once("close", () => clearTimeout(timer));
      });
      req.end(JSON.stringify(body));
    });
  }

  function Cli(args) {
    return new Promise((resolve, reject) => {
      execFile(executable, args, { timeout: 15000 }, (error, stdout, stderr) => {
        if (error) {
          reject(ExecError(error, stdout, stderr, 15000));
          return;
        }
        resolve(String(stdout).trim());
      });
    });
  }

  function Mcp(name, params) {
    return new Promise((resolve, reject) => {
      const args = ["mcp"];
      if (selfId) args.push("--peer-id", selfId);
      const timeout = name === "wait" ? 65000 : 15000;
      const child = execFile(executable, args, { timeout }, (error, stdout, stderr) => {
        if (error) {
          reject(ExecError(error, stdout, stderr, timeout));
          return;
        }
        try {
          const reply = JSON.parse(String(stdout).trim().split("\n").pop());
          if (reply.error) {
            reject(new Error(reply.error.message || JSON.stringify(reply.error)));
            return;
          }
          if (reply.result?.isError) {
            reject(new Error(reply.result.content?.[0]?.text ?? "amesh tool failed"));
            return;
          }
          resolve(reply.result?.content?.[0]?.text ?? "");
        } catch (error) {
          reject(error);
        }
      });
      child.stdin.on("error", () => {});
      child.stdin.end(
        `${JSON.stringify({
          jsonrpc: "2.0",
          id: 1,
          method: "tools/call",
          params: { name: `amesh_${name}`, arguments: params || {} },
        })}\n`,
      );
    });
  }

  function FromPeer() {
    return selfId ? ["--from-peer", selfId] : [];
  }

  function UseSession(ctx) {
    const session = ctx.sessionManager.getSessionId();
    if (localSession !== session) {
      CancelIdle();
      localSession = session;
      treeGeneration++;
      inflight = false;
      inflightText = null;
      /* a batch sent to the previous session can no longer be read from this tree; keep it
      recoverable for the next settle instead of dropping it */
      if (inflightBatch) {
        awaitingQueue.push(...inflightBatch);
        inflightBatch = null;
      }
      reminded = false;
      pendingSeen = false;
      landedAsk = false;
      wholePending = [];
    }
    return session;
  }

  /* the cids of ask records still on their way: pending in the queue, in a steer batch, or
  in the verify queue — the hook will not list these again while they are being handed over */
  function Carried() {
    const items = [...pending, ...(inflightBatch || []), ...awaitingQueue];
    return items.filter((item) => Mine(item) && item.type === "ask" && item.cid).map((item) => item.cid);
  }

  async function Invoke(event, ctx, extra = {}) {
    const session = UseSession(ctx);
    if (event === "work") {
      if (!session) return {};
      return PostHub("/activity", {
        session_id: session, state: "work", source: "pi-work", ends_wait: false,
      }, 1000);
    }
    Verify(ctx);
    await WaitShown();
    if (dead || session !== localSession) {
      return { session_id: session };
    }
    return InvokeHook(event, ctx, session, extra);
  }

  function InvokeHook(event, ctx, session, extra) {
    const carried = Carried();
    const payload = JSON.stringify({
      session_id: session,
      cwd: ctx.cwd,
      model: ctx.model?.id,
      ...(carried.length ? { carried } : {}),
      ...extra,
    });
    return new Promise((resolve, reject) => {
      const args = ["hook", event, "--backend=pi"];
      if (peerId) args.push("--peer-id", peerId);
      const child = execFile(executable, args, { timeout: 12000 }, (error, stdout) => {
        if (error) { reject(error); return; }
        try { resolve({ ...JSON.parse(stdout), session_id: session }); } catch (error) { reject(error); }
      });
      child.stdin.on("error", () => {});
      child.stdin.end(payload);
    });
  }

  function Drop() {
    dead = true;
    hubAgent.destroy();
    clearTimeout(idleCheck);
    clearTimeout(verifyTimer);
    inflight = false;
    inflightText = null;
    inflightBatch = null;
    awaitingQueue = [];
    reminded = false;
    pendingSeen = false;
    landedAsk = false;
    wholePending = [];
    warned = false;
    pending.length = 0;
    CloseSocket();
    clearTimeout(ownerRetry);
    return Promise.all([Release(owner), Release(nextOwner)]);
  }

  function Take(items) {
    const batch = [];
    let size = 0;
    const limit = 256 * 1024;
    while (items.length) {
      const next = items[0];
      const n = Buffer.byteLength(next.text, "utf8");
      if (batch.length && size + n > limit) {
        break;
      }
      batch.push(items.shift());
      size += n;
    }
    return batch;
  }

  function Mine(item) {
    return item.session == null || (item.session !== "" && item.session === localSession);
  }

  function Flush() {
    if (dead || !intro || inflight || pending.length === 0 || inboundSessionId === "" || !EnsureLog()) {
      return;
    }
    const ready = pending.filter(Mine);
    if (ready.length === 0) {
      return;
    }
    if (pending.length <= 200) {
      warned = false;
    }
    const directed = ready.filter((item) => item.type !== "broadcast");
    Start(Take(directed.length ? directed : ready));
  }

  function Start(batch) {
    if (batch.length === 0) {
      return;
    }
    inflight = true;
    inflightText = batch.map((item) => item.text).join("\n\n");
    try {
      pi.sendUserMessage(inflightText, { deliverAs: "steer" });
    } catch (error) {
      inflight = false;
      inflightText = null;
      console.error(`[amesh] ${error.message}`);
      return;
    }
    for (const item of batch) {
      const at = pending.indexOf(item);
      if (at !== -1) {
        pending.splice(at, 1);
      }
    }
    /* a session tree we can read turns the send into a two-step handoff: the marker lands in
    an appended entry before the record is done. without a readable tree the old contract
    stands, and the send itself retires the record */
    const readable = !!lastCtx?.sessionManager && typeof lastCtx.sessionManager.getEntries === "function";
    const verifiable = batch.filter((item) => item.id && readable);
    const immediate = batch.filter((item) => !item.id || !readable);
    if (immediate.length) {
      Complete(immediate);
    }
    if (inflightBatch) {
      awaitingQueue.push(...inflightBatch);
    }
    inflightBatch = verifiable.length ? verifiable : null;
    ScheduleVerify(25);
  }

  function Rows(map) {
    return [...map].map(([id, held]) =>
      held.done || !held.entry ? { t: "d", id, at: held.at } : { t: "a", at: held.at, ...held.entry },
    );
  }

  /* a done row that lost its accept row in an earlier rewrite is a tombstone: its id was
  handed to pi, so a replay of it must be acknowledged and not injected */
  function Resolve(rows) {
    const map = new Map();
    for (const row of rows) {
      if (row.t === "a") {
        const held = map.get(row.id);
        if (held?.done) {
          continue;
        }
        const { t, at: stamp, ...entry } = row;
        const at = Number(stamp) || 0;
        if (held) {
          held.entry = entry;
          held.at = at;
        } else {
          map.set(row.id, { entry, done: false, at });
        }
      } else if (row.t === "s") {
        const held = map.get(row.id);
        if (held?.entry) {
          held.entry.session = row.session;
          held.at = Number(row.at) || held.at;
        }
      } else if (row.t === "d") {
        const held = map.get(row.id);
        const at = Number(row.at) || 0;
        if (held) {
          held.done = true;
          held.at = Math.max(held.at, at);
        } else {
          map.set(row.id, { entry: null, done: true, at });
        }
      }
    }
    return map;
  }

  function Bound(map) {
    const finished = [...map.keys()].filter((id) => map.get(id).done);
    for (const id of finished.slice(0, Math.max(0, finished.length - doneKeep))) {
      map.delete(id);
    }
  }

  function Snapshot(file, map) {
    const staged = `${file}.tmp`;
    WriteLog(staged, Rows(map), true);
    renameSync(staged, file);
    SyncDir(dirname(file));
  }

  function Rewrite() {
    if (!EnsureLog()) {
      return false;
    }
    try {
      Bound(accepted);
      Snapshot(logFile, accepted);
      return true;
    } catch (error) {
      console.error(`[amesh] ${error.message}`);
      return false;
    }
  }

  function Report(entry, reason) {
    if (entry.type !== "ask" || !entry.cid) {
      return;
    }
    const args = ["peer", "ack", entry.cid, `--message=${reason}`, "--failed", "true", ...FromPeer()];
    Cli(args).catch((error) => console.error(`[amesh] ${error.message}`));
  }

  function Expire(now) {
    const expired = [];
    for (const held of accepted.values()) {
      if (held.done || held.at >= now - heldSeconds) {
        continue;
      }
      if (held.entry) {
        expired.push(held.entry);
      }
      held.done = true;
      held.entry = null;
      held.at = now;
    }
    if (expired.length === 0) {
      return;
    }
    for (let i = pending.length - 1; i >= 0; i--) {
      const held = pending[i].id ? accepted.get(pending[i].id) : null;
      if (held?.done) {
        pending.splice(i, 1);
      }
    }
    for (const entry of expired) {
      Report(entry, "the recipient session was not active on this pi; the message was not delivered");
    }
    console.error(`[amesh] dropped ${expired.length} held message(s) older than 24h`);
    Rewrite();
  }

  function Trim() {
    const finished = [...accepted.values()].filter((held) => held.done).length;
    let size = 0;
    try {
      size = statSync(logFile).size;
    } catch {
      size = 0;
    }
    if (finished > doneKeep || logStale || size > logLimit) {
      logStale = !Rewrite();
    }
  }

  function Complete(batch) {
    if (!EnsureLog()) {
      return;
    }
    const now = Math.floor(Date.now() / 1000);
    const rows = [];
    for (const item of batch) {
      if (!item.id) {
        continue;
      }
      const held = accepted.get(item.id);
      if (held) {
        held.done = true;
        held.at = now;
      }
      rows.push({ t: "d", id: item.id, at: now });
    }
    if (rows.length === 0) {
      return;
    }
    try {
      WriteLog(logFile, rows);
    } catch (error) {
      console.error(`[amesh] ${error.message}`);
      logStale = true;
    }
    Trim();
  }

  function Accept(entry, replay = false) {
    if (!EnsureLog()) {
      return false;
    }
    if (entry.id && accepted.has(entry.id)) {
      return true;
    }
    const now = Math.floor(Date.now() / 1000);
    /* the hub replays a record only to the session it was owed to; once this journal has lost
    the id, swept, pruned or left under an older name, its marker anywhere in that session's
    file is what shows pi already took it */
    const entries = replay ? lastCtx?.sessionManager?.getEntries?.() : null;
    if (entry.id && Array.isArray(entries) && MarkerIn(entries, entry.id, Infinity)) {
      accepted.set(entry.id, { entry: null, done: true, at: now });
      Complete([entry]);
      return true;
    }
    if (entry.id) {
      try {
        WriteLog(logFile, [{ t: "a", at: now, ...entry }]);
      } catch (error) {
        console.error(`[amesh] ${error.message}`);
        return false;
      }
      accepted.set(entry.id, { entry, done: false, at: now });
    }
    pending.push(entry);
    if (pending.length > 200) {
      if (!warned) {
        console.error("[amesh] inbound queue depth " + pending.length);
        warned = true;
      }
    } else {
      warned = false;
    }
    Expire(now);
    return true;
  }

  function Adopt(map) {
    for (const [id, held] of map) {
      accepted.set(id, held);
      if (!held.done && held.entry) {
        pending.push(held.entry);
      }
    }
    Expire(Math.floor(Date.now() / 1000));
    Trim();
  }

  function Migrate(held) {
    try {
      held.data ||= Resolve(ReadLog(held.file));
      for (const [id, item] of accepted) {
        if (!item.done && !held.data.has(id)) {
          held.data.set(id, item);
        }
      }
      Bound(held.data);
      Snapshot(held.file, held.data);
      const rest = new Map([...accepted].filter(([, item]) => item.done));
      Snapshot(logFile, rest);
    } catch (error) {
      console.error(`[amesh] ${error.message}`);
      clearTimeout(ownerRetry);
      ownerRetry = setTimeout(() => {
        if (EnsureLog()) {
          void SessionStart({}, lastCtx);
        }
      }, Backoff());
      ownerRetry.unref?.();
      return false;
    }
    void Release(owner);
    owner = held;
    nextOwner = null;
    logFile = held.file;
    accepted.clear();
    pending.length = 0;
    Adopt(held.data);
    return true;
  }

  /* the hub pruned the row this session was registered under, so the name has to be put
  back before the next connect can carry anything again */
  function Register() {
    if (registering || dead || !lastCtx) {
      return;
    }
    registering = true;
    Invoke("session", lastCtx)
      .then(
        (result) => {
          selfId = result.peer_id || selfId;
          EnsureLog();
          EnqueueInbox(result);
          const resume = () => {
            clearTimeout(retry);
            retry = null;
            Connect(selfId);
          };
          if (socket && socket.readyState < 2) {
            socket.addEventListener("close", resume);
          } else {
            resume();
          }
        },
        (error) => console.error(`[amesh] ${error.message}`),
      )
      .finally(() => {
        registering = false;
      });
  }

  function EnsureLog() {
    if (dead) {
      return false;
    }
    const name = LogFile(selfId, logDirectory);
    try {
      if (!owner) {
        owner = Acquire(recoveryFile || name);
      }
      if (!owner.ready) {
        return false;
      }
      if (!logLoaded) {
        const records = Resolve(ReadLog(owner.file));
        logLoaded = true;
        recoveryFile = null;
        logFile = owner.file;
        accepted.clear();
        pending.length = 0;
        Adopt(records);
      }
      if (name === owner.file) {
        return true;
      }
      CloseSocket();
      if (nextOwner && nextOwner.file !== name) {
        void Release(nextOwner);
        nextOwner = null;
      }
      nextOwner ||= Acquire(name);
      return nextOwner.ready && Migrate(nextOwner);
    } catch (error) {
      console.error(`[amesh] ${error.message}`);
      clearTimeout(ownerRetry);
      ownerRetry = setTimeout(() => {
        if (EnsureLog() && lastCtx) {
          void SessionStart({}, lastCtx);
        }
      }, Backoff());
      ownerRetry.unref?.();
      return false;
    }
  }

  function Claim(ids, session) {
    if (ids.length === 0 || !EnsureLog()) {
      return [];
    }
    const now = Math.floor(Date.now() / 1000);
    const rows = [];
    for (const id of ids) {
      const held = accepted.get(id);
      if (!held) {
        continue;
      }
      held.at = now;
      rows.push({ t: "s", id, at: now, session });
    }
    if (rows.length === 0) {
      return [];
    }
    try {
      WriteLog(logFile, rows);
    } catch (error) {
      console.error(`[amesh] ${error.message}`);
      logStale = true;
      return [];
    }
    return rows.map((row) => row.id);
  }

  function Receive(body, session = inboundSessionId) {
    if (["connected", "replaced", "bound"].includes(body?.type)) {
      const next = typeof body.session_id === "string" ? body.session_id : undefined;
      inboundSessionId = next;
      if (body.type === "connected") {
        connectTries = 0;
      }
      if (next) {
        const moved = [];
        for (const item of pending) {
          if (!item.session && item.id) {
            moved.push(item.id);
          }
        }
        const claimed = moved.length === 0 ? null : new Set(Claim(moved, next));
        for (const item of pending) {
          if (item.session) {
            continue;
          }
          if (!item.id || (claimed && claimed.has(item.id))) {
            item.session = next;
          }
        }
      }
      Flush();
      /* the hub drops activity with the socket and forgets it on restart, so every connect
      reports it again: work while pi runs, idle once the idle check finds pi idle */
      const use = lastCtx;
      if (body.type === "connected" && use) {
        CancelIdle();
        if (use.isIdle?.() === false) {
          settling = settling.then(() => Invoke("work", use)).then(
            () => {},
            (error) => console.error(`[amesh] ${error.message}`),
          );
        }
        CheckIdle(use, 30);
      }
      return false;
    }
    if (!body || !["ask", "notify", "broadcast", "ack"].includes(body.type)) {
      return false;
    }
    const text = body.text || body.message || "";
    /* only a frame the hub marked as a first copy skips the session check: an HTTP drain
    carries no mark */
    return Accept({
      id: body.id,
      text: FormatPeer(body.from_peer || "unknown", body.type, text, body.correlation_id, body.id),
      type: body.type,
      session,
      cid: body.correlation_id,
    }, body.replay !== false);
  }

  function EnqueueInbox(result) {
    selfId = result.peer_id || selfId;
    const inbox = Array.isArray(result.inbox) ? result.inbox : [];
    for (const body of inbox) {
      httpInbox.push({ body, session: result.session_id });
    }
    /* the queue drains in order, so once the batch's last record is accepted all of it is on
    disk and the hub may let it go; a lease never settled runs out and the hub hands the batch
    out again, which the accept log answers without a second injection */
    if (inbox.length && result.lease) {
      httpInbox.at(-1).settle = ["peer", "settle", result.lease, "--peer-id", selfId];
    }
    if (!EnsureLog()) {
      return;
    }
    while (httpInbox.length) {
      const item = httpInbox[0];
      if (!Receive(item.body, item.session)) {
        RetryDelivery();
        return;
      }
      httpInbox.shift();
      if (item.settle) {
        Cli(item.settle).catch((error) => console.error(`[amesh] ${error.message}`));
      }
    }
  }

  function FormatPeer(from, type, text, correlationId, recordId) {
    const corr = correlationId ? ` correlation-id="${EscapeAttr(correlationId)}"` : "";
    const mark = recordId ? ` record-id="${EscapeAttr(recordId)}"` : "";
    return `<peer-message from="@${EscapeAttr(from)}" to="@${EscapeAttr(selfId || "")}" type="${EscapeAttr(type)}"${corr}${mark}>\n${EscapeBody(text)}\n</peer-message>`;
  }

  function RegisterTools() {
    if (typeof pi.registerTool !== "function") {
      return;
    }
    const definitions = new Map(catalog.map((entry) => [entry.name, entry]));
    const tool = (name, run = (params) => Mcp(name, params)) => {
      const fullName = `amesh_${name}`;
      const { description, inputSchema } = definitions.get(fullName);
      const properties = { ...inputSchema.properties };
      delete properties.from_peer;
      if (name === "whoami") delete properties.peer_id;
      if (name === "ask" || name === "notify_peer") delete properties.to_peer;
      const required = (inputSchema.required ?? []).filter((key) => Object.hasOwn(properties, key));
      if ((name === "ask" || name === "notify_peer") && !required.includes("peer_name")) {
        required.unshift("peer_name");
      }
      pi.registerTool({
        name: fullName,
        label: `amesh: ${name}`,
        description,
        parameters: { ...inputSchema, properties, required },
        async execute(_id, params) {
          return { content: [{ type: "text", text: await run(params) }] };
        },
      });
    };
    tool(
      "whoami",
      () => Cli(selfId ? ["peer", "whoami", "--peer-id", selfId] : ["peer", "whoami"]),
    );
    tool(
      "ask",
      (params) => {
        const args = ["peer", "ask", ...FromPeer()];
        if (params.cross_circle) args.push("--cross-circle", "true");
        if (params.watch !== undefined) args.push("--watch", String(params.watch));
        if (params.deadline_seconds !== undefined) {
          args.push("--deadline-seconds", String(params.deadline_seconds));
        }
        return Cli([...args, "--", params.peer_name, params.query]);
      },
    );
    tool(
      "ack",
      (params) => {
        const keys = ["correlation_id", "message", "failed"];
        const unknown = Object.keys(params).find((key) => !keys.includes(key));
        if (unknown !== undefined) {
          throw new Error(`unknown argument "${unknown}"; expected one of ${keys.join(", ")}`);
        }
        const args = ["peer", "ack", params.correlation_id];
        if (params.message !== undefined) args.push(`--message=${params.message}`);
        if (params.failed) args.push("--failed", "true");
        args.push(...FromPeer());
        return Cli(args);
      },
    );
    tool(
      "notify_peer",
      async (params) => JSON.stringify(await PostHub("/notify", {
        from_peer: selfId || process.env.AMESH_PEER_ID || "amesh-cli",
        to_peer: params.peer_name,
        message: params.message,
        cross_circle: !!params.cross_circle,
      }, 5000)),
    );
    for (const name of [
      "job_create",
      "job_list",
      "job_status",
      "job_update",
      "job_cancel",
      "job_delete",
      "schedule_create",
      "schedule_list",
      "schedule_delete",
      "ask_many",
      "wait",
      "list_peers",
      "events",
      "broadcast",
    ]) {
      tool(name);
    }
    tool(
      "knowledge_publish",
      (params) => {
        /* inline values keep a title or a body that starts with "--" out of the flag parser */
        const args = [
          "knowledge", "publish",
          `--title=${params.title}`,
          `--body=${params.body}`,
          `--applies-to=${params.applies_to}`,
          `--evidence=${params.evidence}`,
        ];
        if (params.ttl_seconds !== undefined) args.push(`--ttl-seconds=${params.ttl_seconds}`);
        if (params.replaces !== undefined) args.push(`--replaces=${params.replaces}`);
        args.push(...FromPeer());
        return Cli(args);
      },
    );
    tool(
      "knowledge_search",
      (params) => {
        /* the query goes after "--" so a term that looks like a flag still reaches the hub */
        const args = ["knowledge", "search"];
        if (params.limit !== undefined) args.push("--limit", String(params.limit));
        args.push(...FromPeer(), "--", params.query);
        return Cli(args);
      },
    );
    tool(
      "knowledge_get",
      (params) => Cli(["knowledge", "get", params.id, ...FromPeer()]),
    );
    tool(
      "knowledge_revoke",
      (params) => Cli(["knowledge", "revoke", params.id, `--reason=${params.reason}`, ...FromPeer()]),
    );
    tool(
      "knowledge_delete",
      (params) => Cli(["knowledge", "delete", params.id, ...FromPeer()]),
    );
    tool("watch");
    tool("job_history");
  }

  let retry;
  let beat;
  let connectLogged = false;
  let connectTries = 0;
  let sureTries = 0;
  let registering = false;
  let identityLogged = false;
  function Backoff() {
    const base = Number(process.env.AMESH_CONNECT_BACKOFF_MS) || 1000;
    const cap = Number(process.env.AMESH_CONNECT_BACKOFF_MAX_MS) || 30000;
    const nominal = Math.min(cap, base * 2 ** Math.min(connectTries, 16));
    connectTries += 1;
    return Math.round(nominal * (0.5 + Math.random() * 0.5));
  }
  function Connect(id) {
    wantsSocket = true;
    id = selfId || id;
    if (!EnsureLog()) {
      return;
    }
    if (dead || typeof WebSocket === "undefined" || process.env.AMESH_SKIP_WS) {
      return;
    }
    if (!id && !identityLogged) {
      identityLogged = true;
      console.error("[amesh] no peer id yet; retrying the socket with backoff");
    }
    if (socket && (socket.readyState === 0 || socket.readyState === 1)) {
      return;
    }
    clearTimeout(retry);
    void Ensure().then(() => {
    if (dead || !EnsureLog() || (socket && (socket.readyState === 0 || socket.readyState === 1))) {
      return;
    }
    id = selfId || id;
    const bind = process.env.AMESH_BIND || "127.0.0.1:8378";
    /* pi's global WebSocket is undici on an EnvHttpProxyAgent, which sends ws:// through
    http_proxy and ignores CIDR no_proxy entries; dial the hub directly, as the CLI does.
    undici reads no_proxy ?? NO_PROXY, while curl and pi-ai treat an empty no_proxy as unset
    and honour "*" only as the whole value, so both views keep what they had */
    if (process.env.http_proxy ?? process.env.HTTP_PROXY) {
      const key = process.env.no_proxy !== undefined ? "no_proxy" : "NO_PROXY";
      const current = process.env[key] || process.env.NO_PROXY || "";
      const entries = current.split(/[,\s]/);
      process.env[key] = entries.includes("*") || entries.includes(bind) ? current : [current, bind].filter(Boolean).join(",");
    }
    socket = new WebSocket(`ws://${bind}/ws`);
    const active = socket;
    socket.addEventListener("open", () => {
      connectLogged = false;
      sureTries = 0;
      const frame = { type: "connect", peer_id: id, recv: true, mark_replay: true, build };
      if (process.env.AMESH_TOKEN) {
        frame.auth_token = process.env.AMESH_TOKEN;
      }
      socket.send(JSON.stringify(frame));
    });
    socket.addEventListener("message", (event) => {
      if (dead || socket !== active) {
        return;
      }
      try {
        let body;
        try {
          body = JSON.parse(event.data);
        } catch {
          return;
        }
        if (typeof body?.error === "string") {
          Register();
          return;
        }
        /* a record whose recv was lost with the socket comes back on the next connect: the
        accept log holds its id, so it is acknowledged again and injected once */
        if (!Receive(body)) {
          if (["ask", "notify", "broadcast", "ack"].includes(body?.type)) {
            RetryDelivery();
          }
          return;
        }
        if (body.id && socket.readyState === 1) {
          socket.send(JSON.stringify({ type: "recv", id: body.id }));
        }
        Flush();
      } catch (error) {
        console.error(`[amesh] ${error.message}`);
      }
    });
    socket.addEventListener("close", () => {
      if (socket !== active) {
        return;
      }
      socket = null;
      clearInterval(beat);
      if (dead) {
        return;
      }
      retry = setTimeout(() => Connect(id), Backoff());
      retry.unref?.();
    });
    clearInterval(beat);
    beat = setInterval(() => {
      if (socket?.readyState === 1) {
        socket.send(JSON.stringify({ type: "ping" }));
        Repeat().catch(() => {});
      }
    }, 10000);
    beat.unref?.();
    }).catch((error) => {
      if (!connectLogged) {
        console.error(`[amesh] ${error.message}`);
        connectLogged = true;
      }
      if (dead) {
        return;
      }
      if (sureTries >= 5) {
        console.error("[amesh] connect gave up after 5 retries; /reload to retry");
        return;
      }
      sureTries += 1;
      retry = setTimeout(() => Connect(id), Backoff());
      retry.unref?.();
    });
  }

  RegisterTools();

  /* the idle report of a settled agent must land before the next prompt reports work */
  let settling = Promise.resolve();
  let lastCtx = null;
  let idleCheck = null;
  const CancelIdle = () => {
    clearTimeout(idleCheck);
    idleCheck = null;
  };
  /* pi clears its run flag just before agent_settled and may start a queued prompt right
  after it, so the idle report waits a second, re-reads pi's own state, and is dropped as
  soon as a run starts. While pi stays busy (compacting, say) it looks again each second,
  then every ten seconds, until pi is idle or a run starts */
  const CheckIdle = (ctx, tries) => {
    idleCheck = setTimeout(() => {
      idleCheck = null;
      if (dead || ctx.sessionManager.getSessionId() !== localSession) {
        return;
      }
      const idle = typeof ctx.isIdle === "function" ? ctx.isIdle() && !ctx.hasPendingMessages?.() : true;
      if (!idle) {
        CheckIdle(ctx, tries - 1);
        return;
      }
      settling = Invoke("idle", ctx).then(
        () => {},
        (error) => console.error(`[amesh] ${error.message}`),
      );
    }, tries > 0 ? 1000 : 10000);
  };

  /* a slow hub can lose a report or apply it late, so every beat says pi's state again; an idle
  check under way speaks for itself */
  async function Repeat() {
    const idle = lastCtx.isIdle() && !lastCtx.hasPendingMessages?.();
    if (idle && idleCheck) {
      return;
    }
    await PostHub("/activity", {
      session_id: localSession, state: idle ? "idle" : "work", source: "pi-check", check: true,
    }, 1000);
  }

  async function SessionStart(_event, ctx) {
    UseSession(ctx);
    lastCtx = ctx;
    if (selfId) {
      EnsureLog();
      await (nextOwner || owner)?.started;
      if (!EnsureLog()) {
        resumeSession = true;
        return;
      }
    }
    try {
      await Ensure();
    } catch (error) {
      console.error(`[amesh] ${error.message}`);
    }
    if (dead) {
      return;
    }
    try {
      const result = await Invoke("session", ctx);
      selfId = result.peer_id || selfId;
      EnqueueInbox(result);
      await (nextOwner || owner)?.started;
      if (!EnsureLog()) {
        resumeSession = true;
        return;
      }
      Connect(result.peer_id);
      if (!intro) {
        const boundary = /\n(?:Pending asks|Inbox):/;
        /* the roster block is a marker line plus TSV rows; peers coming and going must not
        re-send the rules, while any change to the rules themselves still does */
        const roster = /\nPeers in your circle[^\n]*(?:\n[^\t\n]+\t[^\t\n]+)*(?:\n\.\.\. \d+ more[^\n]*)?/g;
        const rules = (text) => text.replace(roster, "");
        const line = String(result.context || "").split(boundary)[0];
        const previous = (ctx.sessionManager.buildContextEntries?.() ?? []).findLast(
          (entry) => entry.type === "custom_message" && entry.customType === "amesh",
        );
        const previousLine = typeof previous?.content === "string" ? previous.content.split(boundary)[0] : undefined;
        if (previousLine === undefined || rules(previousLine) !== rules(line)) {
          pi.sendMessage({ customType: "amesh", content: line, display: true });
        }
        intro = true;
      }
    } catch (error) {
      console.error(`[amesh] ${error.message}`);
      if (!dead) {
        Connect(selfId);
      }
    }
    Flush();
  }
  /* the session compacted away what the model had: the hook is asked for a fresh view, the
  primer goes back if it was lost, and open asks whose text the model no longer holds come
  back as a custom message that is verified before the hub is told they are shown */
  async function SessionCompact(event, ctx) {
    if (dead) {
      return;
    }
    const session = UseSession(ctx);
    lastCtx = ctx;
    try {
      const result = await Invoke("session", ctx, { source: "compact" });
      if (dead || localSession !== session) {
        return;
      }
      selfId = result.peer_id || selfId;
      EnqueueInbox(result);
      Connect(result.peer_id);
      /* the primer is a custom message; buildContextEntries reflects what compaction kept,
      while getEntries would find the old primer from before */
      const current = ctx.sessionManager?.buildContextEntries?.() ?? [];
      const previous = current.findLast(
        (entry) => entry?.type === "custom_message" && entry.customType === "amesh",
      );
      const primerHeld = typeof previous?.content === "string" && previous.content.includes("amesh:");
      /* manual compact appends without starting a run; overflow and threshold compactions
      within a running chain steer the restored context into its next model call. */
      const continuing = event.willRetry || (event.reason === "threshold" && ctx.isIdle?.() === false);
      const options = continuing ? { deliverAs: "steer" } : { triggerTurn: false };
      const context = String(result.context || "").split(/\nInbox:/)[0];
      const pendingAt = context.indexOf("\nPending asks:");
      const primer = pendingAt < 0 ? context : context.substring(0, pendingAt);
      const whole = Array.isArray(result.whole) ? result.whole : [];
      const restore = whole.length && pendingAt >= 0 ? context.substring(pendingAt + 1) : "";
      /* pi normally drains one steer at a time: placing the primer ahead of the restored
      asks would make the retry sample before it saw the asks. Keep them in one native
      message when continuing, without overtaking anything already in pi's queue. */
      if (continuing && !primerHeld && primer.trim() && restore) {
        pi.sendMessage(WholeMessage("amesh", context, whole), options);
      } else {
        if (!primerHeld && primer.trim()) {
          pi.sendMessage({ customType: "amesh", content: primer, display: true }, options);
        }
        if (restore) {
          pi.sendMessage(WholeMessage("amesh-restore", restore, whole), options);
        }
      }
      Verify(ctx);
      await WaitShown();
    } catch (error) {
      console.error(`[amesh] ${error.message}`);
      if (!dead) {
        Connect(selfId);
      }
    }
    Flush();
  }
  function TreeProjection(ctx) {
    try {
      const entries = ctx.sessionManager?.buildContextEntries?.();
      return Array.isArray(entries) ? entries : null;
    } catch {
      return null;
    }
  }

  function WholeInBranch(entries, ask) {
    const wrapped = FormatPeer(ask.from_peer, "ask", ask.text, ask.correlation_id);
    return entries.some((entry) => {
      if (entry?.type === "message" && entry.message?.role === "user") {
        // The body is escaped, so a closing wrapper marks one complete native delivery
        // even when several records share the same user message.
        return EntryText(entry).split(/(?<=<\/peer-message>)\n\n/).some((part) =>
          part.replace(/^(<peer-message [^>]*?) record-id="[^"]*">/, "$1>") === wrapped);
      }
      if (entry?.type !== "custom_message" ||
          !["amesh", "amesh-reminder", "amesh-restore"].includes(entry.customType) ||
          typeof entry.content !== "string") {
        return false;
      }
      const match = /^Pending asks:\s*(\[[\s\S]*?\n\])/m.exec(entry.content);
      if (!match) return false;
      try {
        const rows = JSON.parse(match[1]);
        return Array.isArray(rows) && rows.some((row) =>
          row?.correlation_id === ask.correlation_id && row.from_peer === ask.from_peer &&
          row.text === ask.text);
      } catch {
        return false;
      }
    });
  }

  async function SessionTree(_event, ctx) {
    const generation = ++treeGeneration;
    const session = localSession;
    const manager = ctx.sessionManager;
    const valid = () => !dead && selfId && session === localSession &&
      manager?.getSessionId() === session && generation === treeGeneration;
    if (!valid() || typeof manager.getLeafId !== "function") return;
    const leaf = manager.getLeafId();
    const current = () => {
      if (!valid()) return null;
      const entries = TreeProjection(ctx);
      // An append may advance the leaf within this branch during the read.
      return entries && (manager.getLeafId() === leaf || leaf === null ||
        entries.some((entry) => entry?.id === leaf)) ? entries : null;
    };
    if (!current()) return;
    try {
      await WaitShown();
      if (!current()) return;
      const read = (cids) => InvokeHook("session", ctx, session, {
        source: "tree", peer_id: selfId, restore_cids: cids,
      });
      const view = await read([]);
      let entries = current();
      if (!entries || !Array.isArray(view.candidates)) return;
      const missing = view.candidates.filter((ask) => !WholeInBranch(entries, ask))
        .map((ask) => ask.correlation_id);
      const result = missing.length ? await read(missing) : view;
      entries = current();
      if (!entries) return;
      // Re-evaluate against the new response; transport delivery while the look was
      // outstanding can have made a previously absent item visible.
      const byCid = new Map((result.candidates || []).map((ask) => [ask.correlation_id, ask]));
      const needed = new Set((result.whole || []).filter((cid) =>
        byCid.has(cid) && !WholeInBranch(entries, byCid.get(cid))));
      const rows = (result.pending || []).filter((row) => needed.has(row.correlation_id));
      const whole = rows.map((row) => row.correlation_id);
      const primerHeld = entries.some((entry) => entry?.type === "custom_message" &&
        entry.customType === "amesh" && typeof entry.content === "string" && entry.content.includes("amesh:"));
      const primer = !primerHeld ? String(result.primer || "") : "";
      const restored = whole.length ? `Pending asks:\n${JSON.stringify(rows, null, 2)}` : "";
      const content = [primer, restored].filter(Boolean).join("\n");
      if (content) {
        pi.sendMessage(WholeMessage(primer ? "amesh" : "amesh-restore", content, whole, generation),
          { triggerTurn: false });
        if (valid()) {
          const landed = TreeProjection(ctx);
          if (landed) ReportWhole(landed);
          await WaitShown();
        }
      }
    } catch (error) {
      console.error(`[amesh] tree restoration: ${error.message}`);
    }
  }

  pi.on("session_tree", SessionTree);

  pi.on("session_compact", SessionCompact);

  pi.on("session_start", SessionStart);

  pi.on("before_agent_start", async (_event, ctx) => {
    lastCtx = ctx;
    /* a continuation re-emits agent_start but not before_agent_start, so this is the only
    place a new chain starts: remind at most once per chain */
    reminded = false;
    pendingSeen = false;
    landedAsk = false;
    CancelIdle();
    await settling;
    /* the session can shut down while an idle report is still landing */
    if (dead) {
      return;
    }
    try {
      EnqueueInbox(await Invoke("prompt", ctx));
    } catch (error) {
      console.error(`[amesh] ${error.message}`);
    }
  });

  /* a continuation (a queued prompt or a settle reminder) re-emits agent_start but never
  before_agent_start, so agent_start must not reset the reminder gate */
  pi.on("agent_start", async (_event, ctx) => {
    CancelIdle();
    const use = ctx ?? lastCtx;
    if (!use || dead) {
      return;
    }
    await settling;
    if (dead) {
      return;
    }
    try {
      await Invoke("work", use);
    } catch (error) {
      console.error(`[amesh] ${error.message}`);
    }
  });

  /* the steer lands as a user message once pi consumes it; seeing that message lets the
  next batch out inside the same run. A text rewrite by another extension's input handler
  keeps it from matching, and the batch then waits for agent_settled, as it does today */
  pi.on("message_start", (event) => {
    ScheduleVerify(25);
    if (inflightText === null) {
      return;
    }
    const message = event.message;
    if (!message || message.role !== "user") {
      return;
    }
    const text =
      typeof message.content === "string"
        ? message.content
        : (message.content || [])
            .filter((part) => part.type === "text")
            .map((part) => part.text)
            .join("");
    if (text !== inflightText) {
      return;
    }
    inflight = false;
    inflightText = null;
    Flush();
  });

  pi.on("agent_end", async (_event, ctx) => {
    try {
      const result = await Invoke("stop", ctx);
      EnqueueInbox(result);
      pendingSeen = Array.isArray(result.pending) && result.pending.length > 0;
    } catch (error) {
      pendingSeen = false;
      console.error(`[amesh] ${error.message}`);
    }
  });

  /* one reminder per chain: read the asks again so a late ack is not reported as pending,
  and keep whatever inbox the read took, or a message that arrived in between is lost */
  pi.on("agent_before_settle", async (event, ctx) => {
    if (reminded || dead || event.outcome !== "completed") {
      return;
    }
    Verify(ctx);
    if (!pendingSeen && !landedAsk) {
      return;
    }
    /* the re-read awaits a process: a session switch can land in between, and the reminder
    belongs to the session that asked for it */
    const session = localSession;
    let result;
    try {
      result = await Invoke("stop", ctx);
    } catch (error) {
      console.error(`[amesh] ${error.message}`);
      return;
    }
    EnqueueInbox(result);
    const asks = Array.isArray(result.pending) ? result.pending : [];
    if (dead || session !== localSession || asks.length === 0) {
      return;
    }
    reminded = true;
    /* the whole cids the hook named are in this custom message: the hub is told they are
    shown once the entry lands in the session, not when this handler returns */
    const whole = Array.isArray(result.whole) ? result.whole : [];
    return {
      entries: [
        ...(event.entries ?? []),
        { type: "custom_message", ...WholeMessage("amesh-reminder", result.context ?? "", whole) },
      ],
      continue: true,
    };
  });

  /* the appended entry follows this event, so the check runs one tick later */
  pi.on("message_end", (_event, ctx) => {
    if (ctx) {
      lastCtx = ctx;
    }
    ScheduleVerify(25);
  });

  pi.on("agent_settled", (_event, ctx) => {
    if (ctx) {
      lastCtx = ctx;
    }
    Verify(ctx);
    const unresolved = [...(inflightBatch ?? []), ...awaitingQueue];
    inflightBatch = null;
    awaitingQueue = [];
    if (unresolved.length) {
      SettleUnverified(unresolved, ctx);
    }
    inflight = false;
    inflightText = null;
    landedAsk = false;
    Flush();
    const use = ctx ?? lastCtx;
    if (use && !dead) {
      CancelIdle();
      CheckIdle(use, 30);
    }
  });

  pi.on("session_shutdown", () => {
    return Drop();
  });
}
