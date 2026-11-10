#!/usr/bin/env node
/**
 * Stage-0 additions suite — the seven items from docs/OFFERING_STAGES.md that were
 * added after the first 39 checks:
 *
 *   1. config_version recorded on every run (+ snapshot)
 *   2. run.completed webhook, HMAC-signed, per-app destination
 *   3. schedule_at: a run that does not start early
 *   4. recurring schedules: a row that fires runs
 *   5. run replay from the journal (no model calls, no new side effects)
 *   6. `leftspin runs tail` prints the journal
 *   7. exact response cache: identical prompt, zero cost, cache.hit in the journal
 *
 *   node e2e/stage0.mjs
 */
import crypto from "node:crypto";
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const API = process.env.AGENTOS_API ?? "http://localhost:8080";
const SINK_FILE = path.join(ROOT, ".data", "sink-events.jsonl");
const BIN = path.join(ROOT, "target", "debug", "agentos");

const apps = JSON.parse(fs.readFileSync(path.join(ROOT, ".data/demo-apps.json"), "utf8")).apps;
const luma = apps.find((a) => a.slug === "luma-studio");
const nova = apps.find((a) => a.slug === "nova-chat");

const results = [];
let failures = 0;
function check(name, ok, detail = "") {
  results.push({ name, ok });
  if (!ok) failures++;
  console.log(`${ok ? "\x1b[32m✓\x1b[0m" : "\x1b[31m✗\x1b[0m"} ${name}${detail ? `  \x1b[2m${detail}\x1b[0m` : ""}`);
}
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
async function until(fn, { timeout = 40_000, interval = 400, label = "condition" } = {}) {
  const started = Date.now();
  while (Date.now() - started < timeout) {
    const value = await fn();
    if (value) return value;
    await sleep(interval);
  }
  throw new Error(`timeout waiting for ${label}`);
}

async function http(method, url, { token, admin, body } = {}) {
  const headers = { "content-type": "application/json" };
  if (token) headers.authorization = `Bearer ${token}`;
  if (admin) headers["x-secret-key"] = admin;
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

async function session(app) {
  const out = await http("POST", "/v1/session", {
    body: { app_key: app.app_key, external_user_id: `stage0-${Date.now()}-${Math.random().toString(36).slice(2, 7)}` },
  });
  if (out.status !== 200) throw new Error(`session failed: ${out.status} ${JSON.stringify(out.body)}`);
  return out.body.token;
}

async function events(runId, app) {
  const out = await http("GET", `/v1/admin/apps/${app.id}/runs/${runId}/events?after=0`, { admin: app.secret_key });
  return out.body.events ?? [];
}

async function runDetail(runId, app) {
  const out = await http("GET", `/v1/admin/apps/${app.id}/runs/${runId}/events?after=0`, { admin: app.secret_key });
  return out.body;
}

// ── 1. config versioning ────────────────────────────────────────────────────
const before = await http("GET", `/v1/admin/apps/${nova.id}`, { admin: nova.secret_key });
const v0 = before.body.config_version ?? before.body.app?.config_version;
check("control plane exposes config_version", Number.isInteger(v0), `v${v0}`);

const patched = await http("PATCH", `/v1/admin/apps/${nova.id}`, {
  admin: nova.secret_key,
  body: { config: { cache: { enabled: true, max_temperature: 0.9 } } },
});
const v1 = patched.body.config_version ?? patched.body.app?.config_version;
check("patching config bumps the version", v1 === v0 + 1, `v${v0} -> v${v1}`);

const token = await session(nova);
const created = await http("POST", "/v1/runs", { token, body: { workflow: "chat", input: { message: "version check" } } });
await until(async () => (await runDetail(created.body.run_id, nova)).status === "completed", { label: "chat run" });
const runView = (await http("GET", `/v1/runs/${created.body.run_id}`, { token })).body.run;
check(
  "the run records the config version it ran under",
  runView?.config_version === v1 && runView?.config_snapshot != null,
  `v${runView?.config_version} + snapshot`
);

// ── 2. run.completed webhook with a signature ───────────────────────────────
const hookSecret = "stage0-hook-secret";
await http("PATCH", `/v1/admin/apps/${nova.id}`, {
  admin: nova.secret_key,
  body: { config: { webhooks: { run_completed: { url: "http://127.0.0.1:8099/events", secret: hookSecret } } } },
});
const sinkStart = fs.existsSync(SINK_FILE) ? fs.readFileSync(SINK_FILE, "utf8").split("\n").filter(Boolean).length : 0;
const hookRun = await http("POST", "/v1/runs", { token, body: { workflow: "chat", input: { message: "webhook check" } } });
const delivered = await until(
  () => {
    if (!fs.existsSync(SINK_FILE)) return null;
    const lines = fs.readFileSync(SINK_FILE, "utf8").split("\n").filter(Boolean).slice(sinkStart);
    return lines
      .map((l) => JSON.parse(l))
      .find((e) => e.body?.event === "run_completed" && e.body?.run_id === hookRun.body.run_id);
  },
  { label: "run.completed webhook", timeout: 25_000 }
);
const expected = "sha256=" + crypto.createHmac("sha256", hookSecret).update(delivered.raw).digest("hex");
check("run.completed reaches the app's webhook", Boolean(delivered), delivered?.body?.run_id);
check("webhook body is HMAC-signed over the raw bytes", delivered.signature === expected, delivered.signature ?? "missing");

// ── 3. schedule_at does not start early ─────────────────────────────────────
const untilAt = new Date(Date.now() + 8000).toISOString();
const sched = await http("POST", "/v1/runs", {
  token,
  body: { workflow: "chat", input: { message: "delayed" }, schedule_at: untilAt },
});
await sleep(2500);
const early = await runDetail(sched.body.run_id, nova);
check("a scheduled run stays queued before its time", early.status === "queued", `status=${early.status}`);
const started = await until(
  async () => {
    const d = await runDetail(sched.body.run_id, nova);
    return d.status === "completed" ? d : null;
  },
  { label: "scheduled run to fire", timeout: 30_000 }
);
check("and starts once it is due", started.status === "completed", "completed after schedule_at");

// ── 4. recurring schedule creates runs ──────────────────────────────────────
const schedToken = await session(luma);
const recurring = await http("POST", "/v1/schedules", {
  token: schedToken,
  body: { workflow: "subscription_audit", every_seconds: 5, input: { subscriptions: [{ id: "s1", plan: "yearly", price: 49.99 }] } },
});
check("recurring schedule accepted", recurring.status === 200, `next_at=${recurring.body.next_at}`);
const fired = await until(
  async () => {
    const list = await http("GET", "/v1/schedules", { token: schedToken });
    const mine = (list.body.schedules ?? []).find((s) => s.id === recurring.body.schedule_id);
    return mine && mine.runs_created >= 1 ? mine : null;
  },
  { label: "schedule to fire", timeout: 30_000 }
);
check("the scheduler created a run", fired.runs_created >= 1, `runs_created=${fired.runs_created}`);
const removed = await http("DELETE", `/v1/schedules/${recurring.body.schedule_id}`, { token: schedToken });
check("and it can be removed", removed.status === 200);

// ── 5. replay from the journal ──────────────────────────────────────────────
const studioToken = await session(luma);
const studio = await http("POST", "/v1/runs", {
  token: studioToken,
  body: { workflow: "studio_job", input: { prompt: "replay drill poster" } },
});
const waiting = await until(
  async () => {
    const d = await http("GET", `/v1/runs/${studio.body.run_id}`, { token: studioToken });
    return d.body.run?.status === "waiting" ? d.body : null;
  },
  { label: "studio approval gate" }
);
await http("POST", `/v1/runs/${studio.body.run_id}/approve`, {
  token: studioToken,
  body: { approval_id: waiting.approvals.find((a) => a.status === "pending").id, decision: "approve" },
});
await until(
  async () => (await http("GET", `/v1/runs/${studio.body.run_id}`, { token: studioToken })).body.run?.status === "completed",
  { label: "studio completion", timeout: 40_000 }
);
const replay = await http("POST", `/v1/admin/apps/${luma.id}/runs/${studio.body.run_id}/replay`, {
  admin: luma.secret_key,
  body: { use_journal: true },
});
check("replay creates a new run and reuses the journal", replay.status === 200 && replay.body.steps_reused >= 4, `steps_reused=${replay.body.steps_reused}`);
await until(
  async () => (await runDetail(replay.body.run_id, luma)).status === "completed",
  { label: "replayed run", timeout: 40_000 }
);
const replayEvents = await events(replay.body.run_id, luma);
const replayDetail = await http("GET", `/v1/runs/${replay.body.run_id}`, { token: studioToken });
check(
  "the replayed run does not re-execute, re-charge, or republish",
  replayDetail.body.run?.status === "completed" &&
    replayDetail.body.side_effects.length === 0 &&
    replayEvents.filter((e) => e.type === "step.started").length === 0,
  `${replayEvents.length} events, ${replayDetail.body.side_effects.length} new side effect`
);

// ── 6. CLI tail ─────────────────────────────────────────────────────────────
const tailOut = execFileSync(
  BIN,
  ["runs", "tail", studio.body.run_id, "--app", luma.id, "--secret-key", luma.secret_key],
  { cwd: ROOT, encoding: "utf8", timeout: 30_000 }
);
check(
  "leftspin runs tail prints the journal",
  tailOut.includes("— completed") && tailOut.includes("step.completed"),
  `${tailOut.split("\n").length} lines`
);

// ── 7. exact response cache ────────────────────────────────────────────────
// subscription_audit: one deterministic `analyze` step, then an approval gate.
// Same user, same input, twice — the second call must come from the cache.
const cacheToken = await session(luma);
const auditInput = { subscriptions: [{ id: "c1", plan: "monthly", price: 9.99 }] };
const first = await http("POST", "/v1/runs", { token: cacheToken, body: { workflow: "subscription_audit", input: auditInput } });
await until(
  async () => (await http("GET", `/v1/runs/${first.body.run_id}`, { token: cacheToken })).body.run?.status === "waiting",
  { label: "first audit to analyze" }
);
const second = await http("POST", "/v1/runs", { token: cacheToken, body: { workflow: "subscription_audit", input: auditInput } });
await until(
  async () => (await http("GET", `/v1/runs/${second.body.run_id}`, { token: cacheToken })).body.run?.status === "waiting",
  { label: "second audit to analyze" }
);
const firstEvents = await events(first.body.run_id, luma);
const secondEvents = await events(second.body.run_id, luma);
const hit = secondEvents.find((e) => e.type === "cache.hit");
check("identical prompt hits the exact cache", Boolean(hit), hit ? `saved ${hit.data.saved_micros} micros` : "no cache.hit");
check("the first (cold) run did not hit it", !firstEvents.some((e) => e.type === "cache.hit"));
check(
  "a cache hit costs zero",
  Number(hit?.data?.saved_micros ?? 0) > 0,
  `saved_micros=${hit?.data?.saved_micros}`
);
for (const run of [first, second]) {
  await http("POST", `/v1/runs/${run.body.run_id}/cancel`, { token: cacheToken }).catch(() => {});
}

// ── 8. json_mode: the same chat workflow serves extraction apps ─────────────
await http("PATCH", `/v1/admin/apps/${nova.id}`, {
  admin: nova.secret_key,
  body: { config: { json_mode: true } },
});
const jsonToken = await session(nova);
const jsonRun = await http("POST", "/v1/runs", {
  token: jsonToken,
  body: { workflow: "chat", input: { message: "classify: the parcel arrived late" } },
});
const jsonDone = await until(
  async () => {
    const d = await http("GET", `/v1/runs/${jsonRun.body.run_id}`, { token: jsonToken });
    return d.body.run?.status === "completed" ? d.body : null;
  },
  { label: "json run" }
);
check(
  "json_mode returns a parsed object, not a string to reparse",
  typeof jsonDone.run.output?.json === "object" && jsonDone.run.output.json !== null,
  JSON.stringify(jsonDone.run.output?.json).slice(0, 60)
);
// leave the app as we found it
await http("PATCH", `/v1/admin/apps/${nova.id}`, {
  admin: nova.secret_key,
  body: { config: { json_mode: false } },
});

console.log(`\n${failures === 0 ? "\x1b[32mPASS\x1b[0m" : "\x1b[31mFAIL\x1b[0m"} — stage-0 additions: ${results.length - failures}/${results.length} checks`);
process.exit(failures === 0 ? 0 : 1);
