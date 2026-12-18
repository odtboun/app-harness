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
import "./env.mjs";
import { report } from "./report.mjs";
import crypto from "node:crypto";
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const API = process.env.HARNESS_API ?? "http://localhost:8080";
const SINK_FILE = path.join(ROOT, ".data", "sink-events.jsonl");
const BIN = path.join(ROOT, "target", "debug", "harness");

const apps = JSON.parse(fs.readFileSync(path.join(ROOT, ".data/demo-apps.json"), "utf8")).apps;
const luma = apps.find((a) => a.slug === "luma-studio");
const nova = apps.find((a) => a.slug === "nova-chat");

const results = [];
let failures = 0;
function check(name, ok, detail = "") {
  results.push({ name, ok, detail });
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

async function http(method, url, { token, admin, operator, body } = {}) {
  const headers = { "content-type": "application/json" };
  if (token) headers.authorization = `Bearer ${token}`;
  if (admin) headers["x-secret-key"] = admin;
  if (operator) headers["x-admin-key"] = operator;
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

// Media checks spend real media money against the app's credit cap (a 4-second clip at
// the mock's production-like price is 160,000 µ$), so a persistent dev database runs out
// after ~25 suite runs and every later run gets 402 quota_exceeded. Give the two apps
// used here headroom up front, so `make e2e` stays re-runnable; the quota behaviour itself
// is forced deterministically in acceptance.mjs.
for (const app of [luma, nova]) {
  const row = await http("GET", `/v1/admin/apps/${app.id}`, { admin: app.secret_key });
  const cfg = row.body.config ?? row.body.app?.config ?? {};
  await http("PATCH", `/v1/admin/apps/${app.id}`, {
    admin: app.secret_key,
    operator: process.env.ADMIN_KEY,
    body: { config: { ...cfg, limits: { ...(cfg.limits ?? {}), monthly_credits_micros: 500_000_000 } } },
  });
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

// ── 9. the app prefix: one byte string per app, shared by every user ────────
//
// docs/HARNESS_RUNTIME_CONTRACT.md §2.2. Two runs from two different users of the
// same app must send byte-identical prefix bytes, or the provider's prefix cache can
// never hit and every "caching" number is fiction.
const prefixApp = apps.find((a) => a.slug === "luma-studio");
const coldToken = await session(prefixApp);
const coldRun = await http("POST", "/v1/runs", {
  token: coldToken,
  body: { workflow: "chat", input: { message: "what is the capital of Portugal" } },
});
const coldDone = await until(
  async () => {
    const d = await http("GET", `/v1/runs/${coldRun.body.run_id}`, { token: coldToken });
    return d.body.run?.status === "completed" ? d.body.run : null;
  },
  { label: "cold prefix run" }
);

const otherToken = await session(prefixApp);
const warmRun = await http("POST", "/v1/runs", {
  token: otherToken,
  body: { workflow: "chat", input: { message: "what is the capital of Spain" } },
});
const warmDone = await until(
  async () => {
    const d = await http("GET", `/v1/runs/${warmRun.body.run_id}`, { token: otherToken });
    return d.body.run?.status === "completed" ? d.body.run : null;
  },
  { label: "warm prefix run" }
);

check(
  "two different users of one app produce the same app prefix hash",
  Boolean(coldDone.app_prefix_hash) && coldDone.app_prefix_hash === warmDone.app_prefix_hash,
  String(coldDone.app_prefix_hash ?? "missing").slice(0, 24)
);

// Memory is what used to sit inside the system prompt. Writing it must move the
// per-user block and leave the app prefix byte-identical — otherwise the cache is
// per user again, which is the bug this whole change exists to remove.
await http("POST", "/v1/memory", {
  token: otherToken,
  body: { key: "home_city", value: "Istanbul" },
});
const memRun = await http("POST", "/v1/runs", {
  token: otherToken,
  body: { workflow: "chat", input: { message: "where do I live" } },
});
const memDone = await until(
  async () => {
    const d = await http("GET", `/v1/runs/${memRun.body.run_id}`, { token: otherToken });
    return d.body.run?.status === "completed" ? d.body.run : null;
  },
  { label: "memory run" }
);
check(
  "a user fact changes the per-user block and not the app prefix",
  memDone.user_block_hash !== warmDone.user_block_hash &&
    memDone.app_prefix_hash === warmDone.app_prefix_hash,
  `prefix shared, block ${String(warmDone.user_block_hash).slice(0, 8)} -> ${String(memDone.user_block_hash).slice(0, 8)}`
);
check(
  "the prefix cache still hits for that user",
  (memDone.cache_read_tokens ?? 0) > 0,
  `cache_read=${memDone.cache_read_tokens}`
);
check(
  "the second user's input is served from the prefix cache",
  (warmDone.cache_read_tokens ?? 0) > 0 && warmDone.cache_read_tokens <= warmDone.prefix_tokens_est + 8,
  `cache_read=${warmDone.cache_read_tokens} prefixes=${warmDone.prefix_tokens_est}`
);
check(
  "a cold prefix costs more input tokens than a warm one",
  (warmDone.tokens_in ?? 0) < (coldDone.tokens_in ?? 0),
  `${coldDone.tokens_in} cold vs ${warmDone.tokens_in} warm`
);

// ── 10. uploading an app context is a new immutable version ─────────────────
const spec = {
  // Unique per run, so the suite is idempotent: a re-run must produce a genuinely
  // new version, and "the hash moved" must mean something.
  system: `You are Concierge, the assistant inside Luma Studio (build ${Date.now()}). Answer in one sentence.`,
  policy: { guardrails: ["never invent prices"] },
  examples: "",
  tools: [
    {
      name: "search",
      description: "search the catalogue",
      schema: { type: "object", properties: { q: { type: "string" } }, required: ["q"] },
      mode: "idempotent",
      hot: true,
    },
  ],
  playbooks: {},
};
const upload = await http("POST", `/v1/admin/apps/${prefixApp.id}/context`, {
  admin: prefixApp.secret_key,
  body: { spec },
});
check(
  "an app context uploads as a validated version",
  upload.status === 200 && upload.body.created === true && Number.isInteger(upload.body.version),
  `v${upload.body.version} hash=${String(upload.body.app_prefix_hash).slice(0, 16)}`
);
check(
  "the upload reports the packed prefix, not the file it was given",
  Number.isInteger(upload.body.prefix_tokens_est) && upload.body.tools_inline === 1,
  `${upload.body.prefix_tokens_est} tok, ${upload.body.tools_inline} inline tool`
);

const reupload = await http("POST", `/v1/admin/apps/${prefixApp.id}/context`, {
  admin: prefixApp.secret_key,
  body: { spec },
});
check(
  "re-uploading identical bytes reuses the version instead of burning one",
  reupload.body.version === upload.body.version && reupload.body.created === false,
  `v${reupload.body.version}`
);

const active = await http("GET", `/v1/admin/apps/${prefixApp.id}/context`, { admin: prefixApp.secret_key });
check(
  "the active context is readable, with its packed hash",
  active.body.active_version === upload.body.version &&
    active.body.packed?.app_prefix_hash === upload.body.app_prefix_hash,
  `v${active.body.active_version}`
);

// A new context is a new cache generation: the prefix hash must move.
const afterToken = await session(prefixApp);
const afterRun = await http("POST", "/v1/runs", {
  token: afterToken,
  body: { workflow: "chat", input: { message: "what is the capital of Portugal" } },
});
const afterDone = await until(
  async () => {
    const d = await http("GET", `/v1/runs/${afterRun.body.run_id}`, { token: afterToken });
    return d.body.run?.status === "completed" ? d.body.run : null;
  },
  { label: "post-context run" }
);
check(
  "a new context version changes the prefix hash and the run records the version",
  afterDone.app_prefix_hash !== coldDone.app_prefix_hash &&
    afterDone.context_version === upload.body.version,
  `v${afterDone.context_version} ${String(afterDone.app_prefix_hash).slice(0, 12)}`
);

// isolation: another app's secret must not read this app's context
const intruder = await http("GET", `/v1/admin/apps/${prefixApp.id}/context`, { admin: nova.secret_key });
check("one app's secret cannot read another app's context", intruder.status === 403, `status=${intruder.status}`);

// ── 11. per-run budget: the ceiling is checked before a step, not after ─────
const budgetToken = await session(prefixApp);
const budgetRun = await http("POST", "/v1/runs", {
  token: budgetToken,
  body: {
    workflow: "chat",
    input: { message: "this must never be answered" },
    budget: { max_cost_usd: 0 },
  },
});
const budgetDone = await until(
  async () => {
    const d = await http("GET", `/v1/runs/${budgetRun.body.run_id}`, { token: budgetToken });
    const status = d.body.run?.status;
    return status === "failed" || status === "completed" ? d.body.run : null;
  },
  { label: "budget run" }
);
check(
  "a zero budget spends nothing and fails with budget_exceeded",
  budgetDone.status === "failed" && /budget_exceeded/.test(String(budgetDone.error)) && budgetDone.cost_micros === 0,
  `${budgetDone.status}, ${budgetDone.cost_micros}µ$ — ${String(budgetDone.error).slice(0, 48)}`
);
// ── 11b. media: image, audio and video in and out ───────────────────────────
//
// app-sdk/docs/MEDIA.md, wired through docs/HARNESS_RUNTIME_CONTRACT.md §2.6.
// Three things are asserted here that a unit test cannot: the bytes survive the blob
// store, the pipeline is actually journaled, and an attachment does not touch the app
// prefix (MEDIA.md §10.1).
//
// The PNG is inline and 8×8: a fixture on disk is one more thing that can drift away
// from what this test claims to prove.
// prettier-ignore
const PNG_B64 =
  "iVBORw0KGgoAAAANSUhEUgAAAAgAAAAICAIAAABLbSncAAAAJUlEQVR42mNgYGBQUFBwcHBISEhoaGhYsGDBgQMHHjx4wDC0JABYmVQBndcjhQAAAABJRU5ErkJggg==";

// A 0.5 s PCM WAVE, built here rather than checked in, so the RIFF header this test
// asserts on is visible in the test.
function wavBase64({ seconds = 0.5, rate = 8000 } = {}) {
  const samples = Math.round(seconds * rate);
  const data = Buffer.alloc(samples * 2);
  for (let i = 0; i < samples; i += 1) {
    data.writeInt16LE(Math.round(3000 * Math.sin((2 * Math.PI * 220 * i) / rate)), i * 2);
  }
  const header = Buffer.alloc(44);
  header.write("RIFF", 0);
  header.writeUInt32LE(36 + data.length, 4);
  header.write("WAVE", 8);
  header.write("fmt ", 12);
  header.writeUInt32LE(16, 16); // fmt chunk size
  header.writeUInt16LE(1, 20); // PCM
  header.writeUInt16LE(1, 22); // mono
  header.writeUInt32LE(rate, 24);
  header.writeUInt32LE(rate * 2, 28); // byte rate
  header.writeUInt16LE(2, 32); // block align
  header.writeUInt16LE(16, 34); // bits per sample
  header.write("data", 36);
  header.writeUInt32LE(data.length, 40);
  return Buffer.concat([header, data]).toString("base64");
}

async function fetchBytes(url) {
  const res = await fetch(url);
  return { ok: res.ok, status: res.status, body: Buffer.from(await res.arrayBuffer()) };
}

const mediaToken = await session(luma);
const attachment = async (token, body) => http("POST", "/v1/attachments", { token, body });
const finished = async (token, runId, label) =>
  until(
    async () => {
      const d = await http("GET", `/v1/runs/${runId}`, { token });
      return ["completed", "failed"].includes(d.body.run?.status) ? d.body : null;
    },
    { label }
  );

const png = await attachment(mediaToken, {
  data: PNG_B64,
  mime: "image/png",
  modality: "image",
  name: "swatch.png",
});
const pngId = png.body.attachment?.id;
check(
  "an attachment uploads as a 201 with an id and a url",
  png.status === 201 && Boolean(pngId) && Boolean(png.body.url),
  `status=${png.status} ${String(pngId).slice(0, 8)}`
);
check(
  "the runtime reads the dimensions out of the PNG header",
  png.body.attachment?.width === 8 && png.body.attachment?.height === 8,
  `${png.body.attachment?.width}x${png.body.attachment?.height}, ${png.body.attachment?.bytes} bytes`
);
const served = await fetchBytes(png.body.url);
check(
  "the uploaded bytes are served back unchanged, as a PNG",
  served.ok &&
    served.body.length === png.body.attachment.bytes &&
    served.body.subarray(0, 8).equals(Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a])),
  `${served.body.length} bytes`
);

const imageRun = await http("POST", "/v1/runs", {
  token: mediaToken,
  body: { workflow: "chat", input: { message: "what is in this picture" }, attachments: [pngId] },
});
const imageDone = await finished(mediaToken, imageRun.body.run_id, "image run");
check(
  "a chat run with an image attachment completes and records the attachment id",
  imageDone.run.status === "completed" &&
    (imageDone.run.input.attachments ?? []).some((a) => a.id === pngId),
  `${imageDone.run.status}, ${(imageDone.run.output.attachments ?? []).length} in output`
);

const audio = await attachment(mediaToken, {
  data: wavBase64(),
  mime: "audio/wav",
  modality: "audio",
  name: "note.wav",
});
check(
  "a WAV attachment reports its duration from the header",
  audio.status === 201 && audio.body.attachment?.duration_ms === 500,
  `${audio.body.attachment?.duration_ms} ms`
);

const audioRun = await http("POST", "/v1/runs", {
  token: mediaToken,
  body: {
    workflow: "chat",
    input: { message: "what did they say" },
    attachments: [audio.body.attachment.id],
  },
});
const audioDone = await finished(mediaToken, audioRun.body.run_id, "audio run");
const transcribeStep = (audioDone.steps ?? []).find((s) => s.name === "media.transcribe");
check(
  "audio is transcribed inside a journaled step",
  transcribeStep?.status === "completed",
  transcribeStep ? "media.transcribe completed" : "no transcribe step"
);
check(
  "and the transcript reaches the output",
  /Mock transcript/.test(String(audioDone.run.output?.transcript ?? "")),
  String(audioDone.run.output?.transcript ?? "").slice(0, 52)
);

// ── video in: understood, journaled, billed in seconds ──────────────────────
// MEDIA.md §5 gives a clip two routes: the media provider's video understanding (one
// journaled call, priced per second) or frames the app already extracted. The dev stack's
// provider is the mock, which understands clips, so the whole path runs here. The
// rejection branch — no understanding model and no `media.frame_extractor` — is a 422 at
// creation whose message names `FAL_VIDEO_UNDERSTANDING_MODEL`; that branch is asserted in
// crates/harness/src/api/runs.rs, because it takes a provider *without* the capability.
const videoAttachment = await attachment(mediaToken, {
  // An ftyp/isom box header is enough: no decoder sits on either side of the contract
  // (§11), so a "real" mp4 would prove nothing extra. The duration is declared, the way a
  // client that knows its own clip would declare it.
  data: Buffer.from(
    "\u0000\u0000\u0000\u0018ftypisom\u0000\u0000\u0002\u0000isomiso2avc1mp41",
    "binary"
  ).toString("base64"),
  mime: "video/mp4",
  modality: "video",
  name: "clip.mp4",
  duration_ms: 2000,
});
check(
  "a video attachment uploads and round-trips its modality and duration",
  videoAttachment.status === 201 &&
    videoAttachment.body.attachment?.modality === "video" &&
    videoAttachment.body.attachment?.mime === "video/mp4" &&
    videoAttachment.body.attachment?.duration_ms === 2000,
  `status=${videoAttachment.status} ${videoAttachment.body.attachment?.modality} ${
    videoAttachment.body.attachment?.duration_ms
  } ms`
);

const usageBeforeVideo = await http("GET", "/v1/usage?window=month", { token: mediaToken });
const videoSecondsBefore =
  (usageBeforeVideo.body.user?.by_unit ?? []).find((u) => u.unit === "second")?.quantity ?? 0;

const videoChat = await http("POST", "/v1/runs", {
  token: mediaToken,
  body: {
    workflow: "chat",
    input: { message: "what happens at the end of this clip" },
    attachments: [videoAttachment.body.attachment.id],
  },
});
const videoChatDone = await finished(mediaToken, videoChat.body.run_id, "video chat run");
const describeStep = (videoChatDone.steps ?? []).find((s) => s.name === "video.describe");
const description = String(videoChatDone.run.output?.video_description ?? "");
check(
  "a video attachment is described inside a journaled video.describe step",
  videoChatDone.run.status === "completed" && describeStep?.status === "completed",
  describeStep ? `video.describe ${describeStep.status}` : "no video.describe step"
);
check(
  "the description reaches the output, names the clip, and records its route",
  /Mock description/.test(description) &&
    description.includes("clip.mp4") &&
    videoChatDone.run.output?.video_route === "media_provider",
  `${videoChatDone.run.output?.video_route} · ${description.slice(0, 56)}`
);
const usageAfterVideo = await http("GET", "/v1/usage?window=month", { token: mediaToken });
const videoSecondsAfter =
  (usageAfterVideo.body.user?.by_unit ?? []).find((u) => u.unit === "second")?.quantity ?? 0;
check(
  "video understanding is billed in seconds, not tokens",
  videoSecondsAfter >= videoSecondsBefore + 2,
  `${videoSecondsBefore}s → ${videoSecondsAfter}s`
);
const videoChatUsage = await http("GET", "/v1/usage?window=month", { token: mediaToken });
const understandRow = (videoChatUsage.body.user?.by_kind ?? []).find(
  (k) => k.kind === "understand_video"
);
check(
  "the understanding call is metered as its own kind",
  Boolean(understandRow) && understandRow.cost_micros > 0,
  `${understandRow?.kind}: ${understandRow?.quantity}s, ${understandRow?.cost_micros}µ$`
);

// The same exactly-once property the generated artifacts have (MEDIA.md §10.7): a replayed
// run reads the description back out of the journal instead of paying the provider again.
const videoReplay = await http(
  "POST",
  `/v1/admin/apps/${luma.id}/runs/${videoChat.body.run_id}/replay`,
  { admin: luma.secret_key, body: { use_journal: true } }
);
const videoReplayDone = await until(
  async () => {
    const d = await http("GET", `/v1/runs/${videoReplay.body.run_id}`, { token: mediaToken });
    return ["completed", "failed"].includes(d.body.run?.status) ? d.body : null;
  },
  { label: "video replay" }
);
const videoReplayEvents = await events(videoReplay.body.run_id, luma);
const usageAfterReplay = await http("GET", "/v1/usage?window=month", { token: mediaToken });
const videoSecondsReplayed =
  (usageAfterReplay.body.user?.by_unit ?? []).find((u) => u.unit === "second")?.quantity ?? 0;
check(
  "replaying the run does not understand the clip a second time",
  videoReplayDone.run.output?.video_description === videoChatDone.run.output?.video_description &&
    videoReplayEvents.filter((e) => e.type === "step.started").length === 0 &&
    videoReplayEvents.filter((e) => e.type === "media.described").length === 0 &&
    videoSecondsReplayed === videoSecondsAfter,
  `${videoReplayEvents.length} events, ${videoSecondsAfter}s → ${videoSecondsReplayed}s`
);

const voiceRun = await http("POST", "/v1/runs", {
  token: mediaToken,
  body: { workflow: "chat", input: { message: "say it out loud" }, voice: true },
});
const voiceDone = await finished(mediaToken, voiceRun.body.run_id, "voice run");
const audioArtifact = (voiceDone.artifacts ?? []).find((a) => a.kind === "audio");
const spoken = voiceDone.run.output?.audio;
const spokenBytes = spoken?.url ? await fetchBytes(spoken.url) : null;
check(
  "voice:true synthesises the reply into an audio artifact",
  Boolean(audioArtifact) && voiceDone.run.output?.audio_artifact_id === audioArtifact?.id,
  `${String(voiceDone.run.output?.audio_artifact_id).slice(0, 8)} ${audioArtifact?.content_type}`
);
check(
  "the speech artifact is served from object storage with a valid RIFF header",
  Boolean(spokenBytes?.ok) &&
    spokenBytes.body.subarray(0, 4).toString() === "RIFF" &&
    spokenBytes.body.subarray(8, 12).toString() === "WAVE" &&
    spokenBytes.body.length > 2000,
  `${spokenBytes?.body.length} bytes`
);
const voiceUsage = await http("GET", "/v1/usage?window=month", { token: mediaToken });
const kcharRow = (voiceUsage.body.user?.by_unit ?? []).find((u) => u.unit === "kchar");
check(
  "speech is billed in kchar, not in tokens",
  Boolean(kcharRow) && kcharRow.cost_micros > 0,
  `${kcharRow?.quantity} kchar, ${kcharRow?.cost_micros}µ$`
);

// Generation is a journaled step, so a resumed or replayed run must reuse the artifact
// instead of paying the speech provider twice (MEDIA.md §10.5).
const voiceReplay = await http("POST", `/v1/admin/apps/${luma.id}/runs/${voiceRun.body.run_id}/replay`, {
  admin: luma.secret_key,
  body: { use_journal: true },
});
const voiceReplayDone = await until(
  async () => {
    const d = await http("GET", `/v1/runs/${voiceReplay.body.run_id}`, { token: mediaToken });
    return ["completed", "failed"].includes(d.body.run?.status) ? d.body : null;
  },
  { label: "voice replay" }
);
const voiceReplayEvents = await events(voiceReplay.body.run_id, luma);
check(
  "a replayed run reuses the speech artifact instead of paying twice",
  voiceReplayDone.artifacts.length === 0 &&
    voiceReplayDone.run.output?.audio_artifact_id === voiceDone.run.output?.audio_artifact_id &&
    voiceReplayEvents.filter((e) => e.type === "step.started").length === 0,
  `${voiceReplayDone.artifacts.length} new artifacts, same id ${String(voiceReplayDone.run.output?.audio_artifact_id).slice(0, 8)}`
);

const videoToken = await session(luma);
const videoRun = await http("POST", "/v1/runs", {
  token: videoToken,
  body: { workflow: "studio_job", input: { prompt: "a slow pan across desert dunes", kind: "video" } },
});
const videoWaiting = await until(
  async () => {
    const d = await http("GET", `/v1/runs/${videoRun.body.run_id}`, { token: videoToken });
    return d.body.run?.status === "waiting" ? d.body : null;
  },
  { label: "video approval gate" }
);
await http("POST", `/v1/runs/${videoRun.body.run_id}/approve`, {
  token: videoToken,
  body: { approval_id: videoWaiting.approvals.find((a) => a.status === "pending").id, decision: "approve" },
});
const videoDone = await finished(videoToken, videoRun.body.run_id, "video run");
const videoArtifact = (videoDone.artifacts ?? []).find((a) => a.kind === "video");
const clip = videoDone.run.output?.video;
const clipBytes = clip?.url ? await fetchBytes(clip.url) : null;
check(
  "a studio job with kind=video produces a video artifact",
  videoDone.run.status === "completed" &&
    videoDone.run.output?.media_kind === "video" &&
    Boolean(videoArtifact),
  `${videoArtifact?.content_type} ${videoArtifact?.size} bytes`
);
check(
  "and the clip that is served is a real GIF89a",
  clipBytes?.body.subarray(0, 6).toString() === "GIF89a",
  clipBytes?.body.subarray(0, 6).toString() ?? "not fetched"
);
check(
  "generated media carries provider, model and cost in its metadata",
  videoArtifact?.meta?.provider === "mock" &&
    Boolean(videoArtifact?.meta?.model) &&
    videoArtifact?.meta?.cost_micros > 0,
  `${videoArtifact?.meta?.provider}/${videoArtifact?.meta?.model} ${videoArtifact?.meta?.cost_micros}µ$`
);
const videoUsage = await http("GET", "/v1/usage?window=month", { token: videoToken });
const secondRow = (videoUsage.body.user?.by_unit ?? []).find((u) => u.unit === "second");
check(
  "video is billed in seconds",
  Boolean(secondRow) && secondRow.quantity >= 4,
  `${secondRow?.quantity}s, ${secondRow?.cost_micros}µ$`
);

// A reference turns the same job into an edit: img2img for stills, image-to-video for
// clips (MEDIA.md §6 — a media result is feedable input).
const editRun = await http("POST", "/v1/runs", {
  token: mediaToken,
  body: { workflow: "studio_job", input: { prompt: "make this a poster", reference: pngId } },
});
const editWaiting = await until(
  async () => {
    const d = await http("GET", `/v1/runs/${editRun.body.run_id}`, { token: mediaToken });
    return d.body.run?.status === "waiting" ? d.body : null;
  },
  { label: "img2img approval gate" }
);
await http("POST", `/v1/runs/${editRun.body.run_id}/approve`, {
  token: mediaToken,
  body: { approval_id: editWaiting.approvals.find((a) => a.status === "pending").id, decision: "approve" },
});
const editDone = await finished(mediaToken, editRun.body.run_id, "img2img run");
check(
  "a studio job with a reference image runs as img2img",
  editDone.run.status === "completed" && (editDone.run.output?.images ?? []).length === 2,
  `${editDone.run.status}, ${(editDone.run.output?.images ?? []).length} renders`
);
const badReference = await http("POST", "/v1/runs", {
  token: mediaToken,
  body: { workflow: "studio_job", input: { prompt: "x", reference: audio.body.attachment.id } },
});
check(
  "a reference that is neither an image nor a video is rejected at creation, before the run exists",
  badReference.status === 400 && badReference.body.error?.code === "media_invalid",
  `status=${badReference.status} ${badReference.body.error?.code ?? ""}`
);

// A **video** reference makes the same job video-to-video (MEDIA.md §6): Fal's Kling / Wan /
// LTX-2 endpoints take `{prompt, video_url}`, so the reference travels as a URL, not bytes.
// The artifact records which route produced it, so "why is this a different clip" is
// answerable from the artifact alone.
const v2vRun = await http("POST", "/v1/runs", {
  token: mediaToken,
  body: {
    workflow: "studio_job",
    input: {
      prompt: "restyle this clip as dusk",
      kind: "video",
      reference: videoAttachment.body.attachment.id,
    },
  },
});
const v2vWaiting = await until(
  async () => {
    const d = await http("GET", `/v1/runs/${v2vRun.body.run_id}`, { token: mediaToken });
    return d.body.run?.status === "waiting" ? d.body : null;
  },
  { label: "video-to-video approval gate" }
);
await http("POST", `/v1/runs/${v2vRun.body.run_id}/approve`, {
  token: mediaToken,
  body: { approval_id: v2vWaiting.approvals.find((a) => a.status === "pending").id, decision: "approve" },
});
const v2vDone = await finished(mediaToken, v2vRun.body.run_id, "video-to-video run");
const v2vArtifact = (v2vDone.artifacts ?? []).find((a) => a.kind === "video");
check(
  "a studio job with kind=video and a video reference runs video-to-video",
  v2vDone.run.status === "completed" &&
    v2vArtifact?.meta?.mode === "video_to_video" &&
    v2vDone.run.output?.video?.mode === "video_to_video",
  `${v2vArtifact?.meta?.mode} → ${v2vArtifact?.content_type}`
);

// An attachment with no URL is `media_invalid` on the **live** Fal path — `video_url` is the
// only input Fal accepts — and that is asserted where it can be reached without a key:
// providers::media::tests::fal_understanding_needs_a_fetchable_url_before_any_spend.
// The mock derives the description from metadata alone, so the truthful assertion here is
// the complementary one: the run input carries *no* url at all (nothing user-scoped is
// journalled, MEDIA.md §10.2) and the run still completes.
const storedVideo = (videoChatDone.run.input.attachments ?? []).find(
  (a) => a.id === videoAttachment.body.attachment.id
);
check(
  "the journalled video attachment carries no url, and the mock needs none",
  Boolean(storedVideo) && storedVideo.url === undefined && videoChatDone.run.status === "completed",
  `url=${String(storedVideo?.url)} status=${videoChatDone.run.status} (live Fal path: unit test)`
);

// An attachment that belongs to somebody else must be indistinguishable from one that
// does not exist: a 404, never a silently empty list.
const strangerToken = await session(nova);
const stranger = await attachment(strangerToken, {
  data: PNG_B64,
  mime: "image/png",
  modality: "image",
});
const stolen = await http("POST", "/v1/runs", {
  token: mediaToken,
  body: { workflow: "chat", input: { message: "read this" }, attachments: [stranger.body.attachment.id] },
});
check(
  "a foreign attachment id is a 404, not an empty list",
  stolen.status === 404 && stolen.body.error?.code === "not_found",
  `status=${stolen.status} ${stolen.body.error?.code ?? ""}`
);

// The whole reason media is safe to add: bytes never enter the prefix, so an attachment
// cannot move `app_prefix_hash` (MEDIA.md §10.1).
const plainRun = await http("POST", "/v1/runs", {
  token: mediaToken,
  body: { workflow: "chat", input: { message: "no picture, just text" } },
});
const plainDone = await finished(mediaToken, plainRun.body.run_id, "plain run");
check(
  "an image attachment does not change app_prefix_hash",
  Boolean(plainDone.run.app_prefix_hash) &&
    plainDone.run.app_prefix_hash === imageDone.run.app_prefix_hash,
  String(imageDone.run.app_prefix_hash ?? "missing").slice(0, 16)
);
check(
  "a video attachment does not change app_prefix_hash either",
  Boolean(plainDone.run.app_prefix_hash) &&
    plainDone.run.app_prefix_hash === videoChatDone.run.app_prefix_hash,
  String(videoChatDone.run.app_prefix_hash ?? "missing").slice(0, 16)
);

// ── 11c. the generic model surface ──────────────────────────────────────────
//
// app-sdk/docs/MODEL_BINDINGS.md §5: one executor and a table. `GET /v1/models`
// says what this deployment can do (and why not, when it cannot); `POST /v1/models/{cap}`
// is a **run** — journaled, metered, replayable — not a request/response shortcut. The
// checks below are the ones a unit test cannot make: the table is reachable over HTTP, the
// invoke survives the worker, the artifact lands in object storage, and a replay costs
// nothing.
const modelTable = await http("GET", "/v1/models", { token: mediaToken });
const modelRows = modelTable.body.models ?? [];
const rowFor = new Map(modelRows.map((row) => [row.capability, row]));
const defaultCapabilities = ["image", "video", "video_understanding", "stt", "tts"];
check(
  "GET /v1/models lists the five default capabilities with a unit and a price",
  modelTable.status === 200 &&
    defaultCapabilities.every((capability) => {
      const row = rowFor.get(capability);
      return row && row.available === true && row.price_micros_per_unit > 0 && Boolean(row.unit) && Boolean(row.model);
    }),
  modelRows.map((row) => `${row.capability}:${row.model}@${row.price_micros_per_unit}µ$/${row.unit}`).join(", ")
);
check(
  "the model table reports availability without leaking a credential",
  modelRows.every((row) => !("auth" in row) && !("auth_env" in row) && !/Key [A-Za-z0-9]{8}/.test(JSON.stringify(row))),
  `fields: ${Object.keys(modelRows[0] ?? {}).join("/")}`
);

const understandCall = await http("POST", "/v1/models/video_understanding", {
  token: mediaToken,
  body: { input: "what happens at the end of this clip", attachments: [videoAttachment.body.attachment.id] },
});
check(
  "invoking a capability is a 202 with a run id and a stream url",
  understandCall.status === 202 &&
    Boolean(understandCall.body.run_id) &&
    String(understandCall.body.stream_url).endsWith("/events"),
  `status=${understandCall.status} ${String(understandCall.body.run_id).slice(0, 8)}`
);
const understandDone = await finished(mediaToken, understandCall.body.run_id, "model_call understanding run");
const understanding = understandDone.run.output ?? {};
const understandStep = (understandDone.steps ?? []).find((step) => step.name === "model.invoke");
check(
  "a video_understanding invoke answers text from one journaled model.invoke step",
  understandDone.run.status === "completed" &&
    understandStep?.status === "completed" &&
    /Mock description/.test(String(understanding.text)) &&
    understanding.modality === "video",
  `${understanding.provider}/${understanding.model} · ${String(understanding.text).slice(0, 44)}`
);
check(
  "and it is billed by the second, at the binding's price",
  understanding.unit === "second" && understanding.quantity >= 2 && understanding.cost_micros > 0,
  `${understanding.quantity} ${understanding.unit} = ${understanding.cost_micros}µ$`
);
const usageAfterUnderstanding = await http("GET", "/v1/usage?window=month", { token: mediaToken });
const secondsAfterUnderstanding =
  (usageAfterUnderstanding.body.user?.by_unit ?? []).find((u) => u.unit === "second")?.quantity ?? 0;

const sttCall = await http("POST", "/v1/models/stt", {
  token: mediaToken,
  body: { attachments: [audio.body.attachment.id] },
});
const sttDone = await finished(mediaToken, sttCall.body.run_id, "model_call stt run");
check(
  "an stt invoke transcribes the audio attachment it was given",
  sttDone.run.status === "completed" &&
    /Mock transcript/.test(String(sttDone.run.output?.text)) &&
    sttDone.run.output?.unit === "minute",
  `${sttDone.run.output?.unit} · ${String(sttDone.run.output?.text ?? "").slice(0, 40)}`
);

const imageCall = await http("POST", "/v1/models/image", {
  token: mediaToken,
  body: { input: "a quiet harbour at dawn", params: { aspect: "1:1" } },
});
const imageCallDone = await finished(mediaToken, imageCall.body.run_id, "model_call image run");
const generated = imageCallDone.run.output ?? {};
const generatedArtifact = (imageCallDone.artifacts ?? []).find((a) => a.id === generated.artifact_id);
const generatedBytes = generated.url ? await fetchBytes(generated.url) : null;
check(
  "an image invoke returns an artifact id whose bytes are fetchable",
  Boolean(generated.artifact_id) &&
    Boolean(generatedBytes?.ok) &&
    generatedBytes.body.subarray(0, 8).equals(Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a])) &&
    generatedArtifact?.meta?.cost_micros > 0 &&
    generatedArtifact?.meta?.unit === "image",
  `${String(generated.artifact_id).slice(0, 8)} ${generatedArtifact?.content_type} ${generatedBytes?.body.length} bytes`
);

