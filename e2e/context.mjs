#!/usr/bin/env node
/**
 * Item 4: `model_call` must honour the app's *active* context.
 *
 * The assertion is not "a run has a version number" — it is that the prompt a run was
 * built from is the one the app had activated at that moment, and that the same context
 * re-activated later produces byte-identical bytes (the prefix hash is the evidence).
 *
 *   node e2e/context.mjs
 */
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const API = process.env.AGENTOS_API ?? "http://localhost:8080";
const apps = JSON.parse(fs.readFileSync(path.join(ROOT, ".data/demo-apps.json"), "utf8")).apps;
const app = apps.find((a) => a.slug === "nova-chat");

const results = [];
let failures = 0;
function check(name, ok, detail = "") {
  results.push({ name, ok });
  if (!ok) failures++;
  console.log(`${ok ? "\x1b[32m✓\x1b[0m" : "\x1b[31m✗\x1b[0m"} ${name}${detail ? `  \x1b[2m${detail}\x1b[0m` : ""}`);
}
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

async function http(method, url, { token, secret, body } = {}) {
  const headers = { "content-type": "application/json" };
  if (token) headers.authorization = `Bearer ${token}`;
  if (secret) headers["x-secret-key"] = secret;
  const res = await fetch(`${API}${url}`, {
    method,
    headers,
    body: body ? JSON.stringify(body) : undefined,
  });
  const text = await res.text();
  let parsed;
  try {
    parsed = JSON.parse(text);
  } catch {
    parsed = { raw: text };
  }
  return { status: res.status, body: parsed };
}

async function until(fn, label, timeout = 40_000) {
  const started = Date.now();
  while (Date.now() - started < timeout) {
    const value = await fn();
    if (value) return value;
    await sleep(300);
  }
  throw new Error(`timeout waiting for ${label}`);
}

async function session() {
  const out = await http("POST", "/v1/session", {
    body: { app_key: app.app_key, external_user_id: `ctx-${Date.now()}-${Math.random().toString(36).slice(2, 6)}` },
  });
  if (out.status !== 200) throw new Error(`session: ${out.status} ${JSON.stringify(out.body)}`);
  return out.body.token;
}

/** Upload (and activate) a context whose system prompt is unique to `tag`. */
async function putContext(tag) {
  const out = await http("POST", `/v1/admin/apps/${app.id}/context`, {
    secret: app.secret_key,
    body: {
      spec: {
        system: `You are the ${tag} assistant. Answer in ${tag.length} words.`,
        policy: { tag },
        tools: [],
      },
      activate: true,
    },
  });
  if (out.status !== 200) throw new Error(`put context: ${out.status} ${JSON.stringify(out.body)}`);
  return out.body;
}

/** Run one text model_call and return the settled run (context fields included). */
async function runChat(token, message) {
  const created = await http("POST", "/v1/runs", {
    token,
    body: { workflow: "model_call", input: { capability: "chat", input: message } },
  });
  if (created.status !== 200 && created.status !== 202) {
    throw new Error(`create run: ${created.status} ${JSON.stringify(created.body)}`);
  }
  const runId = created.body.run_id;
  return until(async () => {
    const view = await http("GET", `/v1/runs/${runId}`, { token });
    const status = view.body.run?.status;
    if (status === "failed") throw new Error(`run failed: ${view.body.run.error}`);
    return status === "completed" ? view.body.run : null;
  }, `run ${runId} to complete`);
}

const token = await session();

// ── v1 ──────────────────────────────────────────────────────────────────────
const v1 = await putContext("alpha");
const run1 = await runChat(token, "hello from v1");
check(
  "an activated context is recorded on the run",
  run1.context_version === v1.version && Boolean(run1.app_prefix_hash),
  `context_version=${run1.context_version} prefix=${String(run1.app_prefix_hash).slice(0, 12)}…`
);

// ── v2 ──────────────────────────────────────────────────────────────────────
const v2 = await putContext("beta");
const run2 = await runChat(token, "hello from v2");
check(
  "activating a second context moves the next run to it",
  v2.version !== v1.version && run2.context_version === v2.version,
  `v1=${v1.version} v2=${v2.version} run=${run2.context_version}`
);
check(
  "the two versions produced different prompt bytes",
  run2.app_prefix_hash !== run1.app_prefix_hash,
  `${String(run1.app_prefix_hash).slice(0, 10)}… vs ${String(run2.app_prefix_hash).slice(0, 10)}…`
);

// ── rollback ────────────────────────────────────────────────────────────────
const back = await http("POST", `/v1/admin/apps/${app.id}/context/activate`, {
  secret: app.secret_key,
  body: { version: v1.version },
});
const run3 = await runChat(token, "hello from v1 again");
check(
  "rolling back to v1 restores v1's exact prefix",
  back.status === 200 &&
    run3.context_version === v1.version &&
    run3.app_prefix_hash === run1.app_prefix_hash,
  `status=${back.status} run=${run3.context_version} prefix=${String(run3.app_prefix_hash).slice(0, 12)}…`
);

// The run's steps are journalled under the same transaction as its output, so a
// completed `prompt.pack` is the record that the prompt was built from a context.
const runView = await http("GET", `/v1/runs/${run3.id}`, { token });
const pack = (runView.body.steps ?? []).find((s) => s.name === "prompt.pack");
check(
  "the prompt was packed in a journalled step",
  pack?.status === "completed",
  `pack=${pack?.status ?? "missing"}`
);

// Batching, measured: a per-token journal would make `run_events` the largest table in
// the database. ~50 ms of text per event is the contract.
const events = await http(
  "GET",
  `/v1/admin/apps/${app.id}/runs/${run3.id}/events?after=0`,
  { secret: app.secret_key }
);
const tokenEvents = (events.body.events ?? []).filter((e) => e.type === "token");
const chars = tokenEvents.reduce((n, e) => n + String(e.data?.delta ?? "").length, 0);
check(
  "streamed text is batched (~50 ms), not one journal row per token",
  tokenEvents.length > 0 && chars / tokenEvents.length > 20,
  `${tokenEvents.length} token events for ${chars} chars (${(chars / Math.max(tokenEvents.length, 1)).toFixed(0)}/event)`
);

console.log(
  `\n${failures === 0 ? "\x1b[32mPASS\x1b[0m" : "\x1b[31mFAIL\x1b[0m"} — context: ${results.length - failures}/${results.length} checks`
);
process.exit(failures === 0 ? 0 : 1);
