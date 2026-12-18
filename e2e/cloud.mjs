#!/usr/bin/env node
/**
 * Cloud-plan engine primitives: `runs_per_month`, `storage_bytes` + artifact delete,
 * the limits/plan patch guard, and operator (x-admin-key) read access.
 *
 * Runs against a live deployment with ADMIN_KEY set. Every app here is a throwaway
 * with its own slug so caps never collide with the demo apps.
 *
 *   ADMIN_KEY=… node e2e/cloud.mjs
 */
import "./env.mjs";
import { report } from "./report.mjs";
const API = process.env.HARNESS_API ?? "http://localhost:8080";
const ADMIN_KEY = process.env.ADMIN_KEY ?? "";

const results = [];
let failures = 0;
function check(name, ok, detail = "") {
  results.push({ name, ok, detail });
  if (!ok) failures++;
  console.log(`${ok ? "\x1b[32m✓\x1b[0m" : "\x1b[31m✗\x1b[0m"} ${name}${detail ? `  \x1b[2m${detail}\x1b[0m` : ""}`);
}

async function call(method, url, { admin, secret, bearer, body } = {}) {
  const headers = { "content-type": "application/json" };
  if (admin) headers["x-admin-key"] = admin;
  if (secret) headers["x-secret-key"] = secret;
  if (bearer) headers.authorization = `Bearer ${bearer}`;
  const res = await fetch(`${API}${url}`, {
    method,
    headers,
    body: body ? JSON.stringify(body) : undefined,
  });
  const text = await res.text();
  let json = null;
  try {
    json = JSON.parse(text);
  } catch {}
  return { status: res.status, json, text };
}

if (!ADMIN_KEY) {
  console.error("ADMIN_KEY is required");
  process.exit(2);
}

const stamp = Date.now().toString(36).slice(-6);
async function newApp(name, config) {
  const slug = `cloud-e2e-${name}-${stamp}`;
  const created = await call("POST", "/v1/admin/apps", {
    admin: ADMIN_KEY,
    body: { name: `Cloud ${name}`, slug, config },
  });
  if (created.status !== 200) {
    console.error(`could not create ${slug}: ${created.status} ${created.text}`);
    process.exit(1);
  }
  return { ...created.json, slug };
}
async function session(app, userId) {
  const out = await call("POST", "/v1/session", {
    body: { app_key: app.publishable_key, external_user_id: userId },
  });
  if (out.status !== 200 || !out.json?.token) {
    console.error(`session failed: ${out.status} ${out.text}`);
    process.exit(1);
  }
  return out.json.token;
}

// ── 1. runs_per_month ───────────────────────────────────────────────────────
const runApp = await newApp("runs", {
  plan: "hobby",
  limits: {
    runs_per_month: 2,
    runs_per_day_per_user: 50,
    monthly_credits_micros: 500_000_000,
    rps: 100,
  },
});
const token = await session(runApp, "monthly-cap-user");
const run1 = await call("POST", "/v1/runs", {
  bearer: token,
  body: { workflow: "chat", input: { message: "monthly cap probe 1" } },
});
const run2 = await call("POST", "/v1/runs", {
  bearer: token,
  body: { workflow: "chat", input: { message: "monthly cap probe 2" } },
});
check("the first two runs are accepted under runs_per_month=2", run1.status === 200 && run2.status === 200, `${run1.status}/${run2.status}`);
const run3 = await call("POST", "/v1/runs", {
  bearer: token,
  body: { workflow: "chat", input: { message: "monthly cap probe 3" } },
});
check(
  "the third run in the month is a typed 402 monthly_runs_exceeded",
  run3.status === 402 && run3.json?.error?.code === "monthly_runs_exceeded",
  `status=${run3.status} code=${run3.json?.error?.code}`
);

// ── 2. usage reports the plan, runs this month, and storage ──────────────────
const usage = await call("GET", "/v1/usage", { bearer: token });
check(
  "usage reports app.plan, runs_this_month, storage_bytes and storage_limit_bytes",
  usage.status === 200 &&
    usage.json?.app?.plan === "hobby" &&
    usage.json?.app?.runs_this_month === 2 &&
    typeof usage.json?.app?.storage_bytes === "number" &&
    usage.json?.app?.storage_limit_bytes === 0,
  `plan=${usage.json?.app?.plan} runs=${usage.json?.app?.runs_this_month} storage=${usage.json?.app?.storage_bytes}`
);

// ── 3. limits/plan are operator-owned; other config stays app-editable ──────
const selfRaise = await call("PATCH", `/v1/admin/apps/${runApp.id}`, {
  secret: runApp.secret_key,
  body: { config: { limits: { runs_per_month: 999_999 } } },
});
check(
  "an app secret key cannot raise its own limits",
  selfRaise.status === 403 && selfRaise.json?.error?.code === "forbidden",
  `status=${selfRaise.status}`
);
const selfPlan = await call("PATCH", `/v1/admin/apps/${runApp.id}`, {
  secret: runApp.secret_key,
  body: { config: { plan: "plus" } },
});
check("an app secret key cannot change its own plan", selfPlan.status === 403, `status=${selfPlan.status}`);
const selfBrand = await call("PATCH", `/v1/admin/apps/${runApp.id}`, {
  secret: runApp.secret_key,
  body: { config: { branding: { primary: "#111111" } } },
});
check("an app secret key may still patch non-plan config", selfBrand.status === 200, `status=${selfBrand.status}`);
const opRaise = await call("PATCH", `/v1/admin/apps/${runApp.id}`, {
  admin: ADMIN_KEY,
  body: { config: { limits: { runs_per_month: 500, runs_per_day_per_user: 50, monthly_credits_micros: 500_000_000, rps: 100 } } },
});
const afterOp = await call("POST", "/v1/runs", {
  bearer: token,
  body: { workflow: "chat", input: { message: "after operator raised the cap" } },
});
check(
  "the operator (x-admin-key) can raise limits and the next run is accepted",
  opRaise.status === 200 && afterOp.status === 200,
  `patch=${opRaise.status} run=${afterOp.status}`
);

// ── 4. operator read access without the app secret ──────────────────────────
const opRead = await call("GET", `/v1/admin/apps/${runApp.id}/overview`, { admin: ADMIN_KEY });
check(
  "the operator can read an app's overview with x-admin-key alone",
  opRead.status === 200 && opRead.json?.app_id === runApp.id,
  `status=${opRead.status}`
);
const badRead = await call("GET", `/v1/admin/apps/${runApp.id}/overview`, { admin: "wrong-key" });
check("an app overview without the app secret or admin key is refused", badRead.status === 401, `status=${badRead.status}`);

// ── 5. storage_bytes, delete frees space ────────────────────────────────────
const pngHead = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);
const chunk = (n) => Buffer.concat([pngHead, Buffer.alloc(n - pngHead.length, 7)]);
const limit = 3000;
const storeApp = await newApp("storage", {
  plan: "hobby",
  limits: { storage_bytes: limit, runs_per_day_per_user: 50, monthly_credits_micros: 500_000_000, rps: 100 },
});
const storeToken = await session(storeApp, "storage-user");
const otherToken = await session(storeApp, "other-user");

const up1 = await call("POST", "/v1/attachments", {
  bearer: storeToken,
  body: { data: chunk(2000).toString("base64"), mime: "image/png", modality: "image", name: "a.png" },
});
const id1 = up1.json?.attachment?.id;
check(
  "an upload under the storage cap is accepted",
  up1.status === 201 && Boolean(id1) && up1.json?.attachment?.bytes === 2000,
  `status=${up1.status} bytes=${up1.json?.attachment?.bytes}`
);

const up2 = await call("POST", "/v1/attachments", {
  bearer: storeToken,
  body: { data: chunk(2000).toString("base64"), mime: "image/png", modality: "image", name: "b.png" },
});
check(
  "an upload that would exceed storage_bytes is a typed 402 storage_quota_exceeded",
  up2.status === 402 && up2.json?.error?.code === "storage_quota_exceeded",
  `status=${up2.status} code=${up2.json?.error?.code}`
);

const usage2 = await call("GET", "/v1/usage", { bearer: storeToken });
check(
  "usage reports stored bytes and the plan's storage limit",
  usage2.json?.app?.storage_bytes === 2000 && usage2.json?.app?.storage_limit_bytes === limit,
  `bytes=${usage2.json?.app?.storage_bytes} limit=${usage2.json?.app?.storage_limit_bytes}`
);

const foreignDelete = await call("DELETE", `/v1/artifacts/${id1}`, { bearer: otherToken });
check("a different user cannot delete this artifact", foreignDelete.status === 404, `status=${foreignDelete.status}`);

const del = await call("DELETE", `/v1/artifacts/${id1}`, { bearer: storeToken });
check(
  "the owning user deletes the artifact and the bytes are freed",
  del.status === 200 && del.json?.deleted === true && del.json?.freed_bytes === 2000,
  `status=${del.status} freed=${del.json?.freed_bytes}`
);
const usage3 = await call("GET", "/v1/usage", { bearer: storeToken });
check("storage_bytes drops to 0 after the delete", usage3.json?.app?.storage_bytes === 0, `bytes=${usage3.json?.app?.storage_bytes}`);

const up3 = await call("POST", "/v1/attachments", {
  bearer: storeToken,
  body: { data: chunk(2000).toString("base64"), mime: "image/png", modality: "image", name: "c.png" },
});
check("after freeing space the next upload is accepted", up3.status === 201, `status=${up3.status}`);

// ── 6. default test key prefixes ────────────────────────────────────────────
check(
  "new mid-test app keys carry the test prefixes",
  storeApp.publishable_key.startsWith("pk_test_") && storeApp.secret_key.startsWith("sk_test_"),
  `${storeApp.publishable_key.slice(0, 8)}…`
);

// ── cleanup ─────────────────────────────────────────────────────────────────
for (const app of [runApp, storeApp]) {
  await call("DELETE", `/v1/admin/apps/${app.id}?confirm=${app.slug}`, { admin: ADMIN_KEY });
}

report("cloud", results, failures);
process.exit(failures ? 1 : 0);