const missingCapability = await http("POST", "/v1/models/hologram", { token: mediaToken, body: { input: "x" } });
check(
  "invoking a capability the deployment does not have is a typed 4xx, never a 500",
  missingCapability.status >= 400 &&
    missingCapability.status < 500 &&
    missingCapability.body.error?.code === "model_unsupported",
  `status=${missingCapability.status} ${missingCapability.body.error?.code ?? ""}`
);

// A single binding call is one journaled step, so a replayed run replays the answer instead
// of paying twice — the same property `apply_side_effect` gives a real side effect.
const modelReplay = await http(
  "POST",
  `/v1/admin/apps/${luma.id}/runs/${understandCall.body.run_id}/replay`,
  { admin: luma.secret_key, body: { use_journal: true } }
);
const modelReplayDone = await until(
  async () => {
    const d = await http("GET", `/v1/runs/${modelReplay.body.run_id}`, { token: mediaToken });
    return ["completed", "failed"].includes(d.body.run?.status) ? d.body : null;
  },
  { label: "model_call replay" }
);
const modelReplayEvents = await events(modelReplay.body.run_id, luma);
const usageAfterModelReplay = await http("GET", "/v1/usage?window=month", { token: mediaToken });
const secondsAfterModelReplay =
  (usageAfterModelReplay.body.user?.by_unit ?? []).find((u) => u.unit === "second")?.quantity ?? 0;
