#!/usr/bin/env node
/**
 * Cross-repo conformance — the packed SDK against this service.
 *
 * Every other suite in this repo tests one side against its own mock: the SDK has
 * its stub runtime, the service has its e2e fixtures, and for a while both were
 * green while the seam between them was broken four different ways (the run body,
 * the response envelope, the 403, the flag). A mocked seam cannot catch that.
 *
 * This is the one test that has no mock on either side: it imports the built SDK,
 * talks to a real deployment, and asserts the shapes both ways.
 *
 *   bash scripts/dev.sh              # or any running deployment
 *   node e2e/conformance.mjs
 *
 * It needs a sibling checkout of the SDK (default `../app-sdk`, override with
 * `LEFTSPIN_SDK_PATH`) and a built `dist/`. It fails — not skips — when the SDK is
 * missing, because a conformance test that silently does nothing is worse than none.
 */
import { execFileSync } from "node:child_process";
import { existsSync } from "node:fs";
import { mkdtemp, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const API = (process.env.HARNESS_API ?? "http://localhost:8080").replace(/\/+$/, "");
const ADMIN = process.env.ADMIN_KEY ?? "agnt_admin_dev_key";
const SDK = path.resolve(process.env.LEFTSPIN_SDK_PATH ?? path.join(ROOT, "..", "app-sdk"));

let failures = 0;
const check = (name, ok, detail = "") => {
  if (!ok) failures++;
  console.log(`${ok ? "\x1b[32m✓\x1b[0m" : "\x1b[31m✗\x1b[0m"} ${name}${detail ? `  \x1b[2m${detail}\x1b[0m` : ""}`);
};

function die(message) {
  console.error(`\n\x1b[31mconformance cannot run:\x1b[0m ${message}\n`);
  process.exit(2);
}

const district = `conformance-${Date.now().toString(36)}`;

async function api(method, route, headers = {}, body) {
  const res = await fetch(`${API}${route}`, {
    method,
    headers: { "content-type": "application/json", ...headers },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  const text = await res.text();
  let json = null;
  try {
    json = text === "" ? null : JSON.parse(text);
  } catch {
    json = null;
  }
  return { status: res.status, json, text };
}

if (!existsSync(path.join(SDK, "dist", "index.js"))) {
  die(
    `no built SDK at ${SDK}/dist/index.js.\n` +
      `  Build it:  (cd ${SDK} && npm run build)\n` +
      `  Or point at it: LEFTSPIN_SDK_PATH=/path/to/app-sdk node e2e/conformance.mjs`,
  );
}

const sdk = await import(pathToFileURL(path.join(SDK, "dist", "index.js")).href);
if (typeof sdk.createRemoteHarness !== "function") {
  die(`${SDK}/dist/index.js does not export createRemoteHarness — is it the SDK's build?`);
}

// ── one app, made the way an operator makes one ────────────────────────────────
const created = await api(
  "POST",
  "/v1/admin/apps",
  { "x-admin-key": ADMIN },
  { name: `Conformance ${district}`, slug: district },
);
if (created.status !== 200 || created.json === null) {
  die(`could not create an app on ${API} (HTTP ${created.status}). Is the stack up and ADMIN_KEY right?`);
}
const app = created.json;
check("an app can be created for the run", typeof app.id === "string" && typeof app.publishable_key === "string");

// ── the SDK pushes the context it packed ──────────────────────────────────────
// Generated, not borrowed from a demo app: the point is that both implementations
// pack this exact text the same way, and a fixture nobody edits is a fairer test.
const contextDir = await mkdtemp(path.join(tmpdir(), "conformance-"));
await writeFile(
  path.join(contextDir, "app.md"),
  ["---", "name: Conformance", "model:", "  default: gpt-4o-mini", "---", "You are the conformance app. Answer in one sentence.", ""].join("\n"),
  "utf8",
);
let pushedPrefix = null;
try {
  const out = execFileSync(
    process.execPath,
    [path.join(SDK, "src", "cli.ts"), "push", "--app", app.id, "--api", API, "--secret-key", app.secret_key, "--dir", contextDir],
    { encoding: "utf8", env: { ...process.env, LEFTSPIN_API: API } },
  );
  pushedPrefix = /prefix\s+([0-9a-f]{16})/.exec(out)?.[1] ?? null;
  check("the SDK can push its packed context", pushedPrefix !== null, pushedPrefix ?? out.trim().split("\n")[0]);
} catch (err) {
  check("the SDK can push its packed context", false, String(err instanceof Error ? err.message : err).split("\n")[0]);
}

// ── a run, made by the SDK, executed by the service ───────────────────────────
const client = await sdk.createRemoteHarness({
  baseUrl: API,
  appKey: app.publishable_key,
  externalUserId: `conformance:${district}`,
});

let result = null;
try {
  result = await client.run({ input: "find me a flight to Lisbon" });
} catch (err) {
  check("the SDK's run is accepted by the service", false, String(err instanceof Error ? err.message : err));
}

if (result !== null) {
  check("the SDK's run is accepted by the service", result.status === "ok", `status ${result.status}`);
  check("the run has an id the service assigned", typeof result.runId === "string" && result.runId.length > 0, result.runId);
  check(
    "the run body the SDK posts is the one the workflow reads",
    result.reason === undefined || !String(result.reason).includes("input.message"),
    result.reason === undefined ? "no rejection" : String(result.reason),
  );
  check(
    "the response envelope is parsed, not misread as a missing status",
    result.status === "ok" && result.metrics.costUsd >= 0,
    `cost $${result.metrics.costUsd.toFixed(6)}`,
  );
}

// ── the same run, seen from the control plane ─────────────────────────────────
if (result !== null) {
  const list = await api("GET", `/v1/admin/apps/${app.id}/runs`, { "x-secret-key": app.secret_key });
  const row = Array.isArray(list.json?.runs) ? list.json.runs.find((r) => r.id === result.runId) : undefined;
  check("the control plane sees the run the SDK created", row !== undefined, row?.status ?? `HTTP ${list.status}`);

  const events = await api("GET", `/v1/admin/apps/${app.id}/runs/${result.runId}/events`, {
    "x-secret-key": app.secret_key,
  });
  const kinds = Array.isArray(events.json?.events) ? events.json.events.map((e) => e.type) : [];

  // The hash the service executed with, from the run's own completion event. A
  // missing hash fails: a seam check that quietly does not run is the bug this
  // file exists to prevent.
  const completed = (events.json?.events ?? []).find((e) => e.type === "run.completed");
  const serviceHash =
    completed?.data?.output?.app_prefix_hash ?? completed?.data?.app_prefix_hash ?? row?.app_prefix_hash ?? null;
  check(
    "the prefix the SDK packed is the prefix the service executed",
    typeof serviceHash === "string" && pushedPrefix !== null && serviceHash.startsWith(pushedPrefix),
    `${pushedPrefix ?? "none"}… vs ${typeof serviceHash === "string" ? `${serviceHash.slice(0, 16)}…` : "no hash in the run"}`,
  );
  check("the event log the tail reads is populated", kinds.length > 0, `${kinds.length} event(s)`);
  check("the run reached a terminal event", kinds.includes("run.completed"), kinds.slice(-2).join(", "));
}

// ── streaming, the surface a mobile client uses ───────────────────────────────
let streamed = 0;
let streamEnded = false;
try {
  for await (const event of client.stream({ input: "hello" })) {
    streamed += 1;
    if (event.t === "run.end") break;
  }
  streamEnded = true;
} catch (err) {
  check("the SDK can stream a run", false, String(err instanceof Error ? err.message : err));
}
if (streamEnded) {
  check("the SDK can stream a run", streamed > 0, `${streamed} event(s)`);
}

// ── a key that does not match the app is a typed refusal, not a crash ─────────
const wrong = await api("GET", `/v1/admin/apps/${app.id}/overview`, { "x-secret-key": "sk_wrong" });
check(
  "a wrong key is a 401 or 403, never a 500",
  wrong.status === 401 || wrong.status === 403,
  `HTTP ${wrong.status}`,
);

console.log(`\n${failures === 0 ? "\x1b[32mPASS — cross-repo conformance\x1b[0m" : `\x1b[31mFAIL — ${failures} check(s)\x1b[0m`}`);
process.exit(failures === 0 ? 0 : 1);
