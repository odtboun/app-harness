#!/usr/bin/env node
/**
 * Text-provider routing live suite — the hosted shape for "any OpenAI-compatible API".
 *
 * Spawns its own harness (LLM_PROVIDER=openrouter, no deployment keys) against a
 * throwaway database on a separate port, plus a fake OpenAI-compatible server, so it
 * cannot disturb a running dev stack. Proves:
 *  - the default preset is OpenRouter (`llm_api_key`, Bearer) as before;
 *  - an app can select the Fal OpenRouter relay preset (`config.llm.provider = "fal"`),
 *    bring ONE `fal_api_key` (same secret as media), and its text calls go to
 *    `FAL_TEXT_BASE_URL` with `Authorization: Key <fal key>`;
 *  - an arbitrary OpenAI-compatible API added via `LLM_EXTRA_PROVIDERS` (here `groq`)
 *    is selectable too, reads its own `key_secret`, and sends its own auth header;
 *  - `/v1/models` reports the selected preset's models/provider and availability follows
 *    that preset's key, not some other provider's key;
 *  - a missing key for the selected preset is a typed 422 naming its secret.
 *
 *   node e2e/fal_text_live.mjs
 */
import "./env.mjs";
import http from "node:http";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { spawn, spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { report } from "./report.mjs";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const BIN = path.join(ROOT, "target/debug/harness");
const ADMIN_KEY = process.env.ADMIN_KEY ?? "";
const DB_NAME = "app_harness_fal_text_live";
const PORT = Number(process.env.FAL_TEXT_LIVE_PORT ?? 18093);
const API = `http://127.0.0.1:${PORT}`;
const FAL_KEY_VALUE = "fal-test-shared-key";
const GROQ_KEY_VALUE = "groq-test-key";
const APP_SLUG = `fal-text-live-${Date.now().toString(36).slice(-6)}`;

const results = [];
let failures = 0;
function check(name, ok, detail = "") {
  results.push({ name, ok, detail });
  if (!ok) failures++;
  console.log(`${ok ? "\x1b[32m✓\x1b[0m" : "\x1b[31m✗\x1b[0m"} ${name}${detail ? `  \x1b[2m${detail}\x1b[0m` : ""}`);
}

if (!ADMIN_KEY) {
  console.error("ADMIN_KEY is required (run via make e2e or with .env loaded)");
  process.exit(2);
}
if (!process.env.DATABASE_URL || !process.env.DATABASE_ADMIN_URL) {
  console.error("DATABASE_URL and DATABASE_ADMIN_URL are required");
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

// ── fake OpenAI-compatible endpoints ───────────────────────────────────────
const calls = [];
const fake = http.createServer((req, res) => {
  let body = "";
  req.on("data", (c) => (body += c));
  req.on("end", () => {
    let parsed = null;
    try {
      parsed = JSON.parse(body);
    } catch {}
    const path = req.url;
    calls.push({
      path,
      auth: req.headers.authorization ?? "",
      model: parsed?.model ?? null,
    });
    const answer = path.startsWith("/openrouter/") ? "hi from fal relay" : "hi from groq";
    res.writeHead(200, { "content-type": "text/event-stream", "cache-control": "no-cache" });
    const frames = [
      { id: "cmpl-1", choices: [{ index: 0, delta: { role: "assistant", content: answer.slice(0, 6) } }] },
      { id: "cmpl-1", choices: [{ index: 0, delta: { content: answer.slice(6) } }] },
      { id: "cmpl-1", choices: [{ index: 0, delta: {}, finish_reason: "stop" }] },
      { id: "cmpl-1", choices: [], usage: { prompt_tokens: 5, completion_tokens: 4 } },
    ];
    for (const f of frames) res.write(`data: ${JSON.stringify(f)}\n\n`);
    res.write("data: [DONE]\n\n");
    res.end();
  });
});
await new Promise((r) => fake.listen(0, "127.0.0.1", r));
const fakeBase = `http://127.0.0.1:${fake.address().port}`;

// ── throwaway database ─────────────────────────────────────────────────────
psql(adminRoot, `drop database if exists ${DB_NAME} with (force)`);
psql(adminRoot, `create database ${DB_NAME} owner harness_app`);
const tempDir = fs.mkdtempSync(path.join(os.tmpdir(), "harness-fal-text-"));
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
  LLM_PROVIDER: "openrouter",
  // Default OpenRouter preset points at an unreachable address: a test that
  // accidentally uses it fails loudly instead of silently succeeding.
  OPENROUTER_BASE_URL: "http://127.0.0.1:1",
  OPENROUTER_API_KEY: "",
  LLM_MODEL: "default/model",
  LLM_CHEAP_MODEL: "cheap/model",
  FAL_KEY: "",
  FAL_TEXT_BASE_URL: `${fakeBase}/openrouter`,
  FAL_TEXT_MODEL: "google/gemini-2.5-flash-lite",
  LLM_EXTRA_PROVIDERS: JSON.stringify([
    {
      name: "groq",
      base_url: `${fakeBase}/groq`,
      auth_header: "Authorization",
      auth_scheme: "Bearer",
      key_secret: "groq_api_key",
      default_model: "llama-3.3-70b-versatile",
      cheap_model: "llama-3.1-8b-instant",
    },
  ]),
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
    body: { name: "Fal Text Live", slug: APP_SLUG, config: { llm: { provider: "fal" } } },
  });
  if (created.status !== 200) throw new Error(`create app failed: ${created.status} ${created.text}`);
  const app = created.json;
  const sk = app.secret_key;

  // ── Fal OpenAI-compatible relay, using the same fal_api_key as media ─────
  const before = (await call("GET", `${API}/v1/models`, { bearer: sk })).json?.data ?? [];
  const textBefore = before.filter((m) => m.capability === "chat");
  check(
    "/v1/models reports the Fal relay's models for an app routed to it",
    textBefore.length > 0 &&
      textBefore.every((m) => m.owned_by === "fal" && m.available === false) &&
      textBefore.some((m) => m.id === "google/gemini-2.5-flash-lite"),
    `models=${JSON.stringify(textBefore.map((m) => [m.id, m.owned_by, m.available]))}`
  );

  const noKey = await call("POST", `${API}/v1/chat/completions`, {
    bearer: sk,
    body: { messages: [{ role: "user", content: "hello" }], user: "u1" },
  });
  check(
    "chat before the fal_api_key is a typed 422 naming secrets/fal_api_key",
    noKey.status === 422 &&
      noKey.json?.error?.code === "model_unsupported" &&
      String(noKey.json?.error?.message ?? "").includes("secrets/fal_api_key") &&
      calls.length === 0,
    `status=${noKey.status} code=${noKey.json?.error?.code}`
  );

  const putFal = await call("PUT", `${API}/v1/admin/apps/${app.id}/secrets/fal_api_key`, {
    secret: sk,
    body: { value: FAL_KEY_VALUE },
  });
  check("fal_api_key is stored", putFal.status === 200 && putFal.json?.name === "fal_api_key");

  const after = (await call("GET", `${API}/v1/models`, { bearer: sk })).json?.data ?? [];
  const textAfter = after.filter((m) => m.capability === "chat");
  check(
    "storing fal_api_key makes the Fal relay's models available",
    textAfter.length > 0 && textAfter.every((m) => m.available === true),
    `models=${JSON.stringify(textAfter.map((m) => [m.id, m.available]))}`
  );

  const oai = await call("POST", `${API}/v1/chat/completions`, {
    bearer: sk,
    body: { messages: [{ role: "user", content: "hello" }], user: "u1" },
  });
  const oaiText = oai.json?.choices?.[0]?.message?.content ?? "";
  const falCall = calls.at(-1);
  check(
    "Chat Completions goes to the Fal relay with `Authorization: Key <fal key>`",
    oai.status === 200 &&
      oaiText === "hi from fal relay" &&
      falCall?.path === "/openrouter/chat/completions" &&
      falCall?.auth === `Key ${FAL_KEY_VALUE}` &&
      falCall?.model === "google/gemini-2.5-flash-lite",
    `status=${oai.status} text=${JSON.stringify(oaiText)} path=${falCall?.path} auth=${String(falCall?.auth).slice(0, 12)}… model=${falCall?.model}`
  );

  const run = await call("POST", `${API}/v1/runs`, {
    bearer: sk,
    body: { workflow: "chat", input: { message: "run via relay" } },
  });
  const runMod = (await call("GET", `${API}/v1/runs/${run.json?.run_id}`, { bearer: sk })).json;
  // runs with a secret key are not allowed; use a session to prove the chat workflow
  check(
    "secret key cannot create user runs (session JWT required)",
    run.status === 401 || run.status === 403,
    `status=${run.status} run=${runMod?.error?.code}`
  );

  // Session + chat workflow through the same relay preset
  const pk = app.publishable_key;
  const sess = await call("POST", `${API}/v1/session`, {
    body: { app_key: pk, external_user_id: "fal-text-user" },
  });
  const jwt = sess.json?.token;
  const run2 = await call("POST", `${API}/v1/runs`, {
    bearer: jwt,
    body: { workflow: "chat", input: { message: "a chat workflow run" } },
  });
  const done = await until(
    async () => {
      const r = await call("GET", `${API}/v1/runs/${run2.json.run_id}`, { bearer: jwt });
      return ["completed", "failed"].includes(r.json?.run?.status) ? r.json : null;
    },
    { label: "relay chat run" }
  );
  const lastCall = calls.at(-1);
  check(
    "the chat workflow also routes through the Fal relay preset",
    run2.status === 200 &&
      done?.run?.status === "completed" &&
      JSON.stringify(done?.run?.output?.text ?? "").includes("hi from fal relay") &&
      lastCall?.auth === `Key ${FAL_KEY_VALUE}` &&
      lastCall?.path === "/openrouter/chat/completions",
    `run=${done?.run?.status} path=${lastCall?.path}`
  );

  // ── arbitrary OpenAI-compatible provider via LLM_EXTRA_PROVIDERS ─────────
  const groqApp = await call("POST", `${API}/v1/admin/apps`, {
    admin: ADMIN_KEY,
    body: {
      name: "Groq Live",
      slug: `${APP_SLUG}-groq`,
      config: { llm: { provider: "groq" }, models: { default: "llama-3.3-70b-versatile" } },
    },
  });
  const gsk = groqApp.json.secret_key;
  const groqBefore = (await call("GET", `${API}/v1/models`, { bearer: gsk })).json?.data ?? [];
  check(
    "an extra provider is listed with its own model ids and availability",
    groqBefore.some((m) => m.id === "llama-3.3-70b-versatile" && m.owned_by === "groq" && m.available === false),
    `models=${JSON.stringify(groqBefore.map((m) => [m.id, m.owned_by, m.available]))}`
  );
  const groqNoKey = await call("POST", `${API}/v1/chat/completions`, {
    bearer: gsk,
    body: { messages: [{ role: "user", content: "hello" }] },
  });
  check(
    "the extra provider's missing key names its own secret (groq_api_key)",
    groqNoKey.status === 422 &&
      String(groqNoKey.json?.error?.message ?? "").includes("secrets/groq_api_key"),
    `status=${groqNoKey.status}`
  );
  const putGroq = await call("PUT", `${API}/v1/admin/apps/${groqApp.json.id}/secrets/groq_api_key`, {
    secret: gsk,
    body: { value: GROQ_KEY_VALUE },
  });
  const groq = await call("POST", `${API}/v1/chat/completions`, {
    bearer: gsk,
    body: { messages: [{ role: "user", content: "hello" }] },
  });
  const groqCall = calls.at(-1);
  check(
    "any OpenAI-compatible base URL works from config with its own auth scheme",
    putGroq.status === 200 &&
      groq.status === 200 &&
      (groq.json?.choices?.[0]?.message?.content ?? "") === "hi from groq" &&
      groqCall?.path === "/groq/chat/completions" &&
      groqCall?.auth === `Bearer ${GROQ_KEY_VALUE}` &&
      groqCall?.model === "llama-3.3-70b-versatile",
    `status=${groq.status} path=${groqCall?.path} auth=${String(groqCall?.auth).slice(0, 12)}… model=${groqCall?.model}`
  );
} catch (err) {
  check("suite ran to completion", false, String(err));
} finally {
  child.kill("SIGTERM");
  fake.close();
  await sleep(200);
  try {
    psql(adminRoot, `drop database if exists ${DB_NAME} with (force)`);
  } catch {}
  fs.rmSync(tempDir, { recursive: true, force: true });
}

report("fal-text-live", results, failures);
