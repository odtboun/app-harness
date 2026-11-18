#!/usr/bin/env node
/**
 * Post-deploy smoke suite — run this against a deployed https URL, not localhost.
 *
 *   HARNESS_API=https://api.example.com ADMIN_KEY=... node e2e/smoke.mjs
 *   HARNESS_API=https://api.example.com ADMIN_KEY=... SMOKE_APP_KEY=pk_live_... node e2e/smoke.mjs
 *
 * Env:
 *   HARNESS_API       required. base URL of the deployment.
 *   ADMIN_KEY         required for the control-plane step; without it step 3 is skipped.
 *   SMOKE_APP_KEY     optional publishable key. When set, the data-plane checks (4-8) use
 *                     this app, not the one created in step 3 (needed if ADMIN_KEY is unset).
 *   SMOKE_ALLOW_HTTP  "1" downgrades step 2 to a warning, for a local docker run only.
 *
 * Checks stop at the first hard failure: a deploy URL that half works is not one.
 * No dependencies beyond node 22 and global fetch.
 */
import tls from "node:tls";

const API = (process.env.HARNESS_API ?? "").replace(/\/+$/, "");
const ADMIN_KEY = process.env.ADMIN_KEY ?? "";
const APP_KEY = process.env.SMOKE_APP_KEY ?? "";
if (!API) {
  console.error("HARNESS_API is required, e.g. HARNESS_API=https://api.example.com");
  process.exit(2);
}

