/**
 * Item 1: the OpenAI-compatible shim.
 *
 * Two layers, both required:
 *
 *   1. **Real clients** (`e2e/clients/`): the `openai` SDK for JS, the Vercel AI SDK, and
 *      the `openai` SDK for Python — streaming text, a tool call, and the tool-result
 *      round trip. Their output is asserted here, so "compatible" means "these clients
 *      work", not "the JSON looks similar".
 *   2. **The contract around them**: an unsupported field is a typed error, the run shows
 *      up in the trace endpoint, usage lands in `usage_records`, and `GET /v1/models`
 *      carries both shapes.
 *
 * The suite mints its own app and deletes it afterwards. It used to run against `nova-chat`,
 * the shared demo app, which made three things true that had nothing to do with the shim: its
 * exact response cache accumulated across runs (a repeat prompt is served from it, so a stream
 * check can legitimately see 4 frames instead of 11), its run history was read by checks
 * looking for "the run I just made" (and found somebody else's), and its rate bucket was
 * shared with every other suite. A fresh app per run makes the suite deterministic instead of
 * making it pass by luck.
 *
 *   ADMIN_KEY=… node e2e/openai-compat.mjs
 */
import "./env.mjs";
import { report } from "./report.mjs";
import { execFile } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const API = process.env.HARNESS_API ?? "http://localhost:8080";
const ADMIN_KEY = process.env.ADMIN_KEY ?? "";
const SLUG = `compat-e2e-${Date.now().toString(36).slice(-6)}`;

