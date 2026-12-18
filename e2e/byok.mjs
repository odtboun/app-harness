#!/usr/bin/env node
/**
 * Item 5: hosted hardening — tenant keys at rest, per-app caps, per-app rate.
 *
 * Runs against a live deployment with `HARNESS_MASTER_KEY` set (BYOK) and uses a
 * throwaway app so the daily cap and the 1 rps bucket cannot disturb anything else.
 *
 *   ADMIN_KEY=… node e2e/byok.mjs
 */
import "./env.mjs";
import { report } from "./report.mjs";
const API = process.env.HARNESS_API ?? "http://localhost:8080";
const ADMIN_KEY = process.env.ADMIN_KEY ?? "";
const SLUG = `byok-e2e-${Date.now().toString(36).slice(-5)}`;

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
  // the OpenAI surface authenticates with a Bearer key, the admin surface with x-secret-key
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

// A throwaway app: caps and buckets are per app, and this keeps the assertion honest.
const created = await call("POST", "/v1/admin/apps", {
  admin: ADMIN_KEY,
  body: {
    name: "BYOK e2e",
    slug: SLUG,
    config: { limits: { runs_per_day: 2, rps: 50 } },
  },
});
if (created.status !== 200) {
  console.error(`could not create the throwaway app: ${created.status} ${created.text}`);
  process.exit(1);
}
const appId = created.json.id;
const sk = created.json.secret_key;

const put = await call("PUT", `/v1/admin/apps/${appId}/secrets/llm_api_key`, {
  secret: sk,
  body: { value: "sk-or-v1-e2e-value-0123456789" },
});
check(
  "a tenant key is stored and stamped with a master-key version",
  put.status === 200 && Number.isInteger(put.json?.key_version),
  `status=${put.status} version=${put.json?.key_version}`
);

const list = await call("GET", `/v1/admin/apps/${appId}/secrets`, { secret: sk });
const entry = (list.json?.secrets ?? []).find((s) => s.name === "llm_api_key");
check(
  "listing shows the name and version, never the value",
  list.status === 200 && Boolean(entry) && !JSON.stringify(list.json).includes("sk-or-v1-e2e"),
  `status=${list.status} names=${(list.json?.secrets ?? []).map((s) => s.name).join(",")}`
);

const verify = await call("POST", `/v1/admin/apps/${appId}/secrets/llm_api_key/verify`, { secret: sk });
check(
  "the deployment can decrypt its own tenant key",
  verify.status === 200 && verify.json?.readable === true && verify.json?.bytes > 0,
  `readable=${verify.json?.readable} bytes=${verify.json?.bytes}`
);

// ── per-app daily cap, enforced before dispatch ─────────────────────────────
const ask = (rps) =>
  call("POST", "/v1/chat/completions", {
    bearer: sk,
    body: { model: "mock", messages: [{ role: "user", content: `cap check ${rps}` }] },
  });
const first = await ask(1);
const second = await ask(2);
check(
  "an app-level daily cap refuses the third run before it is queued",
  first.status === 200 && second.status === 200,
  `first=${first.status} second=${second.status}`
);
const third = await ask(3);
// OpenAI's vocabulary on this surface: 402 + insufficient_quota. Our own code
// (`quota_exceeded`) is what the SDK and /v1/runs return.
check(
  "the call over the cap is a 402 insufficient_quota, before it is queued",
  third.status === 402 && third.json?.error?.code === "insufficient_quota",
  `status=${third.status} code=${third.json?.error?.code}`
);

// ── per-app rate, independent of the cap ────────────────────────────────────
await call("DELETE", `/v1/admin/apps/${appId}/secrets/llm_api_key`, { secret: sk });
// limits are operator-owned: the app's own secret key may not raise its own caps,
// the bootstrap admin key may
const selfRaise = await call("PATCH", `/v1/admin/apps/${appId}`, {
  secret: sk,
  body: { config: { limits: { rps: 1, runs_per_day: 0 } } },
});
check(
  "an app secret key cannot change its own limits",
  selfRaise.status === 403 && selfRaise.json?.error?.code === "forbidden",
  `status=${selfRaise.status} code=${selfRaise.json?.error?.code}`
);
await call("PATCH", `/v1/admin/apps/${appId}`, {
  admin: ADMIN_KEY,
  body: { config: { limits: { rps: 1, runs_per_day: 0 } } },
});
const burst = await Promise.all(Array.from({ length: 8 }, () => ask("burst")));
const limited = burst.filter((r) => r.status === 429);
check(
  "a per-app bucket throttles a burst with 429 rate_limit_exceeded",
  limited.length > 0 && limited[0].json?.error?.code === "rate_limit_exceeded",
  `429s=${limited.length}/${burst.length}`
);

// ── the secret is gone, and so is the app ──────────────────────────────────
const gone = await call("GET", `/v1/admin/apps/${appId}/secrets`, { secret: sk });
check("deleting a secret removes it from the list", gone.json?.secrets?.length === 0, `remaining=${gone.json?.secrets?.length}`);

const removed = await call("DELETE", `/v1/admin/apps/${appId}?confirm=${SLUG}`, { admin: ADMIN_KEY });
check("the throwaway app is deleted", removed.status === 200, `status=${removed.status}`);

report("byok", results, failures);
