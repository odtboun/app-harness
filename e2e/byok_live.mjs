#!/usr/bin/env node
/**
 * BYOK live test — the hosted shape: a deployment running the real OpenRouter provider
 * with NO deployment key; every app must bring its own `llm_api_key`.
 *
 * Spawns its own harness (`serve --with-worker`) against a throwaway database on a
 * separate port, plus a tiny fake OpenRouter server, so it cannot disturb a running dev
 * stack. Proves:
 *  - with no key stored: /v1/runs (chat) and /v1/chat/completions fail with a typed 422
 *    `model_unsupported` naming the secrets endpoint, and no provider call is made;
 *  - /v1/models reports text models unavailable, then available once the key is stored;
 *  - after storing `llm_api_key` via PUT /v1/admin/apps/{id}/secrets/llm_api_key, chat via
 *    /v1/chat/completions, /v1/runs and POST /v1/models/chat all reach the provider with
 *    `Authorization: Bearer <the customer's key>` and the requested model id;
 *  - deleting the secret closes the door again.
 *
 *   node e2e/byok_live.mjs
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
const DB_NAME = "app_harness_byok_live";
const PORT = Number(process.env.BYOK_LIVE_PORT ?? 18091);
const API = `http://127.0.0.1:${PORT}`;
const CUSTOMER_KEY = "sk-or-v1-test-customer-key";
const APP_SLUG = `byok-live-${Date.now().toString(36).slice(-6)}`;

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

// ── fake OpenRouter ─────────────────────────────────────────────────────────
const calls = [];
const fake = http.createServer((req, res) => {
  let body = "";
  req.on("data", (c) => (body += c));
  req.on("end", () => {
    let parsed = null;
    try {
      parsed = JSON.parse(body);
    } catch {}
    const auth = req.headers.authorization ?? "";
    calls.push({
      path: req.url,
      auth,
      model: parsed?.model ?? null,
      stream: parsed?.stream ?? null,
    });
    if (auth.includes("bad-key")) {
      res.writeHead(401, { "content-type": "application/json" });
      res.end(JSON.stringify({ error: { message: "User not found.", code: 401 } }));
      return;
    }
    res.writeHead(200, { "content-type": "text/event-stream", "cache-control": "no-cache" });
    const frames = [
      { id: "cmpl-1", choices: [{ index: 0, delta: { role: "assistant", content: "Hello " } }] },
      { id: "cmpl-1", choices: [{ index: 0, delta: { content: "from your key" } }] },
      { id: "cmpl-1", choices: [{ index: 0, delta: {}, finish_reason: "stop" }] },
      { id: "cmpl-1", choices: [], usage: { prompt_tokens: 11, completion_tokens: 4 } },
    ];
    for (const f of frames) res.write(`data: ${JSON.stringify(f)}\n\n`);
    res.write("data: [DONE]\n\n");
    res.end();
  });
});
await new Promise((r) => fake.listen(0, "127.0.0.1", r));
const fakePort = fake.address().port;

// ── throwaway database ──────────────────────────────────────────────────────
psql(adminRoot, `drop database if exists ${DB_NAME} with (force)`);
psql(adminRoot, `create database ${DB_NAME} owner harness_app`);
const tempDir = fs.mkdtempSync(path.join(os.tmpdir(), "harness-byok-live-"));
const env = { ...process.env };
// filesystem blobs (no S3 dependency for this isolated instance)
for (const k of ["S3_ENDPOINT", "S3_BUCKET", "S3_ACCESS_KEY", "S3_SECRET_KEY", "S3_PUBLIC_ENDPOINT"]) delete env[k];
Object.assign(env, {
  DATABASE_URL: appUrl,
  DATABASE_ADMIN_URL: adminUrl,
  BIND_ADDR: `127.0.0.1:${PORT}`,
  PUBLIC_BASE_URL: API,
  APP_ENV: "dev",
  // Force the filesystem blob store even if the harness loads the repo .env.
  S3_ENDPOINT: "",
  S3_PUBLIC_ENDPOINT: "",
  ADMIN_KEY,
  HARNESS_MASTER_KEY: process.env.HARNESS_MASTER_KEY,
  HARNESS_KEY_MODE: "test",
  HARNESS_DATA_DIR: tempDir,
  LLM_PROVIDER: "openrouter",
  OPENROUTER_BASE_URL: `http://127.0.0.1:${fakePort}`,
  OPENROUTER_API_KEY: "",
  LLM_MODEL: "test/default-model",
  LLM_CHEAP_MODEL: "test/cheap-model",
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
  return { status: res.status, json, text, headers: res.headers };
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
    body: { name: "BYOK Live", slug: APP_SLUG, config: {} },
  });
  if (created.status !== 200) throw new Error(`create app failed: ${created.status} ${created.text}`);
  const app = created.json;
  const pk = app.publishable_key;
  const sk = app.secret_key;

  const session = await call("POST", `${API}/v1/session`, {
    body: { app_key: pk, external_user_id: "byok-live-user" },
  });
  const jwt = session.json?.token;
  check(
    "session reports the real provider with BYOK (no deployment key)",
    session.status === 200 && session.json?.runtime?.llm_provider === "openrouter" && typeof jwt === "string",
    `provider=${session.json?.runtime?.llm_provider} live_llm=${session.json?.runtime?.live_llm}`
  );

  // ── before any key is stored ─────────────────────────────────────────────
  const modelsBefore = await call("GET", `${API}/v1/models`, { bearer: jwt });
  const textBefore = (modelsBefore.json?.data ?? []).filter((m) => m.capability === "chat");
  check(
    "models report text models unavailable until a key is stored",
    modelsBefore.status === 200 && textBefore.length > 0 && textBefore.every((m) => m.available === false),
    `data=${JSON.stringify(textBefore.map((m) => [m.id, m.available]))}`
  );

  const runNoKey = await call("POST", `${API}/v1/runs`, {
    bearer: jwt,
    body: { workflow: "chat", input: { message: "hello before key" } },
  });
  check(
    "a chat run before the key is a typed 422 naming the secrets endpoint",
    runNoKey.status === 422 &&
      runNoKey.json?.error?.code === "model_unsupported" &&
      runNoKey.json?.error?.message?.includes("secrets/llm_api_key"),
    `status=${runNoKey.status} code=${runNoKey.json?.error?.code}`
  );

  const oaiNoKey = await call("POST", `${API}/v1/chat/completions`, {
    bearer: sk,
    body: { model: "test/whatever", messages: [{ role: "user", content: "hi" }], user: "u1" },
  });
  check(
    "OpenAI-compatible chat before the key is a 422 model_unsupported and calls no provider",
    oaiNoKey.status === 422 &&
      oaiNoKey.json?.error?.code === "model_unsupported" &&
      calls.length === 0,
    `status=${oaiNoKey.status} code=${oaiNoKey.json?.error?.code} provider_calls=${calls.length}`
  );

  // ── store the app's provider key (BYOK) ──────────────────────────────────
  const put = await call("PUT", `${API}/v1/admin/apps/${app.id}/secrets/llm_api_key`, {
    secret: sk,
    body: { value: CUSTOMER_KEY },
  });
  check("the app's llm_api_key is stored", put.status === 200 && put.json?.name === "llm_api_key", `status=${put.status}`);

  // ── /v1/models with the app secret key (OpenAI client style), now available ──
  const modelsAfter = await call("GET", `${API}/v1/models`, { bearer: sk });
  const textAfter = (modelsAfter.json?.data ?? []).filter((m) => m.capability === "chat");
  check(
    "/v1/models accepts the secret key and text models are now available",
    modelsAfter.status === 200 && textAfter.length > 0 && textAfter.every((m) => m.available === true),
    `data=${JSON.stringify(textAfter.map((m) => m.id))}`
  );

  // ── OpenAI-compatible chat with a model override ─────────────────────────
  const oai = await call("POST", `${API}/v1/chat/completions`, {
    bearer: sk,
    body: {
      model: "test/override-model",
      messages: [{ role: "user", content: "hello with my key" }],
      user: "byok-live-user",
    },
  });
  const text = oai.json?.choices?.[0]?.message?.content ?? "";
  check(
    "OpenAI-compatible chat returns the provider's answer",
    oai.status === 200 && text === "Hello from your key" && Boolean(oai.headers.get("x-leftspin-run-id")),
    `status=${oai.status} text=${JSON.stringify(text)}`
  );
  const first = calls.at(-1);
  check(
    "the provider call carried the customer's key and the requested model",
    first && first.auth === `Bearer ${CUSTOMER_KEY}` && first.model === "test/override-model" && first.path === "/chat/completions",
    `auth=Bearer ${first?.auth?.replace("Bearer ", "").slice(0, 12)}… model=${first?.model}`
  );

  // ── /v1/runs workflow chat uses the app key too ──────────────────────────
  const run = await call("POST", `${API}/v1/runs`, {
    bearer: jwt,
    body: { workflow: "chat", input: { message: "a chat workflow run" } },
  });
  check("a chat run is accepted once the key exists", run.status === 200 && Boolean(run.json?.run_id), `status=${run.status}`);
  const done = await until(async () => {
    const r = await call("GET", `${API}/v1/runs/${run.json.run_id}`, { bearer: jwt });
    return ["completed", "failed"].includes(r.json?.run?.status) ? r.json : null;
  }, { label: "chat run completion" });
  check(
    "the chat workflow completes with the provider's answer",
    done.run.status === "completed" && (done.run.output?.text ?? "").includes("Hello from your key") &&
      calls.at(-1)?.auth === `Bearer ${CUSTOMER_KEY}`,
    `status=${done.run.status} output=${JSON.stringify(done.run.output?.text ?? done.run.error)}`
  );

  // ── POST /v1/models/chat (generic capability surface) ────────────────────
  const cap = await call("POST", `${API}/v1/models/chat`, {
    bearer: jwt,
    body: { input: "capability chat", params: { model: "test/capability-model" } },
  });
  const capDone = cap.status === 202
    ? await until(async () => {
        const r = await call("GET", `${API}/v1/runs/${cap.json.run_id}`, { bearer: jwt });
        return ["completed", "failed"].includes(r.json?.run?.status) ? r.json : null;
      }, { label: "capability run completion" })
    : null;
  check(
    "POST /v1/models/chat works under BYOK with the requested model",
    cap.status === 202 && capDone?.run?.status === "completed" &&
      calls.at(-1)?.model === "test/capability-model" &&
      calls.at(-1)?.auth === `Bearer ${CUSTOMER_KEY}`,
    `status=${cap.status} run=${capDone?.run?.status} model=${calls.at(-1)?.model}`
  );

  // ── a bad provider key is a typed OpenAI 402, not a 500 media error ──────
  await call("PUT", `${API}/v1/admin/apps/${app.id}/secrets/llm_api_key`, {
    secret: sk,
    body: { value: "sk-or-v1-bad-key" },
  });
  const badKey = await call("POST", `${API}/v1/chat/completions`, {
    bearer: sk,
    body: { model: "test/whatever", messages: [{ role: "user", content: "bad key probe" }], user: "u1" },
  });
  check(
    "a provider 401 surfaces as 402 insufficient_quota with the provider's reason",
    badKey.status === 402 &&
      badKey.json?.error?.code === "insufficient_quota" &&
      String(badKey.json?.error?.message ?? "").includes("User not found"),
    `status=${badKey.status} code=${badKey.json?.error?.code}`
  );
  // restore the good key before the delete check
  await call("PUT", `${API}/v1/admin/apps/${app.id}/secrets/llm_api_key`, {
    secret: sk,
    body: { value: CUSTOMER_KEY },
  });

  // ── removing the key closes the door again ───────────────────────────────
  const del = await call("DELETE", `${API}/v1/admin/apps/${app.id}/secrets/llm_api_key`, { secret: sk });
  const callsBefore = calls.length;
  const oaiAfterDelete = await call("POST", `${API}/v1/chat/completions`, {
    bearer: sk,
    body: { model: "test/whatever", messages: [{ role: "user", content: "after delete" }] },
  });
  check(
    "after deleting the key, chat is refused again (422) and no provider call is made",
    del.status === 200 && oaiAfterDelete.status === 422 &&
      oaiAfterDelete.json?.error?.code === "model_unsupported" && calls.length === callsBefore,
    `del=${del.status} chat=${oaiAfterDelete.status} provider_calls_delta=${calls.length - callsBefore}`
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

report("byok-live", results, failures);
