#!/usr/bin/env node
/**
 * Lifecycle suite — operator off-switch, artifact retention prune, and full app erase
 * (rows + stored blobs), against a throwaway harness + database on its own port.
 *
 *   node e2e/lifecycle.mjs
 */
import "./env.mjs";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { spawn, spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { report } from "./report.mjs";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const BIN = path.join(ROOT, "target/debug/harness");
const ADMIN_KEY = process.env.ADMIN_KEY ?? "";
const DB_NAME = "app_harness_lifecycle";
const PORT = Number(process.env.LIFECYCLE_PORT ?? 18094);
const API = `http://127.0.0.1:${PORT}`;
const APP_SLUG = `lifecycle-${Date.now().toString(36).slice(-6)}`;
const PNG_B64 =
  "iVBORw0KGgoAAAANSUhEUgAAAAgAAAAICAIAAABLbSncAAAAJUlEQVR42mNgYGBQUFBwcHBISEhoaGhYsGDBgQMHHjx4wDC0JABYmVQBndcjhQAAAABJRU5ErkJggg==";

const results = [];
let failures = 0;
function check(name, ok, detail = "") {
  results.push({ name, ok, detail });
  if (!ok) failures++;
  console.log(`${ok ? "\x1b[32m✓\x1b[0m" : "\x1b[31m✗\x1b[0m"} ${name}${detail ? `  \x1b[2m${detail}\x1b[0m` : ""}`);
}

if (!ADMIN_KEY || !process.env.DATABASE_URL || !process.env.DATABASE_ADMIN_URL) {
  console.error("ADMIN_KEY, DATABASE_URL and DATABASE_ADMIN_URL are required");
  process.exit(2);
}
const appUrl = process.env.DATABASE_URL.replace(/\/[^/]+$/, `/${DB_NAME}`);
const adminUrl = process.env.DATABASE_ADMIN_URL.replace(/\/[^/]+$/, `/${DB_NAME}`);
const adminRoot = process.env.DATABASE_ADMIN_URL.replace(/\/[^/]+$/, "/postgres");

function psql(url, sql) {
  const out = spawnSync("psql", [url, "-v", "ON_ERROR_STOP=1", "-tAc", sql], { encoding: "utf8" });
  if (out.status !== 0) throw new Error(`psql failed: ${out.stderr}`);
  return out.stdout.trim();
}
function walk(dir) {
  const out = [];
  if (!fs.existsSync(dir)) return out;
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const p = path.join(dir, entry.name);
    if (entry.isDirectory()) out.push(...walk(p));
    else out.push(p);
  }
  return out;
}

psql(adminRoot, `drop database if exists ${DB_NAME} with (force)`);
psql(adminRoot, `create database ${DB_NAME} owner harness_app`);
const tempDir = fs.mkdtempSync(path.join(os.tmpdir(), "harness-lifecycle-"));
const env = { ...process.env };
for (const k of ["S3_ENDPOINT", "S3_BUCKET", "S3_ACCESS_KEY", "S3_SECRET_KEY", "S3_PUBLIC_ENDPOINT"]) delete env[k];
Object.assign(env, {
  DATABASE_URL: appUrl,
  DATABASE_ADMIN_URL: adminUrl,
  BIND_ADDR: `127.0.0.1:${PORT}`,
  PUBLIC_BASE_URL: API,
  APP_ENV: "dev",
  S3_ENDPOINT: "",
  S3_PUBLIC_ENDPOINT: "",
  ADMIN_KEY,
  HARNESS_MASTER_KEY: process.env.HARNESS_MASTER_KEY,
  HARNESS_KEY_MODE: "test",
  HARNESS_DATA_DIR: tempDir,
  LLM_PROVIDER: "mock",
  MEDIA_PROVIDER: "mock",
  RUST_LOG: "harness=warn",
});
const migrated = spawnSync(BIN, ["migrate"], { env, encoding: "utf8" });
if (migrated.status !== 0) {
  console.error("migrate failed:", migrated.stderr);
  process.exit(1);
}
const child = spawn(BIN, ["serve", "--with-worker"], { env, stdio: ["ignore", "pipe", "pipe"] });
let log = "";
child.stdout.on("data", (d) => (log += d));
child.stderr.on("data", (d) => (log += d));

async function call(method, url, { admin, secret, bearer, body } = {}) {
  const headers = { "content-type": "application/json" };
  if (admin) headers["x-admin-key"] = admin;
  if (secret) headers["x-secret-key"] = secret;
  if (bearer) headers.authorization = `Bearer ${bearer}`;
  const res = await fetch(url, { method, headers, body: body ? JSON.stringify(body) : undefined });
  const text = await res.text();
  let json = null;
  try {
    json = JSON.parse(text);
  } catch {}
  return { status: res.status, json, text };
}
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
async function until(fn, { timeout = 20_000, interval = 150, label = "condition" } = {}) {
  const started = Date.now();
  while (Date.now() - started < timeout) {
    const v = await fn();
    if (v) return v;
    await sleep(interval);
  }
  throw new Error(`timeout waiting for ${label}`);
}
const upload = (jwt) =>
  call("POST", `${API}/v1/attachments`, {
    bearer: jwt,
    body: { data: PNG_B64, mime: "image/png", modality: "image", name: "swatch.png" },
  });

try {
  for (let i = 0; i < 100; i++) {
    try {
      const h = await call("GET", `${API}/v1/health`);
      if (h.status === 200 && h.json?.ok) break;
    } catch {}
    await sleep(100);
    if (i === 99) throw new Error(`harness did not start:\n${log.slice(-2000)}`);
  }

  const created = await call("POST", `${API}/v1/admin/apps`, {
    admin: ADMIN_KEY,
    body: { name: "Lifecycle", slug: APP_SLUG, config: {} },
  });
  if (created.status !== 200) throw new Error(`create app failed: ${created.status} ${created.text}`);
  const app = created.json;
  const pk = app.publishable_key;
  const sk = app.secret_key;
  const sess = await call("POST", `${API}/v1/session`, {
    body: { app_key: pk, external_user_id: "life-user" },
  });
  const jwt = sess.json?.token;

  // Seed two artifacts + a completed chat run.
  const up1 = await upload(jwt);
  const up2 = await upload(jwt);
  const run = await call("POST", `${API}/v1/runs`, {
    bearer: jwt,
    body: { workflow: "chat", input: { message: "hello lifecycle" } },
  });
  const runDone = await until(
    async () => {
      const r = await call("GET", `${API}/v1/runs/${run.json.run_id}`, { bearer: jwt });
      return r.json?.run?.status === "completed" ? r.json : null;
    },
    { label: "seed chat run" }
  );
  check(
    "seed data exists (two attachments + a completed run)",
    up1.status === 201 && up2.status === 201 && runDone?.run?.status === "completed",
    `up1=${up1.status} up2=${up2.status} run=${runDone?.run?.status}`
  );
  const blobFiles = walk(tempDir).filter((p) => p.includes(app.id));
  check("attachment blobs are on disk under the app id", blobFiles.length >= 2, `files=${blobFiles.length}`);

  // ── disable / enable ─────────────────────────────────────────────────────
  const disableNoAdmin = await call("POST", `${API}/v1/admin/apps/${app.id}/disable`, { secret: sk });
  check("disable requires the operator admin key", disableNoAdmin.status === 401, `status=${disableNoAdmin.status}`);

  const disabled = await call("POST", `${API}/v1/admin/apps/${app.id}/disable`, { admin: ADMIN_KEY });
  check(
    "disable returns the app as disabled",
    disabled.status === 200 && disabled.json?.disabled === true,
    `status=${disabled.status}`
  );

  const blocked = await Promise.all([
    call("GET", `${API}/v1/models`, { bearer: sk }),
    call("POST", `${API}/v1/chat/completions`, {
      bearer: sk,
      body: { messages: [{ role: "user", content: "hi" }] },
    }),
    call("POST", `${API}/v1/session`, { body: { app_key: pk, external_user_id: "life-user" } }),
    call("GET", `${API}/v1/runs/${run.json.run_id}`, { bearer: jwt }),
    call("GET", `${API}/v1/usage`, { bearer: jwt }),
    cancelUpload(),
  ]);
  async function cancelUpload() {
    return upload(jwt);
  }
  check(
    "while disabled, every customer path answers 403 app_disabled (sk_, pk_, JWT)",
    blocked.every((r) => r.status === 403 && r.json?.error?.code === "app_disabled"),
    blocked.map((r) => `${r.status}:${r.json?.error?.code}`).join(" ")
  );

  const enabled = await call("POST", `${API}/v1/admin/apps/${app.id}/enable`, { admin: ADMIN_KEY });
  check("enable lifts the suspension", enabled.status === 200 && enabled.json?.disabled === false);

  const oldJwt = await call("GET", `${API}/v1/runs/${run.json.run_id}`, { bearer: jwt });
  const skAfter = await call("GET", `${API}/v1/models`, { bearer: sk });
  const freshSess = await call("POST", `${API}/v1/session`, {
    body: { app_key: pk, external_user_id: "life-user" },
  });
  check(
    "after enable: old session tokens stay revoked, keys work, a fresh session works",
    oldJwt.status === 401 &&
      skAfter.status === 200 &&
      freshSess.status === 200 &&
      Boolean(freshSess.json?.token),
    `oldJwt=${oldJwt.status} sk=${skAfter.status} session=${freshSess.status}`
  );
  const jwt2 = freshSess.json?.token;

  // ── artifact retention prune ─────────────────────────────────────────────
  // Backdate both attachments (and the pre-existing run artifact) by 2 days.
  psql(adminUrl, `update artifacts set created_at = now() - interval '2 days' where app_id = '${app.id}'`);
  const dry = await call("POST", `${API}/v1/admin/apps/${app.id}/prune-artifacts`, {
    admin: ADMIN_KEY,
    body: { older_than_days: 1, dry_run: true },
  });
  const stillThere = await fetch(up1.json.url).then((r) => r.status);
  check(
    "prune dry-run counts old artifacts without deleting rows or blobs",
    dry.status === 200 &&
      dry.json?.dry_run === true &&
      dry.json?.artifacts >= 2 &&
      dry.json?.bytes > 0 &&
      stillThere === 200,
    `artifacts=${dry.json?.artifacts} bytes=${dry.json?.bytes} oldUrl=${stillThere}`
  );

  const prune = await call("POST", `${API}/v1/admin/apps/${app.id}/prune-artifacts`, {
    admin: ADMIN_KEY,
    body: { older_than_days: 1 },
  });
  const afterPruneUrl = await fetch(up1.json.url).then((r) => r.status);
  const remainingFiles = walk(tempDir).filter((p) => p.includes(app.id));
  check(
    "prune deletes the rows and their blobs, and signed URLs stop resolving",
    prune.status === 200 &&
      prune.json?.pruned >= 2 &&
      prune.json?.blob_errors === 0 &&
      afterPruneUrl === 404 &&
      remainingFiles.length === 0,
    `pruned=${prune.json?.pruned} blobs=${prune.json?.blobs_deleted} url=${afterPruneUrl} filesLeft=${remainingFiles.length}`
  );

  // ── erase app + remaining blobs ──────────────────────────────────────────
  const freshUp = await upload(jwt2);
  check("a fresh attachment exists before erase", freshUp.status === 201, `status=${freshUp.status}`);
  const badConfirm = await call(
    "DELETE",
    `${API}/v1/admin/apps/${app.id}?confirm=wrong-slug`,
    { admin: ADMIN_KEY },
  );
  const deleted = await call(
    "DELETE",
    `${API}/v1/admin/apps/${app.id}?confirm=${APP_SLUG}`,
    { admin: ADMIN_KEY },
  );
  const appsLeft = psql(adminUrl, `select count(*) from apps where id = '${app.id}'`);
  const filesAfterDelete = walk(tempDir).filter((p) => p.includes(app.id));
  const goneUrl = await fetch(freshUp.json.url).then((r) => r.status);
  check(
    "delete-app erases rows and blobs (confirm required, blobs_deleted counted)",
    badConfirm.status === 400 &&
      deleted.status === 200 &&
      deleted.json?.deleted === true &&
      deleted.json?.blobs_deleted >= 1 &&
      deleted.json?.blob_errors === 0 &&
      appsLeft === "0" &&
      filesAfterDelete.length === 0 &&
      goneUrl === 404,
    `bad=${badConfirm.status} del=${deleted.status} blobs=${deleted.json?.blobs_deleted} appsLeft=${appsLeft} filesLeft=${filesAfterDelete.length} url=${goneUrl}`
  );
  const afterErase = await call("GET", `${API}/v1/models`, { bearer: sk });
  check("the erased app's key no longer resolves", afterErase.status === 401, `status=${afterErase.status}`);
} catch (err) {
  check("suite ran to completion", false, String(err));
} finally {
  child.kill("SIGTERM");
  await sleep(200);
  try {
    psql(adminRoot, `drop database if exists ${DB_NAME} with (force)`);
  } catch {}
  fs.rmSync(tempDir, { recursive: true, force: true });
}

report("lifecycle", results, failures);