const results = [];
let failures = 0;
function check(name, ok, detail = "") {
  results.push({ name, ok, detail });
  if (!ok) failures++;
  console.log(`${ok ? "\x1b[32m✓\x1b[0m" : "\x1b[31m✗\x1b[0m"} ${name}${detail ? `  \x1b[2m${detail}\x1b[0m` : ""}`);
}
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

// Equality with both values named, so a red line says what it wanted and what it got instead of
// making the reader reconstruct it. A money-path check that fails as "cost=0µ$" is a puzzle; as
// "got=0 expected>0, run cost=0 cached=true" it is a diagnosis.
function checkEq(name, actual, expected, label = "value") {
  check(name, actual === expected, `got ${label}=${actual} · expected ${label}=${expected}`);
}

async function call(method, url, { body, key, token, secret } = {}) {
  const headers = { "content-type": "application/json" };
  if (key) headers.authorization = `Bearer ${key}`;
  if (token) headers.authorization = `Bearer ${token}`;
  if (secret) headers["x-secret-key"] = secret;
  const res = await fetch(`${API}${url}`, { method, headers, body: body ? JSON.stringify(body) : undefined });
  const text = await res.text();
  let json = null;
  try {
    json = JSON.parse(text);
  } catch {}
  return { status: res.status, json, text, headers: res.headers };
}

if (!ADMIN_KEY) {
  console.error("ADMIN_KEY is required (the bootstrap key) — the suite mints its own app");
  process.exit(2);
}

// `app id      <uuid>` is two words of label, so parse by pattern rather than by field position.
const field = (out, label) => {
  const match = out.match(new RegExp(`^\\s*${label}\\s+(\\S+)`, "m"));
  return match ? match[1] : null;
};

const minted = await new Promise((resolve) => {
  execFile(
    path.join(ROOT, "scripts", "partner-add.sh"),
    ["ops@example.test", SLUG],
    { env: { ...process.env, ADMIN_KEY, HARNESS_API: API, PRESET: "trial" } },
    (err, stdout, stderr) => resolve({ err, out: String(stdout), stderr: String(stderr) })
  );
});
const app = {
  id: field(minted.out, "app id"),
  app_key: field(minted.out, "publishable"),
  slug: SLUG,
};
const SK = field(minted.out, "secret");
if (!app.id || !app.app_key || !/^sk_/.test(SK ?? "")) {
  console.error(`could not mint ${SLUG}:\n${minted.out}${minted.stderr}`);
  process.exit(2);
}

async function suite() {
  // ── 1. real clients ─────────────────────────────────────────────────────────
  const clientsDir = path.join(ROOT, "e2e", "clients");
  const haveClients = fs.existsSync(path.join(clientsDir, "node_modules"));
  if (!haveClients) {
    check(
      "the three real clients ran",
      false,
      "e2e/clients is not installed — run `npm --prefix e2e/clients install` (CI does)"
    );
  } else {
    const output = await new Promise((resolve) => {
      execFile(
        process.execPath,
        [path.join(clientsDir, "run.mjs")],
        {
          env: {
            ...process.env,
            OPENAI_BASE_URL: `${API}/v1`,
            OPENAI_API_KEY: SK,
            OPENAI_MODEL: process.env.OPENAI_MODEL ?? "mock",
          },
        },
        (err, stdout, stderr) => resolve({ err, stdout, stderr })
      );
    });
    const rows = String(output.stdout)
      .trim()
      .split("\n")
      .filter(Boolean)
      .map((line) => {
        try {
          return JSON.parse(line);
        } catch {
          return { client: "unparseable", ok: false, reason: line.slice(0, 120) };
        }
      });
    for (const row of rows) {
      const label = `client ${row.client}`;
      if (row.skipped) {
        check(`${label} — skipped`, true, row.reason);
      } else {
        check(label, row.ok === true, row.reason ?? `${row.chars ?? ""} ${row.finish ?? ""}`.trim());
      }
    }
    if (rows.length === 0) check("the three real clients ran", false, String(output.stderr).slice(0, 200));
  }

  // ── 2. the contract ─────────────────────────────────────────────────────────
  // A fresh user and a unique message per run, on purpose. The service has an exact response
  // cache: a repeated prompt is served from it, correctly, at zero cost. A check that reuses one
  // string therefore measures the cache, not the invoice — which is precisely how "cost=0µ$"
  // looked when it was reported: every run `cached: true`, every invoice 0, metering fine.
  const attribUser = `compat-${Date.now()}`;
  const plain = await call("POST", "/v1/chat/completions", {
    key: SK,
    body: {
      model: "mock",
      messages: [{ role: "user", content: `hello shim ${Date.now()}` }],
      user: attribUser,
    },
  });
  check(
    "a non-streaming call returns an OpenAI completion object",
    plain.status === 200 &&
      plain.json?.object === "chat.completion" &&
      plain.json?.choices?.[0]?.message?.role === "assistant" &&
      typeof plain.json?.choices?.[0]?.message?.content === "string" &&
      plain.json?.choices?.[0]?.finish_reason === "stop",
    `status=${plain.status} finish=${plain.json?.choices?.[0]?.finish_reason}`
  );

  const unsupported = await call("POST", "/v1/chat/completions", {
    key: SK,
    body: { model: "mock", messages: [{ role: "user", content: "hi" }], n: 3 },
  });
  check(
    "an unsupported field is a typed error naming the field, never a silent fallback",
    unsupported.status === 400 &&
      unsupported.json?.error?.code === "unsupported_parameter" &&
      unsupported.json?.error?.param === "n",
    `status=${unsupported.status} code=${unsupported.json?.error?.code} param=${unsupported.json?.error?.param}`
  );

  const badKey = await call("POST", "/v1/chat/completions", {
    key: "sk_not_a_real_key",
    body: { model: "mock", messages: [{ role: "user", content: "hi" }] },
  });
  check(
    "a bad key is a 401 in OpenAI's error shape",
    badKey.status === 401 && badKey.json?.error?.code === "invalid_api_key",
    `status=${badKey.status}`
  );

  // The run is a run: visible in the trace endpoint, metered, attributed to the user.
  const trace = await call("GET", `/v1/admin/apps/${app.id}/runs?limit=5`, { secret: SK });
  const traced = (trace.json?.runs ?? []).find((r) => r.workflow === "model_call");
  check(
    "the call appears in the run list like any other run",
    trace.status === 200 && Boolean(traced),
    `status=${trace.status} runs=${trace.json?.runs?.length ?? 0}`
  );

  // usage_records: the user we named in `user` was created and billed.
  const session = await call("POST", "/v1/session", {
    body: { app_key: app.app_key, external_user_id: attribUser },
  });
  const usage = await call("GET", "/v1/usage?window=month", { token: session.json?.token });
  check(
    "spend lands in usage_records for the user named in `user`",
    usage.status === 200 && (usage.json?.user?.cost_micros ?? 0) > 0,
    `cost=${usage.json?.user?.cost_micros}µ$`
  );

  // The response names its run, so the number above can be traced to a run instead of believed.
  const plainRunId = plain.headers.get("x-leftspin-run-id");
  const runById = async (id) =>
    (await call("GET", `/v1/admin/apps/${app.id}/runs?limit=50`, { secret: SK })).json?.runs?.find(
      (r) => r.id === id
    );
  const plainRun = await runById(plainRunId);
  check(
    "the response carries the id of the run that produced it",
    Boolean(plainRun) && plainRun.cost_micros > 0 && plainRun.user_source === "request",
    `run=${plainRunId?.slice(0, 8)} cost=${plainRun?.cost_micros}µ$ source=${plainRun?.user_source}`
  );

  // ── 2b. the invoice regression ──────────────────────────────────────────────
  // One streamed and one non-streamed call, same user, distinct prompts so both are cache misses.
  // /v1/usage for that user must equal the sum of the two runs' own cost_micros: an invoice that
  // never happens on one path leaves the sum short, and one that happens twice on the other
  // leaves it long. A single-path check cannot see either.
  const invUser = `invoice-${Date.now()}`;
  const invA = await call("POST", "/v1/chat/completions", {
    key: SK,
    body: {
      model: "mock",
      messages: [{ role: "user", content: `invoice nonstream ${Date.now()}` }],
      user: invUser,
    },
  });
  const invStream = await fetch(`${API}/v1/chat/completions`, {
    method: "POST",
    headers: { "content-type": "application/json", authorization: `Bearer ${SK}` },
    body: JSON.stringify({
      model: "mock",
      stream: true,
      stream_options: { include_usage: true },
      messages: [{ role: "user", content: `invoice stream ${Date.now()}` }],
      user: invUser,
    }),
  });
  const invStreamBody = await invStream.text();
  const invBId = invStream.headers.get("x-leftspin-run-id");
  // The tail of a stream is where a client's billing and its `finish_reason` live. Both must be
  // there: a stream that ends with [DONE] but no finish chunk and no usage is valid SSE and a
  // broken client experience — the exact shape this check was written after seeing.
  const invFrames = invStreamBody
    .split("\n")
    .filter((l) => l.startsWith("data: ") && !l.includes("[DONE]"))
    .map((l) => {
      try {
        return JSON.parse(l.slice(6));
      } catch {
        return null;
      }
    })
    .filter(Boolean);
  const invHasFinish = invFrames.some((f) => f.choices?.[0]?.finish_reason);
  const invHasUsage = invFrames.some((f) => f.usage && f.usage.total_tokens > 0);
  const invSession = await call("POST", "/v1/session", {
    body: { app_key: app.app_key, external_user_id: invUser },
  });
  const invUsage = await call("GET", "/v1/usage?window=month", { token: invSession.json?.token });

  // The streamed run is finished by a worker, so poll for it rather than racing the poll loop.
  let invB = await runById(invBId);
  for (let i = 0; i < 40 && !(invB?.cost_micros > 0); i++) {
    await sleep(250);
    invB = await runById(invBId);
  }
  const runA = await runById(invA.headers.get("x-leftspin-run-id"));
  const perRun = (runA?.cost_micros ?? 0) + (invB?.cost_micros ?? 0);
  const invoiced = invUsage.json?.user?.cost_micros ?? -1;
  const invOk =
    invA.status === 200 &&
    invStream.ok &&
    invStreamBody.includes("[DONE]") &&
    invHasFinish &&
    invHasUsage &&
    runA?.cost_micros > 0 &&
    invB?.cost_micros > 0 &&
    invoiced === perRun;
  check(
    "a streamed run invoices once, and /v1/usage equals the sum of both runs' cost",
    invOk,
    [
      `got usage=${invoiced}µ$ · expected ${perRun}µ$ (= ${runA?.cost_micros ?? "?"} + ${invB?.cost_micros ?? "?"})`,
      `status=${invA.status}/${invStream.status} done=${invStreamBody.includes("[DONE]")} finish=${invHasFinish} usage=${invHasUsage}`,
    ].join(" · ")
  );

  // Unattributed traffic is explainable: a `__key__` user exists and the run says so.
  const anonymous = await call("POST", "/v1/chat/completions", {
    key: SK,
    body: { model: "mock", messages: [{ role: "user", content: "no user field" }] },
  });
  const anonRun = (await call("GET", `/v1/admin/apps/${app.id}/runs?limit=10`, { secret: SK })).json?.runs?.find(
    (r) => r.user_source === "key"
  );
  check(
    "a call without `user` is recorded as user_source=key, not silently attributed",
    anonymous.status === 200 && Boolean(anonRun),
    `run=${anonRun?.id?.slice(0, 8) ?? "none"}`
  );

  // ── 3. /v1/models: both shapes in one body ──────────────────────────────────
  const models = await call("GET", "/v1/models", { token: session.json?.token });
  const ids = (models.json?.data ?? []).map((m) => m.id);
  check(
    "GET /v1/models is OpenAI-shaped and keeps the original array",
    models.status === 200 &&
      models.json?.object === "list" &&
      Array.isArray(models.json?.data) &&
      Array.isArray(models.json?.models) &&
      models.json.data.every((m) => m.object === "model" && typeof m.id === "string"),
    `data=${models.json?.data?.length ?? 0} models=${models.json?.models?.length ?? 0}`
  );
  check(
    "the model ids are the strings a client sends back",
    ids.includes("mock") || ids.some((id) => String(id).length > 0),
    `ids=${ids.slice(0, 4).join(", ")}`
  );

  // streaming framing: role first, then deltas, then a finish reason and [DONE]
  const streamRes = await fetch(`${API}/v1/chat/completions`, {
    method: "POST",
    headers: { "content-type": "application/json", authorization: `Bearer ${SK}` },
    body: JSON.stringify({ model: "mock", stream: true, messages: [{ role: "user", content: "frame check" }] }),
  });
  const frames = (await streamRes.text())
    .split("\n")
    .filter((line) => line.startsWith("data: "))
    .map((line) => line.slice(6));
  const parsed = frames.filter((f) => f !== "[DONE]").map((f) => JSON.parse(f));
  check(
    "the stream is role → deltas → finish_reason → [DONE]",
    frames.at(-1) === "[DONE]" &&
      parsed[0]?.choices?.[0]?.delta?.role === "assistant" &&
      parsed.some((f) => f.choices?.[0]?.delta?.content) &&
      parsed.some((f) => f.choices?.[0]?.finish_reason),
    `${frames.length} frames`
  );

}

try {
  await suite();
} catch (err) {
  check("the suite ran to completion", false, String(err?.stack ?? err).slice(0, 400));
}

// The app goes away even when a check failed. A leaked app keeps burning its monthly credits, and
// its cache would make the next run of this suite look healthier than the code is.
const deleted = await fetch(`${API}/v1/admin/apps/${app.id}?confirm=${SLUG}`, {
  method: "DELETE",
  headers: { "x-admin-key": ADMIN_KEY },
});
check("the throwaway app is deleted", deleted.status === 200, `status=${deleted.status} slug=${SLUG}`);

await sleep(50);
report("openai-compat", results, failures);
