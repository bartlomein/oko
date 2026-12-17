// Managed by oko setup: Oko answers a code question before the agent's first
// turn. `oko setup --client opencode --no-prefetch` removes this file.
//
// OpenCode has no prompt hook in its configuration; `chat.message` runs before
// the first model call and its added parts reach the model. Plugins cannot call
// OpenCode's own MCP connection, so this keeps one Oko process of its own and
// asks it the same way Claude Code's and Codex's hooks do: `search` with the
// prompt and a hidden `prefetch` argument. Oko decides; most prompts get nothing.
import { spawn } from "node:child_process";

const COMMAND = __OKO_COMMAND__;
const ENV = __OKO_ENV__;
// OpenCode has no hook timeout of its own: the prompt waits at most this long.
const PATIENCE_MS = 5000;

let server;
let lastRequest = 0;

function start() {
  if (server) return server;
  const child = spawn(COMMAND[0], COMMAND.slice(1), {
    env: { ...process.env, ...ENV },
    stdio: ["pipe", "pipe", "ignore"],
  });
  const waiting = new Map();
  let buffered = "";
  child.stdout.setEncoding("utf8");
  child.stdout.on("data", (chunk) => {
    buffered += chunk;
    for (let end = buffered.indexOf("\n"); end >= 0; end = buffered.indexOf("\n")) {
      const line = buffered.slice(0, end);
      buffered = buffered.slice(end + 1);
      let message;
      try {
        message = JSON.parse(line);
      } catch {
        continue;
      }
      const resolve = waiting.get(message.id);
      if (resolve) {
        waiting.delete(message.id);
        resolve(message);
      }
    }
  });
  const stop = () => {
    if (server && server.child === child) server = undefined;
    for (const resolve of waiting.values()) resolve(undefined);
    waiting.clear();
  };
  child.on("exit", stop);
  child.on("error", stop);
  child.stdin.on("error", stop);
  const write = (message) => child.stdin.write(JSON.stringify({ jsonrpc: "2.0", ...message }) + "\n");
  const request = (method, params) =>
    new Promise((resolve) => {
      const id = ++lastRequest;
      waiting.set(id, resolve);
      write({ id, method, params });
    });
  const ready = request("initialize", {
    protocolVersion: "2025-06-18",
    capabilities: {},
    clientInfo: { name: "oko-opencode-prefetch", version: "1" },
  }).then((reply) => {
    if (reply) write({ method: "notifications/initialized" });
    return reply;
  });
  server = { child, ready, request };
  return server;
}

// OpenCode's ascending part id: `prt_`, 12 hex digits of time, 14 base62 characters.
let lastTime = 0;
let counter = 0;
function partId() {
  const now = Date.now();
  if (now !== lastTime) {
    lastTime = now;
    counter = 0;
  }
  counter += 1;
  const time = (BigInt(now) * 4096n + BigInt(counter)) & 0xffffffffffffn;
  const alphabet = "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
  let random = "";
  for (let i = 0; i < 14; i++) random += alphabet[Math.floor(Math.random() * alphabet.length)];
  return "prt_" + time.toString(16).padStart(12, "0") + random;
}

async function answer(prompt, sessionID, onReady) {
  const oko = start();
  const initialized = await oko.ready;
  if (!initialized) return undefined;
  onReady(initialized);
  const reply = await oko.request("tools/call", {
    name: "search",
    arguments: { question: prompt, prefetch: `opencode:${sessionID}` },
  });
  const text = reply?.result?.content?.[0]?.text;
  if (!text) return undefined;
  return JSON.parse(text)?.hookSpecificOutput?.additionalContext;
}

// OpenCode uses separate Oko processes for prefetch and search. Only trust
// openings this plugin added and that are still present in the model input.
const openings = new Map();
function rememberOpening(part) {
  if (!part.sessionID || !part.messageID || !part.id) return;
  openings.delete(part.sessionID);
  if (openings.size >= 32) openings.delete(openings.keys().next().value);
  openings.set(part.sessionID, { id: part.id, message: part.messageID, text: part.text });
}

// Consume whole fences. Never interpret an example inside source as a header.
function visitExcerpts(text, visit) {
  const lines = text.split("\n");
  for (let i = 0; i < lines.length; i++) {
    if (!/^\x60{3,}$/.test(lines[i])) continue;
    const start = i;
    const header = /^([^\x00-\x1f]+):([1-9]\d*)-([1-9]\d*) \(.+\)$/.exec(lines[i - 1] || "");
    while (++i < lines.length && lines[i] !== lines[start]) {}
    if (!header || i === lines.length) continue;
    const [, path, lo, hi] = header;
    const body = lines.slice(start + 1, i);
    if (!Number.isSafeInteger(+hi) || +hi < +lo) continue;
    visit({ path, lo: +lo, hi: +hi, body, start, end: i });
  }
  return lines;
}

