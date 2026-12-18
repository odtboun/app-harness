#!/usr/bin/env node
/**
 * Media live suite — the hosted shape for media: a deployment on MEDIA_PROVIDER=fal with
 * NO deployment FAL_KEY. Every app must bring its own `fal_api_key` (BYOK).
 *
 * Spawns its own harness (`serve --with-worker`) against a throwaway database on a
 * separate port, plus a fake Fal queue server, so it cannot disturb a running dev stack.
 * Proves:
 *  - before any key: media capabilities are listed `available:false`, capability calls,
 *    studio_job and voice:true chats fail with a typed 422 naming `secrets/fal_api_key`;
 *  - after storing `fal_api_key`: capabilities flip to available; image, stt, tts,
 *    video (studio_job), video_understanding and voice:true chat all complete, every
 *    provider call carried `Authorization: Key <customer key>` and the configured model;
 *  - deleting the key closes media again with no provider call.
 *
 *   node e2e/media_live.mjs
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
const DB_NAME = "app_harness_media_live";
const PORT = Number(process.env.MEDIA_LIVE_PORT ?? 18092);
const API = `http://127.0.0.1:${PORT}`;
const CUSTOMER_KEY = "fal-test-customer-key";
const APP_SLUG = `media-live-${Date.now().toString(36).slice(-6)}`;
const IMAGE_MODEL = "fal-ai/flux/schnell";
const VIDEO_MODEL = "fal-ai/kling-video/v3/pro/text-to-video";
const STT_MODEL = "fal-ai/whisper";
const TTS_MODEL = "fal-ai/minimax-tts/text-to-speech";
const VU_MODEL = "fal-ai/video-understanding";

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

// ── fake Fal queue server ───────────────────────────────────────────────────
const PNG = Buffer.from(
  "iVBORw0KGgoAAAANSUhEUgAAAAgAAAAICAIAAABLbSncAAAAJUlEQVR42mNgYGBQUFBwcHBISEhoaGhYsGDBgQMHHjx4wDC0JABYmVQBndcjhQAAAABJRU5ErkJggg==",
  "base64"
);
function wav() {
  const rate = 8000;
  const samples = Math.round(0.2 * rate);
  const data = Buffer.alloc(samples * 2);
  const header = Buffer.alloc(44);
  header.write("RIFF", 0);
  header.writeUInt32LE(36 + data.length, 4);
  header.write("WAVE", 8);
  header.write("fmt ", 12);
  header.writeUInt32LE(16, 16);
  header.writeUInt16LE(1, 20);
  header.writeUInt16LE(1, 22);
  header.writeUInt32LE(rate, 24);
  header.writeUInt32LE(rate * 2, 28);
  header.writeUInt16LE(2, 32);
  header.writeUInt16LE(16, 34);
  header.write("data", 36);
  header.writeUInt32LE(data.length, 40);
  return Buffer.concat([header, data]);
}
const WAV = wav();
const MP4 = Buffer.from("00000018667479706d703432000000006d70343269736f6d", "hex");

const calls = [];
let lastModel = "";
const fake = http.createServer((req, res) => {
  let body = "";
  req.on("data", (c) => (body += c));
  req.on("end", () => {
    const base = `http://127.0.0.1:${fake.address().port}`;
    if (req.method === "GET" && req.url === "/status") {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({ status: "COMPLETED" }));
      return;
    }
    if (req.method === "GET" && req.url === "/response") {
      const shape = lastModel.includes("flux")
        ? { images: [{ url: `${base}/file.png`, width: 8, height: 8 }] }
        : lastModel.includes("whisper")
          ? { text: "hello from whisper" }
          : lastModel.includes("minimax")
            ? { audio: { url: `${base}/file.wav` } }
            : lastModel.includes("video-understanding")
              ? { output: "a cat walks across the room" }
              : { video: { url: `${base}/file.mp4` } };
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify(shape));
      return;
    }
    if (req.method === "GET" && req.url === "/file.png") {
      res.writeHead(200, { "content-type": "image/png" });
      res.end(PNG);
      return;
    }
    if (req.method === "GET" && req.url === "/file.wav") {
      res.writeHead(200, { "content-type": "audio/wav" });
      res.end(WAV);
      return;
    }
    if (req.method === "GET" && req.url === "/file.mp4") {
      res.writeHead(200, { "content-type": "video/mp4" });
      res.end(MP4);
      return;
    }
    let parsed = null;
    try {
      parsed = JSON.parse(body);
    } catch {}
    lastModel = req.url;
    calls.push({
      method: req.method,
      path: req.url,
      auth: req.headers.authorization ?? "",
      body: parsed,
    });
    res.writeHead(200, { "content-type": "application/json" });
    res.end(
      JSON.stringify({
        request_id: `req-${calls.length}`,
        status_url: `${base}/status`,
        response_url: `${base}/response`,
      })
    );
  });
});
await new Promise((r) => fake.listen(0, "127.0.0.1", r));
const fakeBase = `http://127.0.0.1:${fake.address().port}`;

// ── throwaway database ──────────────────────────────────────────────────────
psql(adminRoot, `drop database if exists ${DB_NAME} with (force)`);
psql(adminRoot, `create database ${DB_NAME} owner harness_app`);
const tempDir = fs.mkdtempSync(path.join(os.tmpdir(), "harness-media-live-"));
const env = { ...process.env };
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
  LLM_PROVIDER: "mock",
  MEDIA_PROVIDER: "fal",
  FAL_KEY: "",
  FAL_BASE_URL: fakeBase,
  FAL_MODEL: IMAGE_MODEL,
  FAL_VIDEO_MODEL: VIDEO_MODEL,
  FAL_STT_MODEL: STT_MODEL,
  FAL_TTS_MODEL: TTS_MODEL,
  FAL_VIDEO_UNDERSTANDING_MODEL: VU_MODEL,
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
async function until(fn, { timeout = 25_000, interval = 150, label = "condition" } = {}) {
  const started = Date.now();
  while (Date.now() - started < timeout) {
    const v = await fn();
    if (v) return v;
    await sleep(interval);
  }
  throw new Error(`timeout waiting for ${label}`);
}
async function finish(bearer, runId, label) {
  return until(
    async () => {
      const r = await call("GET", `${API}/v1/runs/${runId}`, { bearer });
      return ["completed", "failed", "waiting"].includes(r.json?.run?.status) ? r.json : null;
    },
    { label }
  );
}
async function approveIfWaiting(bearer, done) {
  if (done.run?.status !== "waiting") return done;
  const pending = (done.approvals ?? []).find((a) => a.status === "pending");
  await call("POST", `${API}/v1/runs/${done.run.id ?? done.run_id}/approve`, {
    bearer,
    body: { approval_id: pending.id, decision: "approve" },
  });
  return until(
    async () => {
      const r = await call("GET", `${API}/v1/runs/${done.run.id ?? done.run_id}`, { bearer });
      return ["completed", "failed"].includes(r.json?.run?.status) ? r.json : null;
    },
    { label: "after approval" }
  );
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
    body: { name: "Media Live", slug: APP_SLUG, config: {} },
  });
  if (created.status !== 200) throw new Error(`create app failed: ${created.status} ${created.text}`);
  const app = created.json;
  const sk = app.secret_key;
  const pk = app.publishable_key;
  const session = await call("POST", `${API}/v1/session`, {
    body: { app_key: pk, external_user_id: "media-live-user" },
  });
  const jwt = session.json?.token;
  const modelIds = (await call("GET", `${API}/v1/models`, { bearer: jwt })).json?.models ?? [];
  const mediaRows = () => modelIds.filter((m) => ["image", "video", "stt", "tts", "video_understanding"].includes(m.capability));

  check(
    "health reports the real media provider with BYOK (no deployment key)",
    (await call("GET", `${API}/v1/health`)).json?.live_media === true,
    `live_media=${(await call("GET", `${API}/v1/health`)).json?.live_media}`
  );

  // ── before any key ───────────────────────────────────────────────────────
  const before = (await call("GET", `${API}/v1/models`, { bearer: jwt })).json?.models ?? [];
  const mediaBefore = before.filter((m) => ["image", "video", "stt", "tts", "video_understanding"].includes(m.capability));
  check(
    "media capabilities are listed but unavailable until a Fal key is stored",
    mediaBefore.length === 5 && mediaBefore.every((m) => m.available === false),
    `rows=${mediaBefore.map((m) => [m.capability, m.available]).join(",")}`
  );

  const imageNoKey = await call("POST", `${API}/v1/models/image`, {
    bearer: jwt,
    body: { input: "a cat" },
  });
  check(
    "an image capability call before the key is a typed 422 naming secrets/fal_api_key",
    imageNoKey.status === 422 &&
      imageNoKey.json?.error?.code === "model_unsupported" &&
      imageNoKey.json?.error?.message?.includes("secrets/fal_api_key"),
    `status=${imageNoKey.status} code=${imageNoKey.json?.error?.code}`
  );
  const studioNoKey = await call("POST", `${API}/v1/runs`, {
    bearer: jwt,
    body: { workflow: "studio_job", input: { prompt: "a cat", kind: "image" } },
  });
  check(
    "studio_job before the key is refused up front (422, no run queued)",
    studioNoKey.status === 422 &&
      studioNoKey.json?.error?.code === "model_unsupported" &&
      studioNoKey.json?.error?.message?.includes("secrets/fal_api_key"),
    `status=${studioNoKey.status} code=${studioNoKey.json?.error?.code}`
  );
  const voiceNoKey = await call("POST", `${API}/v1/runs`, {
    bearer: jwt,
    body: { workflow: "chat", input: { message: "hello" }, voice: true },
  });
  check(
    "voice:true chat before the key is refused up front (422 naming fal_api_key)",
    voiceNoKey.status === 422 &&
      voiceNoKey.json?.error?.code === "model_unsupported" &&
      voiceNoKey.json?.error?.message?.includes("secrets/fal_api_key"),
    `status=${voiceNoKey.status}`
  );
  check("no provider call was made without a key", calls.length === 0, `calls=${calls.length}`);

  // ── store the app's Fal key (BYOK) ───────────────────────────────────────
  const put = await call("PUT", `${API}/v1/admin/apps/${app.id}/secrets/fal_api_key`, {
    secret: sk,
    body: { value: CUSTOMER_KEY },
  });
  check("the app's fal_api_key is stored", put.status === 200 && put.json?.name === "fal_api_key", `status=${put.status}`);

  const after = (await call("GET", `${API}/v1/models`, { bearer: jwt })).json?.models ?? [];
  const mediaAfter = after.filter((m) => ["image", "video", "stt", "tts", "video_understanding"].includes(m.capability));
  check(
    "all five media capabilities become available once the Fal key is stored",
    mediaAfter.length === 5 && mediaAfter.every((m) => m.available === true),
    `rows=${mediaAfter.map((m) => [m.capability, m.available]).join(",")}`
  );

  // ── image generation via the capability surface ──────────────────────────
  const img = await call("POST", `${API}/v1/models/image`, { bearer: jwt, body: { input: "a cat" } });
  const imgDone =
    img.status === 202
      ? await until(
          async () => {
            const r = await call("GET", `${API}/v1/runs/${img.json.run_id}`, { bearer: jwt });
            return ["completed", "failed"].includes(r.json?.run?.status) ? r.json : null;
          },
          { label: "image run" }
        )
      : null;
  const imgCall = calls.find((c) => c.method === "POST" && c.path === `/${IMAGE_MODEL}`);
  check(
    "image generation completes with the customer's Fal key and configured model",
    img.status === 202 &&
      imgDone?.run?.status === "completed" &&
      Boolean(imgDone?.run?.output?.artifact_id) &&
      imgCall?.auth === `Key ${CUSTOMER_KEY}`,
    `status=${img.status} run=${imgDone?.run?.status} auth=${String(imgCall?.auth).slice(0, 12)}… path=${imgCall?.path}`
  );

  // ── stt from an uploaded audio attachment ────────────────────────────────
  const audioUp = await call("POST", `${API}/v1/attachments`, {
    bearer: jwt,
    body: { data: WAV.toString("base64"), mime: "audio/wav", modality: "audio", name: "clip.wav" },
  });
  const audioId = audioUp.json?.attachment?.id;
  const stt = await call("POST", `${API}/v1/models/stt`, {
    bearer: jwt,
    body: { attachments: [audioId] },
  });
  const sttDone =
    stt.status === 202
      ? await until(
          async () => {
            const r = await call("GET", `${API}/v1/runs/${stt.json.run_id}`, { bearer: jwt });
            return ["completed", "failed"].includes(r.json?.run?.status) ? r.json : null;
          },
          { label: "stt run" }
        )
      : null;
  const sttCall = calls.find((c) => c.method === "POST" && c.path === `/${STT_MODEL}`);
  check(
    "speech-to-text completes with the customer's key and returns the transcript",
    audioUp.status === 201 &&
      stt.status === 202 &&
      sttDone?.run?.status === "completed" &&
      String(sttDone?.run?.output?.text ?? "").includes("hello from whisper") &&
      sttCall?.auth === `Key ${CUSTOMER_KEY}`,
    `upload=${audioUp.status} stt=${sttDone?.run?.status} text=${JSON.stringify(sttDone?.run?.output?.text)}`
  );

  // ── tts via voice:true chat (and the capability surface) ─────────────────
  const tts = await call("POST", `${API}/v1/models/tts`, {
    bearer: jwt,
    body: { input: "say it out loud" },
  });
  const ttsDone =
    tts.status === 202
      ? await until(
          async () => {
            const r = await call("GET", `${API}/v1/runs/${tts.json.run_id}`, { bearer: jwt });
            return ["completed", "failed"].includes(r.json?.run?.status) ? r.json : null;
          },
          { label: "tts run" }
        )
      : null;
  const ttsCall = calls.find((c) => c.method === "POST" && c.path === `/${TTS_MODEL}`);
  check(
    "text-to-speech completes with the customer's key and stores an audio artifact",
    tts.status === 202 &&
      ttsDone?.run?.status === "completed" &&
      Boolean(ttsDone?.run?.output?.artifact_id) &&
      ttsCall?.auth === `Key ${CUSTOMER_KEY}`,
    `tts=${ttsDone?.run?.status} path=${ttsCall?.path}`
  );

  const voiceRun = await call("POST", `${API}/v1/runs`, {
    bearer: jwt,
    body: { workflow: "chat", input: { message: "say it out loud" }, voice: true },
  });
  const voiceDone =
    voiceRun.status === 200 || voiceRun.status === 202
      ? await until(
          async () => {
            const r = await call("GET", `${API}/v1/runs/${voiceRun.json.run_id}`, { bearer: jwt });
            return ["completed", "failed"].includes(r.json?.run?.status) ? r.json : null;
          },
          { label: "voice chat run" }
        )
      : null;
  check(
    "voice:true chat completes and attaches synthesised audio",
    voiceRun.status === 200 &&
      voiceDone?.run?.status === "completed" &&
      Boolean(voiceDone?.run?.output?.audio_artifact_id ?? voiceDone?.run?.output?.audio?.artifact_id),
    `status=${voiceRun.status} run=${voiceDone?.run?.status} audio=${voiceDone?.run?.output?.audio_artifact_id}`
  );

  // ── video generation through studio_job (approval gate) ──────────────────
  const vid = await call("POST", `${API}/v1/runs`, {
    bearer: jwt,
    body: { workflow: "studio_job", input: { prompt: "a slow pan across dunes", kind: "video" } },
  });
  let vidDone = vid.status === 200 ? await finish(jwt, vid.json.run_id, "video run") : null;
  vidDone = vidDone ? await approveIfWaiting(jwt, vidDone) : null;
  const vidCall = calls.find((c) => c.method === "POST" && c.path === `/${VIDEO_MODEL}`);
  check(
    "studio_job video completes with the customer's key and the configured video model",
    vid.status === 200 &&
      vidDone?.run?.status === "completed" &&
      vidCall?.auth === `Key ${CUSTOMER_KEY}`,
    `run=${vidDone?.run?.status} path=${vidCall?.path} error=${JSON.stringify(vidDone?.run?.error)?.slice(0, 80)}`
  );

  // ── video understanding via a video attachment ───────────────────────────
  const videoUp = await call("POST", `${API}/v1/attachments`, {
    bearer: jwt,
    body: { data: MP4.toString("base64"), mime: "video/mp4", modality: "video", name: "clip.mp4" },
  });
  const videoId = videoUp.json?.attachment?.id;
  const vu = await call("POST", `${API}/v1/models/video_understanding`, {
    bearer: jwt,
    body: { input: "what happens in this clip?", attachments: [videoId] },
  });
  const vuDone =
    vu.status === 202
      ? await until(
          async () => {
            const r = await call("GET", `${API}/v1/runs/${vu.json.run_id}`, { bearer: jwt });
            return ["completed", "failed"].includes(r.json?.run?.status) ? r.json : null;
          },
          { label: "video understanding run" }
        )
      : null;
  const vuCall = calls.find((c) => c.method === "POST" && c.path === `/${VU_MODEL}`);
  check(
    "video understanding completes with the customer's key and returns the description",
    videoUp.status === 201 &&
      vu.status === 202 &&
      vuDone?.run?.status === "completed" &&
      String(vuDone?.run?.output?.text ?? "").includes("a cat walks") &&
      vuCall?.auth === `Key ${CUSTOMER_KEY}` &&
      String(vuCall?.body?.video_url ?? "").includes("/v1/artifacts/"),
    `up=${videoUp.status} vu=${vuDone?.run?.status} path=${vuCall?.path} auth=${vuCall?.auth} text=${JSON.stringify(vuDone?.run?.output?.text)} body=${JSON.stringify(vuCall?.body)}`
  );

  // ── removing the key closes media again ──────────────────────────────────
  const del = await call("DELETE", `${API}/v1/admin/apps/${app.id}/secrets/fal_api_key`, { secret: sk });
  const callsBefore = calls.length;
  const afterDel = await call("POST", `${API}/v1/models/image`, { bearer: jwt, body: { input: "a cat" } });
  check(
    "after deleting the key, media is refused again (422) and no provider call is made",
    del.status === 200 &&
      afterDel.status === 422 &&
      afterDel.json?.error?.code === "model_unsupported" &&
      calls.length === callsBefore,
    `del=${del.status} call=${afterDel.status} delta=${calls.length - callsBefore}`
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

report("media-live", results, failures);
