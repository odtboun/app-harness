#!/usr/bin/env node
/**
 * Workbench (devtool plane) acceptance — the control surface a dashboard would use.
 * Runs against the same stack as the runtime suite.
 *
 *   node e2e/workbench.mjs
 */
import "./env.mjs";
import { report } from "./report.mjs";
import { execSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const API = process.env.HARNESS_API ?? "http://localhost:8080";
const ADMIN = process.env.ADMIN_KEY ?? "agnt_admin_dev_key";
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const BIN = path.join(ROOT, "target/debug/harness");

let failures = 0;
const results = [];
const check = (name, ok, detail = "") => {
  results.push({ name, ok, detail });
  if (!ok) failures++;
  console.log(`${ok ? "\x1b[32m✓\x1b[0m" : "\x1b[31m✗\x1b[0m"} ${name}${detail ? `  \x1b[2m${detail}\x1b[0m` : ""}`);
};

async function apiCall(method, route, headers = {}, body) {
  const res = await fetch(`${API}${route}`, {
    method,
    headers: { "content-type": "application/json", ...headers },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  const text = await res.text();
  let json = {};
  try {
    json = text ? JSON.parse(text) : {};
  } catch {
    json = { raw: text };
  }
  return { status: res.status, ok: res.ok, json };
}

const stamp = Date.now().toString(36);
const slug = `wb-${stamp}`;

console.log(`\nWorkbench — ${API}\n`);

// ── create + list ────────────────────────────────────────────────────────────
const created = await apiCall("POST", "/v1/admin/apps", { "x-admin-key": ADMIN }, {
  name: "Workbench Probe",
  slug,
  config: { plan: "probe", limits: { runs_per_day_per_user: 5 } },
});
check("operator can create an app", created.status === 200 && !!created.json.id, `status=${created.status}`);
const appId = created.json.id;
const secret = created.json.secret_key;
let publishable = created.json.publishable_key;

const list = await apiCall("GET", "/v1/admin/apps", { "x-admin-key": ADMIN });
check(
  "operator can list apps with rollups",
  list.ok && list.json.apps.some((a) => a.id === appId && "spend_micros_month" in a),
  `${list.json.apps?.length ?? 0} apps`
);
const noAuth = await apiCall("GET", "/v1/admin/apps");
check("app list requires the bootstrap key", noAuth.status === 401, `status=${noAuth.status}`);

// ── per-app auth ─────────────────────────────────────────────────────────────
const wrongSecret = await apiCall("GET", `/v1/admin/apps/${appId}`, { "x-secret-key": "sk_wrong" });
check("a wrong app secret is rejected", wrongSecret.status === 403, `status=${wrongSecret.status}`);

// plan/limits are operator-owned (the app secret may not raise its own caps)
const patched = await apiCall("PATCH", `/v1/admin/apps/${appId}`, { "x-admin-key": ADMIN }, {
  config: { plan: "probe-v2" },
});
check("config patch is applied", patched.json.config?.plan === "probe-v2", `plan=${patched.json.config?.plan}`);

// ── audit: workbench actions must be in the ledger ───────────────────────────
const ledger = await apiCall("GET", `/v1/admin/apps/${appId}/ledger?verify=1`, { "x-secret-key": secret });
const actions = (ledger.json.entries ?? []).map((e) => e.action);
check(
  "every workbench mutation is audited",
  actions.includes("app.created") && actions.includes("app.config_updated"),
  actions.join(", ")
);
check("the app-wide hash chain verifies", ledger.json.verification?.valid === true, `${ledger.json.verification?.checked} links`);

// ── a run so the run list has something to show ──────────────────────────────
const session = await apiCall("POST", "/v1/session", {}, {
  app_key: publishable,
  external_user_id: `wb-user-${stamp}`,
});
check("publishable key mints a session", session.ok && !!session.json.token);
const token = session.json.token;
const run = await apiCall("POST", "/v1/runs", { authorization: `Bearer ${token}` }, {
  workflow: "chat",
  input: { message: "workbench probe run" },
});

await sleep(2500);
const runs = await apiCall("GET", `/v1/admin/apps/${appId}/runs?limit=10`, { "x-secret-key": secret });
check(
  "operator can see every user's runs",
  runs.ok && runs.json.runs.some((r) => r.id === run.json.run_id),
  `${runs.json.runs?.length ?? 0} runs`
);

// ── rotation revokes live sessions ───────────────────────────────────────────
const rotated = await apiCall("POST", `/v1/admin/apps/${appId}/rotate-keys`, { "x-secret-key": secret });
check("rotation issues new keys and bumps the session epoch", rotated.ok && rotated.json.session_epoch > 1, `epoch=${rotated.json.session_epoch}`);
const newSecret = rotated.json.secret_key;
publishable = rotated.json.publishable_key;

let oldTokenStatus = 200;
for (let i = 0; i < 12 && oldTokenStatus === 200; i++) {
  await sleep(1500);
  oldTokenStatus = (await apiCall("GET", "/v1/runs", { authorization: `Bearer ${token}` })).status;
}
check("rotating keys revokes tokens minted before it", oldTokenStatus === 401, `old JWT → ${oldTokenStatus}`);

const oldKeySession = await apiCall("POST", "/v1/session", {}, {
  app_key: created.json.publishable_key,
  external_user_id: "stale",
});
check("the old publishable key stops working", oldKeySession.status === 401, `status=${oldKeySession.status}`);

const fresh = await apiCall("POST", "/v1/session", {}, { app_key: publishable, external_user_id: "fresh" });
check("the new publishable key works", fresh.ok);

// ── cross-app isolation on the control plane ────────────────────────────────
const other = await apiCall("POST", "/v1/admin/apps", { "x-admin-key": ADMIN }, {
  name: "Workbench Other",
  slug: `${slug}-b`,
  config: {},
});
const crossRead = await apiCall("GET", `/v1/admin/apps/${other.json.id}/overview`, { "x-secret-key": newSecret });
check("one app's secret cannot read another app", crossRead.status === 403, `status=${crossRead.status}`);

// ── the CLI is a real client of the same surface ────────────────────────────
const cliList = execSync(`${BIN} apps list`, { encoding: "utf8" });
check("CLI lists apps through the control API", cliList.includes(appId), "harness apps list");
const cliOverview = execSync(`${BIN} apps overview --app ${appId} --secret-key ${newSecret}`, { encoding: "utf8" });
check("CLI reads an app overview", cliOverview.includes("recent_runs"), "harness apps overview");

report("workbench", results, failures);