function shortenSearch(opening, output) {
  if (output.includes("<oko-answer>")) return output;
  const seen = new Set();
  visitExcerpts(opening, ({ path, lo, hi, body }) => {
    for (const line of body) {
      const number = /^([1-9]\d*)\t/.exec(line);
      if (number && +number[1] >= lo && +number[1] <= hi) seen.add(path + "\0" + line);
    }
  });
  const edits = [];
  const note = "(Exact lines already shown in the opening message. Use read to refresh.)";
  const lines = visitExcerpts(output, ({ path, lo, hi, body, start, end }) => {
    if (body.length < 12 || body.length !== hi - lo + 1) return;
    if (!body.every((line, i) => line.startsWith((lo + i) + "\t") && seen.has(path + "\0" + line))) return;
    if (body.join("\n").length > note.length) edits.push([start, end - start + 1]);
  });
  for (const [start, count] of edits.reverse()) lines.splice(start, count, note);
  return edits.length ? lines.join("\n") : output;
}

function trimFirstSearch(messages) {
  const index = messages.findLastIndex(m => m.info.role === "user");
  if (index < 0 || !messages[index + 1]) return;
  const user = messages[index];
  const session = user.info.sessionID;
  const saved = openings.get(session);
  if (!saved || saved.message !== user.info.id || user.info.summary) return;
  if (!user.parts.some(p => p.id === saved.id && p.synthetic && !p.ignored &&
      p.type === "text" && p.text === saved.text && p.sessionID === session && p.messageID === saved.message)) return;
  const reply = messages[index + 1];
  if (reply.info.role !== "assistant" || reply.info.sessionID !== session ||
      reply.info.parentID !== saved.message || reply.info.summary || reply.info.error) return;
  const tools = reply.parts.filter(p => p.type === "tool");
  const part = tools[0];
  if (tools.length !== 1 || part.tool !== "oko_search" || part.sessionID !== session ||
      part.messageID !== reply.info.id) return;
  const state = part.state;
  if (state.status !== "completed" || state.time?.compacted || typeof state.output !== "string" ||
      !state.input || !Object.keys(state.input).every(k => ["question", "questions", "intent", "limit"].includes(k))) return;
  const shorter = shortenSearch(saved.text, state.output);
  if (shorter === state.output) return;
  // Copy on write. Keep the original tool result for the UI and stored transcript.
  const replacement = { ...part, state: { ...state, output: shorter } };
  messages[index + 1] = { ...reply, parts: reply.parts.map(p => p === part ? replacement : p) };
}

export const OkoPrefetch = async () => ({
  ...(process.env.OKO_TRIM_REPEATS === "1" ? {
    "experimental.chat.messages.transform": async (_, output) => {
      try { trimFirstSearch(output.messages); } catch { /* Keep the full tool result. */ }
    },
  } : {}),
  "chat.message": async (input, output) => {
    try {
      const prompt = output.parts
        .filter((part) => part.type === "text" && !part.synthetic)
        .map((part) => part.text)
        .join("\n")
        .trim();
      if (!prompt) return;
      let timer;
      let finished = false;
      const began = performance.now();
      let expire;
      const onReady = (reply) => {
        const policy = reply?.result?.capabilities?.experimental?.["oko/lupa-prefetch"];
        if (finished || policy?.version !== 1 || !Number.isInteger(policy.clientWaitMs)
            || policy.clientWaitMs <= PATIENCE_MS || policy.clientWaitMs > 15000) return;
        clearTimeout(timer);
        // Total budget includes initialization; never start another full wait.
        timer = setTimeout(expire, Math.max(0, policy.clientWaitMs - (performance.now() - began)));
      };
      let context;
      try {
        context = await Promise.race([
        answer(prompt, input.sessionID, onReady),
        new Promise((resolve) => {
          expire = () => { finished = true; resolve(); };
          timer = setTimeout(expire, PATIENCE_MS);
        }),
        ]);
      } finally {
        finished = true;
        clearTimeout(timer);
      }
      if (!context) return;
      output.parts.push({
        id: partId(),
        sessionID: input.sessionID,
        messageID: output.message.id,
        type: "text",
        text: context,
        synthetic: true,
      });
      if (process.env.OKO_TRIM_REPEATS === "1") rememberOpening(output.parts.at(-1));
    } catch {
      // A prefetch that fails adds nothing; the prompt goes through as typed.
    }
  },
});
