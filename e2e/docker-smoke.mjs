#!/usr/bin/env node
/**
 * Smoke test for the containerised stack (`docker compose up`).
 *
 * Same claims as the acceptance suite, but exercised across container
 * boundaries: floci's S3 instead of MinIO, and a worker container that is killed
 * and restarted rather than a host process.
 *
 *   node e2e/docker-smoke.mjs
 */
import { execSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { LeftspinClient } from "../packages/client-ts/dist/index.js";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const API = process.env.HARNESS_API ?? "http://localhost:8080";
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

let failures = 0;
const check = (name, ok, detail = "") => {
  if (!ok) failures++;
  console.log(`${ok ? "\x1b[32m✓\x1b[0m" : "\x1b[31m✗\x1b[0m"} ${name}${detail ? `  \x1b[2m${detail}\x1b[0m` : ""}`);
};

async function until(fn, { timeout = 90_000, label = "condition" } = {}) {
  const start = Date.now();
  while (Date.now() - start < timeout) {
    const v = await fn();
    if (v) return v;
    await sleep(300);
  }
  throw new Error(`timeout: ${label}`);
}

execSync(`docker compose exec -T api cat /app/.data/demo-apps.json > ${path.join(ROOT, ".data", "demo-apps-docker.json")}`, {
  cwd: ROOT,
  shell: "/bin/bash",
});
const apps = JSON.parse(fs.readFileSync(path.join(ROOT, ".data/demo-apps-docker.json"), "utf8"));
const luma = apps.apps.find((a) => a.slug === "luma-studio");
const api = new LeftspinClient({ baseUrl: API, appKey: luma.app_key });

const health = await (await fetch(`${API}/v1/health`)).json();
check("containerised api is healthy", health.ok && health.db);
check("artifacts go to the S3 API (floci)", health.blob_backend === "s3", health.blob_backend);

const s = await api.session(`docker-${Date.now().toString(36)}`);
let text = "";
let firstTokenMs = null;
const t0 = Date.now();
for await (const ev of s.chat("say something short", { signal: AbortSignal.timeout(60_000) })) {
  if (ev.type === "token" && ev.data?.delta) {
    if (firstTokenMs === null) firstTokenMs = Date.now() - t0;
    text += ev.data.delta;
  }
}
check("chat streams across container boundaries", !!firstTokenMs && text.length > 20, `${firstTokenMs}ms, ${text.length} chars`);

// durable job, then kill the worker container mid-render
const job = await s.createRun("studio_job", { prompt: "container drill poster" });
await until(async () => (await s.getRun(job.runId)).steps.some((x) => x.name === "generate" && x.status === "started"), {
  label: "generate to start",
});
execSync("docker compose kill worker", { cwd: ROOT, stdio: "ignore" });
const afterKill = await s.getRun(job.runId);
check("worker container killed mid-job", !["completed", "failed", "canceled"].includes(afterKill.run.status), afterKill.run.status);

execSync("docker compose start worker", { cwd: ROOT, stdio: "ignore" });
const resumed = await until(async () => {
  const d = await s.getRun(job.runId);
  return d.run.status === "waiting" ? d : null;
}, { label: "resume after container restart" });
const plan = resumed.steps.find((x) => x.name === "plan");
check("job resumed without replaying journaled work", plan?.attempt === 1, `plan attempt=${plan?.attempt}`);

const pending = resumed.approvals.find((a) => a.status === "pending");
await s.approve(job.runId, pending.id, "approve");
const done = await until(async () => {
  const d = await s.getRun(job.runId);
  return d.run.status === "completed" ? d : null;
}, { label: "completion" });
check("approved side effect applied exactly once", done.sideEffects.length === 1, `${done.sideEffects.length} side effect`);

const img = await fetch(done.run.output.images[0].url);
check("artifact served back out of floci S3", img.ok && img.headers.get("content-type").startsWith("image/"), `${img.status} ${img.headers.get("content-length")}B`);

const ledger = await s.ledger({ verify: true });
check("ledger chain verifies in the container DB", ledger.verification?.valid === true, `${ledger.verification?.checked} links`);

// conversion signals must cross the container network to the sink exactly once
const dedupKey = `docker:first_purchase:${Date.now().toString(36)}`;
await s.emitEvent("first_purchase", { value: 4.99 }, dedupKey);
await s.emitEvent("first_purchase", { value: 4.99 }, dedupKey);
const delivered = await until(async () => {
  const res = await fetch("http://127.0.0.1:8099/events");
  const body = await res.json();
  const hits = body.events.filter((e) => e.eventId === dedupKey);
  return hits.length === 1 ? hits : null;
}, { timeout: 40_000, label: "signal delivery to the sink container" });
check("conversion event delivered to the sink container exactly once", delivered.length === 1, dedupKey);

console.log(`\n${failures === 0 ? "\x1b[32mPASS\x1b[0m" : "\x1b[31mFAIL\x1b[0m"} — docker smoke\n`);
process.exit(failures === 0 ? 0 : 1);