const results = [];
function check(name, ok, detail = "") {
  console.log(`${ok ? "\x1b[32m✓\x1b[0m" : "\x1b[31m✗\x1b[0m"} ${name}${detail ? `  \x1b[2m${detail}\x1b[0m` : ""}`);
  results.push({ name, ok });
  if (!ok) throw new Error(`smoke failed: ${name}${detail ? ` — ${detail}` : ""}`);
}
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
async function until(fn, { timeout = 30_000, interval = 400, label = "condition" } = {}) {
  const started = Date.now();
  while (Date.now() - started < timeout) {
    const value = await fn();
    if (value) return value;
    await sleep(interval);
  }
  throw new Error(`timeout waiting for ${label}`);
}

async function http(method, path, { token, admin, app, body, timeout = 20_000 } = {}) {
  const headers = {};
  if (body !== undefined) headers["content-type"] = "application/json";
  if (token) headers.authorization = `Bearer ${token}`;
  if (admin) headers["x-admin-key"] = admin;
  if (app) headers["x-secret-key"] = app;
  const res = await fetch(`${API}${path}`, {
    method,
    headers,
    body: body === undefined ? undefined : JSON.stringify(body),
    signal: AbortSignal.timeout(timeout),
  });
  const text = await res.text();
  let json = null;
  try {
    json = JSON.parse(text);
  } catch {}
  return { res, status: res.status, json, text };
}
const brief = (r) => `status ${r.status}${r.json?.error ? ` ${r.json.error.code ?? r.json.error}` : ""}`;

// A real certificate, not just an https:// prefix: a self-signed or expired cert on a
// deploy is exactly the thing a `curl -k` would hide.
function assertTls(url) {
  return new Promise((resolve, reject) => {
    const socket = tls.connect(
      { host: url.hostname, port: Number(url.port || 443), servername: url.hostname, timeout: 8000 },
      () => {
        const cert = socket.getPeerCertificate();
        const ok = socket.authorized && Boolean(cert?.valid_to) && Date.parse(cert.valid_to) > Date.now();
        const reason = socket.authorizationError ?? "certificate expired or missing";
        socket.end();
        ok ? resolve(cert) : reject(new Error(`tls not trusted: ${reason}`));
      }
    );
    socket.on("timeout", () => socket.destroy(new Error("tls handshake timed out")));
    socket.on("error", reject);
  });
}

try {
  // 1. health — the API is up, the database answered, blobs are configured
  const health = await http("GET", "/v1/health");
  check(
    "health: ok:true and a blob_backend",
    health.status === 200 && health.json?.ok === true && typeof health.json?.blob_backend === "string",
    `${brief(health)} blob_backend=${health.json?.blob_backend} llm=${health.json?.llm_provider}`
  );
  // 2. TLS — a deploy URL without real TLS breaks every client
  const parsed = new URL(API);
  if (parsed.protocol === "https:") {
    const cert = await assertTls(parsed);
    check("tls: https with a valid certificate", true, `${parsed.host} until ${cert.valid_to}`);
  } else if (process.env.SMOKE_ALLOW_HTTP === "1") {
    console.log(`\x1b[33m•\x1b[0m tls: skipped (SMOKE_ALLOW_HTTP=1) — ${API} is not a deploy URL`);
  } else {
    check("tls: HARNESS_API must be https://", false, `${API} — set SMOKE_ALLOW_HTTP=1 only for a local run`);
  }

  // 3. control plane — an app can be created, read back, and it carries config_version
  let created = null;
  if (!ADMIN_KEY) {
    console.log("\x1b[33m•\x1b[0m admin: skipped (ADMIN_KEY unset) — app creation and config_version unverified");
  } else {
    const slug = `smoke-${Date.now().toString(36)}`;
    const made = await http("POST", "/v1/admin/apps", { admin: ADMIN_KEY, body: { name: `Smoke ${slug}`, slug } });
    const pk = made.json?.publishable_key;
    check(
      "admin: POST /v1/admin/apps returns a publishable key",
      made.status === 200 && typeof pk === "string" && pk.startsWith("pk_") && Boolean(made.json?.id),
      `${brief(made)} ${String(pk).slice(0, 12)}…`
    );
    created = { id: made.json.id, pk, sk: made.json.secret_key, slug };

    // GET /v1/admin/apps/{id} is guarded by require_app_secret — the app's own sk, not the
    // bootstrap admin key (that one only covers POST/GET /v1/admin/apps).
    const back = await http("GET", `/v1/admin/apps/${created.id}`, { app: created.sk });
    check(
      "admin: GET /v1/admin/apps/{id} returns the same app with an integer config_version",
      back.status === 200 && back.json?.id === created.id && back.json?.slug === created.slug &&
        Number.isInteger(back.json?.config_version),
      `${brief(back)} config_version=${back.json?.config_version}`
    );
  }

  // 4. session — the publishable key mints a session JWT
  const appKey = APP_KEY || created?.pk;
  if (!appKey) check("session: needs ADMIN_KEY or SMOKE_APP_KEY", false, "no publishable key to sign in with");
  const session = await http("POST", "/v1/session", {
    body: { app_key: appKey, external_user_id: `smoke-${Date.now().toString(36)}` },
  });
  const token = session.json?.token;
  check(
    "session: the publishable key mints a JWT",
    session.status === 200 && typeof token === "string" && token.length > 100,
    `${brief(session)} ${String(token ?? "").length} chars`
  );
  // 5. a chat run actually completes and speaks — the product, not just the plumbing
  const startedAt = Date.now();
  const run = await http("POST", "/v1/runs", {
    token,
    body: { workflow: "chat", input: { message: "Reply with one short sentence." } },
  });
  const runId = run.json?.run_id;
  check("runs: chat run accepted", (run.status === 200 || run.status === 202) && Boolean(runId), brief(run));
  const finished = await until(
    async () => {
      const view = await http("GET", `/v1/runs/${runId}`, { token });
      const status = view.json?.run?.status;
      if (status === "failed") throw new Error(`chat run failed: ${view.json?.run?.error ?? "no error given"}`);
      return status === "completed" ? view.json.run : null;
    },
    { timeout: 30_000, label: "chat run to complete" }
  );
  const text = String(finished.output?.text ?? "");
  check(
    "runs: chat completes within 30s with non-empty text",
    text.trim().length > 0,
    `${Date.now() - startedAt}ms, ${text.length} chars · ${text.slice(0, 48)}`
  );

  // 6. SSE — the journal is replayable over the wire, with the right content type
  const sse = await http("GET", `/v1/runs/${runId}/events?after=0&follow=0`, { token, timeout: 15_000 });
  const contentType = sse.res.headers.get("content-type") ?? "";
  const types = [...sse.text.matchAll(/^event:\s*(.+)$/gm)].map((m) => m[1].trim()).filter((t) => t !== "stream.end");
  check(
    "sse: text/event-stream with >=3 events including run.completed",
    contentType.includes("text/event-stream") && types.length >= 3 && types.includes("run.completed"),
    `${contentType || "no content-type"} · ${types.length} events: ${types.slice(0, 6).join(", ")}`
  );
  // 7. usage — the bill is visible, in the units the deployment meters in
  const usage = await http("GET", "/v1/usage?window=month", { token });
  const cost = usage.json?.user?.cost_micros ?? usage.json?.app?.cost_micros;
  check(
    "usage: returns a window and a numeric cost",
    usage.status === 200 && typeof usage.json?.window === "string" && typeof cost === "number",
    `${brief(usage)} window=${usage.json?.window} cost=${cost}µ$`
  );

  // 8. ledger — the audit hash chain verifies end to end (nested under `verification`)
  const ledger = await http("GET", "/v1/ledger?verify=1", { token });
  const chain = ledger.json?.verification ?? ledger.json;
  check(
    "ledger: chain verifies",
    ledger.status === 200 && chain?.valid === true,
    `${brief(ledger)} valid=${chain?.valid} checked=${chain?.checked}`
  );

  console.log(`\n\x1b[32mPASS\x1b[0m — smoke: ${results.length}/${results.length} checks against ${API}`);
  process.exit(0);
} catch (err) {
  console.error(`\n\x1b[31mFAIL\x1b[0m — ${err.message}`);
  console.error(`\x1b[2m${results.filter((r) => r.ok).length}/${results.length} checks passed before stopping\x1b[0m`);
  process.exit(1);
}