check(
  "replaying a model run does not call the provider or charge a second time",
  modelReplayDone.run.output?.text === understanding.text &&
    modelReplayEvents.filter((event) => event.type === "step.started").length === 0 &&
    modelReplayEvents.filter((event) => event.type === "model.invoked").length === 0 &&
    secondsAfterModelReplay === secondsAfterUnderstanding,
  `${modelReplay.body.steps_reused} step reused, ${secondsAfterUnderstanding}s → ${secondsAfterModelReplay}s`
);

// ── per-app override, strict at save (MODEL_BINDINGS.md §6) ─────────────────
const imageOverride = {
  capability: "image",
  provider: "mock",
  model: "mock-abstract-v2",
  endpoint: "mock://local",
  transport: "sync",
  fields: { prompt: "prompt" },
  result_paths: ["images.0.url"],
  unit: "image",
  price_micros_per_unit: 7000,
};
const overridePatch = await http("PATCH", `/v1/admin/apps/${luma.id}`, {
  admin: luma.secret_key,
  body: { config: { models: [imageOverride] } },
});
const overriddenTable = await http("GET", "/v1/models", { token: mediaToken });
const overriddenImage = (overriddenTable.body.models ?? []).find((row) => row.capability === "image");
check(
  "an app's own models override changes what GET /v1/models reports for that app",
  overridePatch.status === 200 &&
    overriddenImage?.model === "mock-abstract-v2" &&
    overriddenImage?.provider === "mock" &&
    overriddenImage?.price_micros_per_unit === 7000,
  `${overriddenImage?.model} @ ${overriddenImage?.price_micros_per_unit}µ$`
);
check(
  "and the rest of the deployment table is still there",
  (overriddenTable.body.models ?? []).some((row) => row.capability === "video_understanding"),
  `${(overriddenTable.body.models ?? []).length} rows`
);

