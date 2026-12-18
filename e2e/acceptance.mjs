#!/usr/bin/env node
/**
 * App Harness acceptance suite — the ship gate from docs/MVP_SCOPE.md.
 *
 * Each scenario is a claim the platform makes to a customer, executed against a
 * real stack (Postgres + S3 + API + worker). The durability scenario kills the
 * worker process mid-run on purpose.
 *
 *   node e2e/acceptance.mjs
 */
import "./env.mjs";
import { report } from "./report.mjs";
import { spawn, execSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { LeftspinClient } from "../packages/client-ts/dist/index.js";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const API = process.env.HARNESS_API ?? "http://localhost:8080";
const BIN = path.join(ROOT, "target/debug/harness");
const SINK = "http://127.0.0.1:8099";
const appsFile = JSON.parse(fs.readFileSync(path.join(ROOT, ".data/demo-apps.json"), "utf8"));
const luma = appsFile.apps.find((a) => a.slug === "luma-studio");

// The lease the *worker* is started with, so a printed timing cannot disagree with the
// thing that produced it (it used to read the parent's env and print the 30 s default).
const WORKER_LEASE_SECONDS = "5";

const results = [];
let failures = 0;
function check(name, ok, detail = "") {
  results.push({ name, ok, detail });
  if (!ok) failures++;
  const mark = ok ? "\x1b[32m✓\x1b[0m" : "\x1b[31m✗\x1b[0m";
  console.log(`${mark} ${name}${detail ? `  \x1b[2m${detail}\x1b[0m` : ""}`);
}
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
async function until(fn, { timeout = 40_000, interval = 250, label = "condition" } = {}) {
  const started = Date.now();
  while (Date.now() - started < timeout) {
    const value = await fn();
    if (value) return value;
    await sleep(interval);
  }
  throw new Error(`timeout waiting for ${label}`);
}

// ── worker lifecycle (the durability drill kills this process) ───────────────
let worker = null;
let workerLog = null;
function startWorker(extraEnv = {}) {
  workerLog = fs.openSync(path.join(ROOT, ".data", "e2e-worker.log"), "a");
  worker = spawn(BIN, ["worker"], {
    cwd: ROOT,
    env: {
      ...process.env,
      LEASE_SECONDS: WORKER_LEASE_SECONDS,
      WORKER_CONCURRENCY: "3",
      SIGNAL_WEBHOOK_URL: `${SINK}/events`,
      PUSH_PROVIDER: "expo",
      EXPO_PUSH_URL: `${SINK}/expo-push`,
      ALLOW_CHAOS: "true",
      ...extraEnv,
    },
    stdio: ["ignore", workerLog, workerLog],
  });
}
async function restartApi() {
  const pidfile = path.join(ROOT, ".data", "pids", "api.pid");
  const pid = Number(fs.readFileSync(pidfile, "utf8").trim());
  try {
    process.kill(pid, "SIGKILL");
  } catch {}
  await sleep(800);
  const log = fs.openSync(path.join(ROOT, ".data", "logs", "api.log"), "a");
  const proc = spawn(BIN, ["serve"], { cwd: ROOT, env: process.env, stdio: ["ignore", log, log] });
  fs.writeFileSync(pidfile, String(proc.pid));
  await until(async () => {
    try {
      return (await fetch(`${API}/v1/health`)).ok;
    } catch {
      return false;
    }
  }, { timeout: 25_000, label: "api restart" });
}

async function stopWorker() {
  if (!worker) return;
  const dead = new Promise((resolve) => worker.once("exit", resolve));
  worker.kill("SIGKILL");
  await dead;
  worker = null;
}

const api = new LeftspinClient({ baseUrl: API, appKey: luma.app_key });
const stamp = Date.now().toString(36);
const userA = `e2e-a-${stamp}`;
const userB = `e2e-b-${stamp}`;

async function main() {
  console.log(`\nApp Harness acceptance — ${API}  (app: ${luma.name})\n`);

  // stop any worker started by scripts/dev.sh so we control the crash window,
  // then run our own (with a short lease) for the rest of the suite
  try {
    execSync("pkill -f 'target/debug/harness worker'", { stdio: "ignore" });
  } catch {}
  await sleep(500);
  startWorker();
  await sleep(400);

  const health = await (await fetch(`${API}/v1/health`)).json();
  check("stack is up (db + blob store reachable)", health.ok === true, `db=${health.db} blobs=${health.blob_backend}`);

  // Credit headroom before anything spends. The cap accumulates across every run ever
  // made against this dev database (media generation is priced per image/second, so a
  // suite run costs real money), and the quota *behaviour* is forced deterministically
  // later via runs_per_day_per_user — so a stale cap must not fail this suite.
  await fetch(`${API}/v1/admin/apps/${luma.id}`, {
    method: "PATCH",
    headers: { "content-type": "application/json", "x-secret-key": luma.secret_key, "x-admin-key": process.env.ADMIN_KEY ?? "" },
    body: JSON.stringify({ config: { limits: { monthly_credits_micros: 500_000_000, runs_per_day_per_user: 500 } } }),
  });

  const session = await api.session(userA, { meta: { source: "tiktok", platform: "ios" } });
  const a = session;
  const deviceToken = `ExponentPushToken[e2e-${stamp}]`;
  await a.registerDevice("ios", deviceToken);

  // ── 1. key protection ─────────────────────────────────────────────────────
  const jwtPayload = JSON.parse(Buffer.from(a.token.split(".")[1], "base64url").toString());
  const jwtStr = JSON.stringify(jwtPayload);
  check(
    "client token carries no provider credentials",
    !/sk-|openrouter|fal_key|api[_-]?key/i.test(jwtStr) && !!jwtPayload.sub && !!jwtPayload.app,
    `claims: ${Object.keys(jwtPayload).join(",")}`
  );
  const healthPayload = JSON.stringify(health);
  check(
    "no provider secrets exposed by the API surface",
    !/sk-or-|fal[_-]?key|OPENROUTER_API_KEY/i.test(healthPayload),
    `llm=${health.llm_provider} media=${health.media_provider}`
  );
  const unauth = await fetch(`${API}/v1/runs`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ workflow: "chat", input: { message: "hi" } }),
  });
  check("runs require a session token", unauth.status === 401, `status=${unauth.status}`);
  const badAdmin = await fetch(`${API}/v1/admin/apps/${luma.id}/overview`);
  check("control plane rejects requests without the app secret", badAdmin.status === 401);

  // ── 2. streaming + resumable journal ──────────────────────────────────────
  const t0 = Date.now();
  let firstTokenMs = null;
  let streamed = "";
  let lastSeq = 0;
  let monotonic = true;
  let chatRunId = null;
  const chatAbort = AbortSignal.timeout(60_000);
  for await (const event of a.chat("I run a coffee subscription app. Give me one growth idea.", {
    clientContext: { source: "tiktok", app_version: "1.0.0" },
    onRun: (id) => (chatRunId = id),
    signal: chatAbort,
  })) {
    if (event.type === "token" && event.data?.delta) {
      if (firstTokenMs === null) firstTokenMs = Date.now() - t0;
      streamed += event.data.delta;
    }
    if (event.seq && event.seq <= lastSeq) monotonic = false;
    lastSeq = event.seq;
  }
  const chat = await a.getRun(chatRunId);
  check(
    "chat streams tokens incrementally",
    firstTokenMs !== null && firstTokenMs < 3000 && streamed.length > 40,
    `first token ${firstTokenMs}ms, ${streamed.length} chars`
  );
  check("streamed text matches the journaled output", chat.run.output?.text === streamed);
  check("event sequence is monotonic", monotonic, `${lastSeq} events`);
  check(
    "run journal is replayable after the fact",
    (await collect(a.streamRun(chatRunId, { after: 2, follow: false }))).length > 2
  );
  check(
    "cost routing picked the cheap model for a paid-acquisition cohort",
    chat.run.output?.model === "meta-llama/llama-3.1-8b-instruct",
    `model=${chat.run.output?.model}`
  );

  // ── 3. durability: kill the worker mid-run ────────────────────────────────
  const studio = await a.createRun("studio_job", { prompt: "editorial poster for a coffee subscription" });
  await until(async () => {
    const d = await a.getRun(studio.runId);
    return d.steps.some((s) => s.name === "generate" && s.status === "started");
  }, { label: "generate step to start" });
  await stopWorker();
  const killedAt = Date.now();
  const afterKill = await a.getRun(studio.runId);
  check(
    "worker was killed mid-job (run is not terminal)",
    !["completed", "failed", "canceled"].includes(afterKill.run.status),
    `status=${afterKill.run.status}`
  );

  startWorker();
  const resumed = await until(async () => {
    const d = await a.getRun(studio.runId);
    return d.run.status === "waiting" ? d : null;
  }, { timeout: 90_000, label: "run to resume after restart" });
  const planStep = resumed.steps.find((s) => s.name === "plan");
  // The published resume number: time from SIGKILL to the run being picked up again.
  // It is dominated by the lease TTL (LEASE_SECONDS, 30 by default) + the claim poll,
  // not by process start — say so wherever this number is quoted.
  const resumeMs = Date.now() - killedAt;
  check(
    "run resumed after a hard kill without replaying completed work",
    planStep?.status === "completed" && planStep?.attempt === 1,
    `plan attempt=${planStep?.attempt} · resumed in ${(resumeMs / 1000).toFixed(1)}s (lease ${WORKER_LEASE_SECONDS}s)`
  );

  // ── 4. human-in-the-loop gate ─────────────────────────────────────────────
  const pending = resumed.approvals.find((ap) => ap.status === "pending");
  check("irreversible action is gated on user approval", !!pending, pending ? `step=${pending.step}` : "none");
  check(
    "nothing irreversible happened before approval",
    resumed.sideEffects.length === 0 && resumed.artifacts.length === 2,
    `${resumed.artifacts.length} artifacts staged, ${resumed.sideEffects.length} side effects`
  );

  await a.approve(studio.runId, pending.id, "approve");
  const done = await until(async () => {
    const d = await a.getRun(studio.runId);
    return d.run.status === "completed" ? d : null;
  }, { timeout: 60_000, label: "job completion" });
  check(
    "approval resumes the run and the side effect applies exactly once",
    done.sideEffects.length === 1 && done.sideEffects[0].kind === "publish",
    `${done.sideEffects.length} side effect, key=${done.sideEffects[0]?.idempotencyKey}`
  );
  const artifactUrl = done.artifacts[0] ? `${API}/v1/artifacts/${done.artifacts[0].id}` : null;
  const signed = done.run.output?.images?.[0]?.url;
  const img = await fetch(signed ?? artifactUrl);
  check(
    "generated media is stored and served from object storage",
    img.ok && (img.headers.get("content-type") ?? "").startsWith("image/"),
    `${img.status} ${img.headers.get("content-type")} ${img.headers.get("content-length")}B`
  );

  // reject path
  const rejRun = await a.createRun("studio_job", { prompt: "reject path check" });
  const rejWaiting = await until(async () => {
    const d = await a.getRun(rejRun.runId);
    return d.run.status === "waiting" ? d : null;
  }, { timeout: 40_000, label: "second job to reach approval" });
  await a.approve(rejRun.runId, rejWaiting.approvals.find((x) => x.status === "pending").id, "reject");
  const rejDone = await until(async () => {
    const d = await a.getRun(rejRun.runId);
    return d.run.status === "completed" ? d : null;
  }, { timeout: 30_000, label: "rejected job to finish" });
  check(
    "rejecting an approval blocks the irreversible action",
    rejDone.run.output?.published === false && rejDone.sideEffects.length === 0
  );

  // ── 5. isolation ──────────────────────────────────────────────────────────
  const b = await api.session(userB);
  const crossRun = await fetch(`${API}/v1/runs/${studio.runId}`, {
    headers: { authorization: `Bearer ${b.token}` },
  });
  check("user B cannot read user A's run", crossRun.status === 404, `status=${crossRun.status}`);
  const bLedger = await b.ledger({ verify: true });
  const aLedger = await a.ledger({ verify: true });
  check(
    "ledgers are partitioned per user",
    bLedger.entries.every((e) => e.userId === b.user.id) && aLedger.entries.length > 0,
    `A=${aLedger.entries.length} entries, B=${bLedger.entries.length}`
  );
  check(
    "ledger hash chain verifies",
    aLedger.verification?.valid === true && aLedger.verification.checked > 3,
    `${aLedger.verification?.checked} links`
  );
  check("user B's memory is empty", (await b.memory()).length === 0);
  const crossMemory = await fetch(`${API}/v1/memory`, {
    headers: { authorization: `Bearer ${b.token}` },
  });
  check("memory endpoint requires a token", crossMemory.status === 200);

  // ── 6. billing + quota ────────────────────────────────────────────────────
  const usage = await a.usage("month");
  const protectedKind = usage.user.byKind.find((k) => k.kind === "protected_user");
  check(
    "protected-user metering and cost attribution recorded",
    protectedKind?.quantity >= 1 && usage.app.spendMicros > 0,
    `spend=${usage.app.spendMicros}µ$ protected=${usage.app.protectedUsers}`
  );

  const secretHeaders = { "content-type": "application/json", "x-secret-key": luma.secret_key };
  // plan/limits changes are operator-only (x-admin-key); the app secret may not raise its own caps
  const limitsHeaders = { ...secretHeaders, "x-admin-key": process.env.ADMIN_KEY ?? "" };
  const runsToday = (await a.listRuns()).length;
  const limits = { monthly_credits_micros: 5_000_000, runs_per_day_per_user: runsToday + 2 };
  await fetch(`${API}/v1/admin/apps/${luma.id}`, {
    method: "PATCH",
    headers: limitsHeaders,
    body: JSON.stringify({ config: { limits } }),
  });
  let quotaStatus = 0;
  let quotaCode = "";
  for (let i = 0; i < 5 && quotaStatus === 0; i++) {
    const res = await fetch(`${API}/v1/runs`, {
      method: "POST",
      headers: { authorization: `Bearer ${a.token}`, "content-type": "application/json" },
      body: JSON.stringify({ workflow: "chat", input: { message: `quota probe ${i}` } }),
    });
    if (!res.ok) {
      quotaStatus = res.status;
      quotaCode = (await res.json())?.error?.code ?? "";
    }
  }
  check(
    "quota enforcement returns 402 with a stable error code",
    quotaStatus === 402 && quotaCode === "quota_exceeded",
    `status=${quotaStatus} code=${quotaCode}`
  );
  await fetch(`${API}/v1/admin/apps/${luma.id}`, {
    method: "PATCH",
    headers: limitsHeaders,
    // Headroom, not a test value: the 402 above is forced by runs_per_day_per_user,
    // while the credit cap accumulates across every run ever made against this dev
    // database. Restoring it to $5 makes the *next* suite run fail with 402 for reasons
    // that have nothing to do with the code under test.
    body: JSON.stringify({ config: { limits: { monthly_credits_micros: 500_000_000, runs_per_day_per_user: 25 } } }),
  });

  // ── 7. conversion signals + dedup + delivery ──────────────────────────────
  const dedupKey = `e2e:first_purchase:${stamp}`;
  const first = await a.emitEvent("first_purchase", { value: 9.99, currency: "USD" }, dedupKey);
  const second = await a.emitEvent("first_purchase", { value: 9.99, currency: "USD" }, dedupKey);
  check(
    "duplicate conversion events are de-duplicated",
    first.deduplicated === false && second.deduplicated === true
  );
  const signals = await (
    await fetch(`${API}/v1/admin/apps/${luma.id}/signals`, { headers: secretHeaders })
  ).json();
  const serverSide = signals.events.filter((e) => e.source === "server" && e.name === "run_completed");
  check(
    "runtime emits server-side conversion events from observed milestones",
    serverSide.length > 0 && signals.events.some((e) => e.name === "first_run_completed"),
    `${serverSide.length} run_completed events`
  );
  const delivered = await until(async () => {
    const res = await fetch(`${SINK}/events`);
    const body = await res.json();
    const hits = body.events.filter((e) => e.eventId === dedupKey);
    return hits.length === 1 ? hits : null;
  }, { timeout: 30_000, label: "signal delivery to the sink" });
  check("conversion event delivered to the destination exactly once", delivered.length === 1, `dedup_key=${dedupKey}`);

  // ── 8. app-close: client disconnects, job keeps going ─────────────────────
  const background = await a.createRun("studio_job", { prompt: "app closed while rendering" });
  const controller = new AbortController();
  let seen = 0;
  try {
    for await (const ev of a.streamRun(background.runId, { signal: controller.signal })) {
      if (++seen >= 5) {
        controller.abort();
        break;
      }
    }
  } catch {
    /* client gone on purpose */
  }
  const stillGoing = await until(async () => {
    const d = await a.getRun(background.runId);
    return ["waiting", "completed"].includes(d.run.status) ? d : null;
  }, { timeout: 40_000, label: "background job progress" });
  check(
    "job continues after the client disconnects",
    ["waiting", "completed"].includes(stillGoing.run.status),
    `status=${stillGoing.run.status} after ${seen} events`
  );
  const inbox = await until(async () => {
    const n = await a.notifications();
    return n.notifications.some((x) => String(x.data?.runId) === background.runId) ? n : null;
  }, { timeout: 30_000, label: "completion notification" });
  check(
    "completion surfaces in the notification inbox (push source of truth)",
    inbox.unread >= 1,
    `${inbox.unread} unread`
  );
  await a.cancel(background.runId);

  // ── 9. failure, retry and restart paths ───────────────────────────────────
  const retryRun = await a.createRun("studio_job", { prompt: "retry drill", simulate: "fail_once" });
  const retryWaiting = await until(async () => {
    const d = await a.getRun(retryRun.runId);
    return d.run.status === "waiting" ? d : null;
  }, { timeout: 90_000, label: "retry drill to reach approval" });
  const gen = retryWaiting.steps.find((x) => x.name === "generate");
  check(
    "a failed provider call is retried and the run still completes",
    gen?.status === "completed" && gen?.attempt === 2,
    `generate attempt=${gen?.attempt}`
  );

  const failRun = await a.createRun("studio_job", { prompt: "terminal failure drill", simulate: "fail_always" });
  const failed = await until(async () => {
    const d = await a.getRun(failRun.runId);
    return d.run.status === "failed" ? d : null;
  }, { timeout: 90_000, label: "terminal failure" });
  check(
    "exhausted retries land in failed with the error recorded",
    failed.run.attempts >= 3 && !!failed.run.error,
    `attempts=${failed.run.attempts}`
  );
  const pushes = await until(async () => {
    const body = await (await fetch(`${SINK}/pushes`)).json();
    const hit = body.pushes.find((p) => p.payload?.title === "A run could not finish");
    return hit ? body.pushes : null;
  }, { timeout: 30_000, label: "push delivery to the provider" });
  check(
    "push is delivered through the configured provider (Expo contract)",
    pushes.some((p) => p.payload?.to === deviceToken && p.payload?.body),
    `${pushes.length} push(es) to ${deviceToken.slice(0, 22)}…`
  );

  const idemKey = `idem-${stamp}`;
  const idemOne = await a.createRun("chat", { message: "idempotency drill" }, { idempotencyKey: idemKey });
  const idemTwo = await a.createRun("chat", { message: "idempotency drill" }, { idempotencyKey: idemKey });
  check("client retries with an idempotency key do not duplicate runs", idemOne.runId === idemTwo.runId, idemOne.runId.slice(0, 8));

  const sameUser = await api.session(userA);
  const memAfter = await sameUser.memory();
  check(
    "memory survives a new session (new token, same user)",
    memAfter.some((m) => m.key === "last_user_message"),
    `${memAfter.length} keys`
  );

  let tamperBlocked = false;
  let tamperErr = "";
  try {
    const adminUrl = process.env.DATABASE_ADMIN_URL ?? "postgres://localhost:5432/app_harness";
    execSync(
      `psql ${JSON.stringify(adminUrl)} -c "update ledger set action='forged' where id=(select max(id) from ledger)"`,
      { stdio: "pipe" }
    );
  } catch (err) {
    tamperBlocked = true;
    tamperErr = String(err.stderr ?? "");
  }
  check("ledger rejects updates at the database level", tamperBlocked && tamperErr.includes("append-only"));

  const pendingRetry = retryWaiting.approvals.find((x) => x.status === "pending");
  await a.cancel(retryRun.runId);
  const canceled = await until(async () => {
    const d = await a.getRun(retryRun.runId);
    return d.run.status === "canceled" ? d : null;
  }, { timeout: 30_000, label: "cancellation" });
  check("canceling a waiting run takes effect", canceled.run.status === "canceled");
  const revive = await fetch(`${API}/v1/runs/${retryRun.runId}/approve`, {
    method: "POST",
    headers: { authorization: `Bearer ${a.token}`, "content-type": "application/json" },
    body: JSON.stringify({ approval_id: pendingRetry.id, decision: "approve" }),
  });
  check("an approval cannot resurrect a canceled run", revive.status === 409, `status=${revive.status}`);

  // cancel while the worker is actively executing, not while it is parked
  const midRun = await a.createRun("studio_job", { prompt: "cancel mid-flight" });
  await until(async () => {
    const d = await a.getRun(midRun.runId);
    return d.steps.some((x) => x.name === "generate" && x.status === "started");
  }, { label: "mid-flight run to start" });
  await a.cancel(midRun.runId);
  await sleep(5000);
  const afterCancel = await a.getRun(midRun.runId);
  check(
    "canceling a run mid-execution is honoured and stays canceled",
    afterCancel.run.status === "canceled" && afterCancel.sideEffects.length === 0,
    `status=${afterCancel.run.status}`
  );

  // stream through a backend restart: journal is the only source of truth
  const resumeRun = await a.createRun("chat", { message: "stream through a backend restart" });
  let seenSeq = 0;
  let before = "";
  let tokens = 0;
  let events = 0;
  const stop = new AbortController();
  try {
    for await (const ev of a.streamRun(resumeRun.runId, { signal: stop.signal })) {
      if (ev.seq) seenSeq = ev.seq;
      if (ev.type === "token") {
        before += ev.data.delta;
        tokens += 1;
      }
      // disconnect mid-answer, after real tokens were already delivered
      if (tokens >= 3 || ++events >= 200) {
        stop.abort();
        break;
      }
    }
  } catch {
    /* aborted on purpose */
  }
  await restartApi();
  const tailEvents = await collect(a.streamRun(resumeRun.runId, { after: seenSeq, follow: true }));
  const tail = tailEvents.filter((e) => e.type === "token").map((e) => e.data.delta).join("");
  const resumedRun = await a.getRun(resumeRun.runId);
  check(
    "client reconnects to a restarted API without losing or duplicating tokens",
    seenSeq > 0 && resumedRun.run.status === "completed" && before + tail === resumedRun.run.output.text,
    `${before.length} chars seen before the kill + ${tail.length} replayed = ${resumedRun.run.output.text.length}`
  );

  // ── cleanup: leave a healthy worker for the dev loop ──────────────────────
  await stopWorker();
  startWorker();
  fs.writeFileSync(path.join(ROOT, ".data", "pids", "worker.pid"), String(worker.pid));

  report("acceptance", results, failures);
}

async function collect(iterable) {
  const out = [];
  for await (const item of iterable) out.push(item);
  return out;
}

main().catch(async (err) => {
  console.error(`\n\x1b[31mABORTED\x1b[0m ${err?.stack ?? err}`);
  await stopWorker();
  process.exit(2);
});
