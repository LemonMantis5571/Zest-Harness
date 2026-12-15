// Record one real Codex app-server turn as a replay script for provider tests.
//
// The fixture CLI (crates/core/tests/fixtures/external_agent_fixture.rs)
// replays a `zest-replay.jsonl` it finds in its working directory, so a test
// can run the real provider code against what a real CLI sent. Re-record after
// a Codex update and run the tests to see whether its traffic still parses.
//
// The recorder sends the requests Zest sends for a fresh turn, in Zest's order
// (initialize, initialized, account/read, thread/start, turn/start), and writes:
//   {"expect":"<method>","id":<n>}   for each request or notification it sent
//   {"send":<message>}               for each message Codex wrote
//
// One short turn costs a little quota. The thread is `ephemeral`, so it is not
// saved to the user's Codex history, and the turn is read-only.
//
// Before writing, every message is scrubbed: the temporary project, the home
// directory and the user name become `<project>`, `<home>` and `<user>`, email
// addresses and `userId`/`email` fields become placeholders, and `account/*`,
// `mcpServer/*` and `remoteControl/*` notifications (plan details, the user's
// own MCP servers, the machine's name) are left out. In the `account/read`
// answer every string but the account's `type` becomes a placeholder. Read the
// file before committing it all the same.
//
//   node ./scripts/record-cli-traffic.mjs codex --out crates/core/tests/fixtures/replay/codex-turn.jsonl
//   node ./scripts/record-cli-traffic.mjs codex --out FILE --model gpt-5.6-terra
//
// Only Codex is supported. Cursor's ACP traffic can be captured with
// `npm run acp:probe`, but not yet written in this format.