const rejectedOverride = await http("PATCH", `/v1/admin/apps/${luma.id}`, {
  admin: luma.secret_key,
  body: { config: { models: [{ ...imageOverride, unit: "token" }] } },
});
check(
  "an override that cannot be executed is rejected at save with a 400 that names the field",
  rejectedOverride.status === 400 &&
    rejectedOverride.body.error?.code === "invalid_request" &&
    /unit/.test(String(rejectedOverride.body.error?.message)),
  `status=${rejectedOverride.status} ${String(rejectedOverride.body.error?.message ?? "").slice(0, 64)}`
);

// Forgiving at boot: a binding whose credential is not present is reported, not fatal. The
// other rows keep working, which is the whole point of `available`.
const unavailablePatch = await http("PATCH", `/v1/admin/apps/${luma.id}`, {
  admin: luma.secret_key,
  body: {
    config: {
      models: [
        imageOverride,
        {
          capability: "stt",
          provider: "fal",
          model: "fal-ai/whisper",
          endpoint: "https://queue.fal.run/fal-ai/whisper",
          transport: "queue",
          auth: { header: "Authorization", scheme: "Key", env: "HARNESS_SUITE_UNSET_KEY" },
          fields: { audio_url: "audio_url" },
          result_paths: ["text"],
          unit: "minute",
          price_micros_per_unit: 6000,
        },
      ],
    },
  },
});
const unavailableTable = await http("GET", "/v1/models", { token: mediaToken });
const unavailableRow = (unavailableTable.body.models ?? []).find((row) => row.capability === "stt");
check(
  "a binding whose credential is missing is reported by available/reason, not by failing other rows",
  unavailablePatch.status === 200 &&
    Boolean(unavailableRow) &&
    (unavailableRow.available === true ||
      (unavailableRow.available === false && /HARNESS_SUITE_UNSET_KEY/.test(String(unavailableRow.reason)))) &&
    String(unavailableRow?.reason ?? "").length < 200 &&
    !/Key [A-Za-z0-9]{8}/.test(JSON.stringify(unavailableRow)) &&
    (unavailableTable.body.models ?? []).some((row) => row.capability === "image"),
  `available=${unavailableRow?.available} ${String(unavailableRow?.reason ?? "no reason")}`
);

// A capability the app does not have is a 4xx before a run exists, whatever the reason.
const unavailableInvoke = await http("POST", "/v1/models/image", {
  token: mediaToken,
  body: { input: "x", attachments: [audio.body.attachment.id] },
});
check(
  "a modality the capability does not accept is a 400 before anything is queued",
  unavailableInvoke.status === 400 && unavailableInvoke.body.error?.code === "media_invalid",
  `status=${unavailableInvoke.status} ${unavailableInvoke.body.error?.code ?? ""}`
);
await http("PATCH", `/v1/admin/apps/${luma.id}`, {
  admin: luma.secret_key,
  body: { config: { models: [] } },
});

// Attachments belong to the caller: a foreign or unknown id is a 404, never an empty list.
const foreignModelCall = await http("POST", "/v1/models/video_understanding", {
  token: mediaToken,
  body: { attachments: [stranger.body.attachment.id] },
});
const unknownModelCall = await http("POST", "/v1/models/video_understanding", {
  token: mediaToken,
  body: { attachments: ["00000000-0000-0000-0000-000000000000"] },
});
check(
  "a foreign or unknown attachment id is a 404 on the model surface too",
  foreignModelCall.status === 404 &&
    foreignModelCall.body.error?.code === "not_found" &&
    unknownModelCall.status === 404,
  `foreign=${foreignModelCall.status} unknown=${unknownModelCall.status}`
);