import { spawn, spawnSync } from "node:child_process";
import { mkdtempSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { homedir, tmpdir, userInfo } from "node:os";
import path from "node:path";

const PROMPT = "Reply with exactly the word OK and nothing else.";
const TURN_LIMIT_MS = 180_000;

function usage(message) {
  if (message) console.error(message);
  console.error("usage: node scripts/record-cli-traffic.mjs codex --out FILE [--model ID]");
  process.exit(2);
}

const [cli, ...rest] = process.argv.slice(2);
if (cli !== "codex") usage(cli ? `unsupported CLI: ${cli}` : undefined);
const options = {};
for (let i = 0; i < rest.length; i += 2) {
  if (!["--out", "--model"].includes(rest[i]) || rest[i + 1] === undefined) usage();
  options[rest[i].slice(2)] = rest[i + 1];
}
if (!options.out) usage("--out is required");

const project = realpathSync(mkdtempSync(path.join(tmpdir(), "zest-record-")));
const user = userInfo().username;
const replacements = [
  [project, "<project>"],
  [homedir(), "<home>"],
].flatMap(([from, to]) => [
  [from, to],
  [from.replaceAll("\\", "/"), to],
]);

function scrubString(text) {
  let out = text;
  for (const [from, to] of replacements) out = out.split(from).join(to);
  out = out.replace(/[\w.+-]+@[\w-]+(\.[\w-]+)+/g, "user@example.com");
  if (user.length >= 3) out = out.replace(new RegExp(`\\b${user}\\b`, "gi"), "<user>");
  return out;
}

function scrub(value, key) {
  if (typeof value === "string") {
    if (key === "userId") return "user-1";
    if (key === "email") return "user@example.com";
    return scrubString(value);
  }
  if (Array.isArray(value)) return value.map((item) => scrub(item));
  if (value && typeof value === "object") {
    return Object.fromEntries(Object.entries(value).map(([k, v]) => [k, scrub(v, k)]));
  }
  return value;
}

// The `account/read` answer describes the signed-in account, and Codex adds
// fields to it (0.172 sends `workspaceRouting.chatgptAccountId`). Zest reads
// only `account` (null or not) and `requiresOpenaiAuth`, so every string in the
// answer except `account.type` becomes a placeholder, whatever its field. The
// shape, booleans and nulls stay.
const ACCOUNT_PLACEHOLDERS = { email: "user@example.com", planType: "plus", userId: "user-1" };

function scrubAccountRead(value, key, path = "") {
  if (typeof value === "string") {
    return path === "account.type" ? value : (ACCOUNT_PLACEHOLDERS[key] ?? `<${key}>`);
  }
  if (Array.isArray(value)) return value.map((item) => scrubAccountRead(item, key, path));
  if (value && typeof value === "object") {
    return Object.fromEntries(
      Object.entries(value).map(([k, v]) => [k, scrubAccountRead(v, k, path ? `${path}.${k}` : k)]),
    );
  }
  return value;
}

const accountReadIds = new Set();

const steps = [];
const child =
  process.platform === "win32"
    ? spawn("codex app-server", { cwd: project, shell: true, stdio: ["pipe", "pipe", "inherit"] })
    : spawn("codex", ["app-server"], { cwd: project, stdio: ["pipe", "pipe", "inherit"] });

let nextId = 1;
const waiting = new Map();
let onNotification = () => {};

function write(message) {
  child.stdin.write(`${JSON.stringify(message)}\n`);
}

function request(method, params) {
  const id = nextId++;
  steps.push(JSON.stringify({ expect: method, id }));
  write({ id, method, params });
  return new Promise((resolve, reject) => waiting.set(id, { resolve, reject }));
}

function notify(method) {
  steps.push(JSON.stringify({ expect: method }));
  write({ method });
}

// Notifications about the user's account, their own MCP servers and this
// machine's remote-control identity say nothing about the turn and would put
// personal setup into the repository.
const LEFT_OUT = ["account/", "mcpServer/", "remoteControl/"];

function record(message) {
  if (typeof message.method === "string" && LEFT_OUT.some((prefix) => message.method.startsWith(prefix))) {
    return;
  }
  if (message.method === undefined && accountReadIds.has(message.id) && message.result) {
    message = { ...message, result: scrubAccountRead(message.result) };
  }
  // A response's id goes first, where the replay looks for it.
  const ordered =
    message.method === undefined && message.id !== undefined
      ? { id: message.id, ...message }
      : message;
  steps.push(`{"send":${JSON.stringify(scrub(ordered))}}`);
}

let buffer = "";
child.stdout.on("data", (chunk) => {
  buffer += chunk;
  let newline;
  while ((newline = buffer.indexOf("\n")) >= 0) {
    const line = buffer.slice(0, newline).trim();
    buffer = buffer.slice(newline + 1);
    if (!line) continue;
    const message = JSON.parse(line);
    record(message);
    if (message.method !== undefined && message.id !== undefined) {
      fail(`Codex asked ${message.method}; a recording expects a turn with no requests to answer.`);
    } else if (message.method === undefined && waiting.has(message.id)) {
      const { resolve, reject } = waiting.get(message.id);
      waiting.delete(message.id);
      if (message.error) reject(new Error(`${JSON.stringify(message.error)}`));
      else resolve(message.result);
    } else if (message.method !== undefined) {
      onNotification(message);
    }
  }
});

// The shell, node and codex.exe on Windows: stop the whole tree.
function stop() {
  if (process.platform === "win32") {
    spawnSync("taskkill", ["/PID", String(child.pid), "/T", "/F"], { stdio: "ignore" });
  } else {
    child.kill();
  }
  rmSync(project, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 });
}

function fail(reason) {
  console.error(`recording failed: ${reason}`);
  stop();
  process.exit(1);
}

const timer = setTimeout(() => fail("the turn did not finish in time"), TURN_LIMIT_MS);

try {
  await request("initialize", {
    clientInfo: { name: "zest", title: "Zest", version: "0.0.0" },
    capabilities: { experimentalApi: false },
  });
  notify("initialized");
  // Zest asks whether Codex is signed in before it starts a thread.
  accountReadIds.add(nextId);
  await request("account/read", {});
  const thread = await request("thread/start", {
    ...(options.model ? { model: options.model } : {}),
    cwd: project,
    approvalPolicy: "never",
    sandbox: "read-only",
    config: { mcp_servers: {} },
    ephemeral: true,
  });
  const threadId = thread?.thread?.id;
  if (!threadId) fail("thread/start returned no thread id");
  const finished = new Promise((resolve) => {
    onNotification = (message) => {
      if (message.method === "turn/completed" && message.params?.threadId === threadId) resolve();
    };
  });
  await request("turn/start", {
    threadId,
    input: [{ type: "text", text: PROMPT }],
    ...(options.model ? { model: options.model } : {}),
    approvalPolicy: "never",
    cwd: project,
    sandboxPolicy: { type: "readOnly", networkAccess: false },
  });
  await finished;
} catch (error) {
  fail(error.message);
}

clearTimeout(timer);
stop();
writeFileSync(options.out, `${steps.join("\n")}\n`);
console.log(`wrote ${steps.length} steps to ${options.out}`);