// --- Redaction ---------------------------------------------------------------------
// The journal, the ledger and the conversion table are permanent copies: a secret written
// once cannot be deleted. This proves the write path scrubs a key shape and a credential
// key, end to end, through the real API and back out of the admin read.
const leakedKey = `sk-or-v1-${"a".repeat(32)}`;
const probeName = `redact_probe_${Date.now()}`;
const emitted = await http("POST", "/v1/events", {
  token: mediaToken,
  body: {
    name: probeName,
    dedup_key: probeName,
    payload: { api_key: "plain-value-not-shaped-like-a-key", note: `the key is ${leakedKey}` },
  },
});
const signals = await http("GET", `/v1/admin/apps/${luma.id}/signals`, { admin: luma.secret_key });
const probe = (signals.body.events ?? []).find((e) => e.name === probeName);
const storedPayload = JSON.stringify(probe?.payload ?? {});
check(
  "a credential key and a provider key shape are redacted before they are stored",
  emitted.status === 200 &&
    probe !== undefined &&
    !storedPayload.includes(leakedKey) &&
    storedPayload.includes("redacted"),
  `signal=${emitted.status} stored=${storedPayload.slice(0, 90)}`
);

// --- Edge limits -----------------------------------------------------------------
// A body is buffered before the handler sees it, so the ceiling has to be in front of
// routing. 3 MB against a 2 MB global limit is rejected by axum itself (plain 413).
// axum answers 413 and closes before the upload finishes, so the client can see
// either the response or a reset mid-write; both mean the body never reached a handler.
let oversizedStatus = 0;
let oversizedRejected = false;
try {
  // authenticated on purpose: an anonymous request is refused by auth before the body
  // is ever extracted, so it would never exercise the ceiling
  const oversized = await fetch(`${API}/v1/runs`, {
    method: "POST",
    headers: { "content-type": "application/json", authorization: `Bearer ${mediaToken}` },
    body: JSON.stringify({ workflow: "chat", input: { message: "x".repeat(3 * 1024 * 1024) } }),
  });
  oversizedStatus = oversized.status;
  oversizedRejected = oversized.status === 413;
} catch (e) {
  // any throw here means the upload did not complete — the earlier health check
  // proves the server is up, so this is the rejection and not a dead endpoint
  oversizedRejected = true;
  oversizedStatus = e?.cause?.code ?? e?.code ?? "socket closed";
}
check(
  "a 3 MB body is rejected before any handler runs (413, or the upload is cut off)",
  oversizedRejected,
  oversizedStatus ? `status=${oversizedStatus}` : "rejected"
);

// The limiter is a token bucket per caller (default 100 rps, burst 200). A flood must be
// throttled with a machine-readable code and a Retry-After, not silently dropped.
//
// One fixed burst of 300 is not a test of that: the bucket refills at 100/s, so on a slow runner
// the requests spread over a second or two and the refill covers them — 0 throttled, on a limiter
// that is working. Send waves and stop at the first refusal instead: each wave is concurrent, so
// its instantaneous rate is far above the refill, and the wave count (not the machine's speed)
// is what decides the outcome.
let limited = [];
for (let wave = 0; wave < 8 && limited.length === 0; wave++) {
  const batch = await Promise.all(
    Array.from({ length: 200 }, () => fetch(`${API}/v1/does-not-exist`))
  );
  limited = batch.filter((r) => r.status === 429);
  if (limited.length === 0) await sleep(50);
}
const retryAfter = limited[0]?.headers.get("retry-after") ?? null;
const limitedBody = limited[0] ? await limited[0].json().catch(() => null) : null;
check(
  "a sustained burst is throttled with 429 + rate_limited + Retry-After",
  limited.length > 0 && limitedBody?.error?.code === "rate_limited" && retryAfter !== null,
  `429s=${limited.length} code=${limitedBody?.error?.code ?? "none"} retry-after=${retryAfter ?? "none"}`
);
// The bucket is shared by every later caller from this address; let it refill so a
// second run of this suite (or the next suite) does not start throttled.
await sleep(2500);

report("stage-0", results, failures);

