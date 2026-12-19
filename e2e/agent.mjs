#!/usr/bin/env node
/**
 * Hosted agent + tool-calling suite.
 *
 * Exercises the new `workflow: "agent"` path end-to-end against the live stack:
 *   - HTTP tools: HMAC-signed, schema-checked, intent-before-effect, metered
 *   - approvals before side effects (approve and reject)
 *   - client-executed tools: suspend → app result → resume + answer
 *   - tool failures are model-visible errors, not failed runs
 *   - bounded loop ceiling
 *   - no secret ever appears in the journal / run view
 *
 * Mints its own throwaway app and deletes it afterwards.
 *
 *   node e2e/agent.mjs
 */
import "./env.mjs";
import { report } from "./report.mjs";
import { execFile, execFileSync } from "node:child_process";
import crypto from "node:crypto";
import http from "node:http";
import path from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const API = process.env.HARNESS_API ?? "http://localhost:8080";
const ADMIN_KEY = process.env.ADMIN_KEY ?? "";
const SLUG = `agent-e2e-${Date.now().toString(36).slice(-6)}`;
const TOOL_SECRET = "agent-e2e-shared-secret";

const results = [];
let failures = 0;
function check(name, ok, detail = "") {
  results.push({ name, ok, detail });
  if (!ok) failures++;
  console.log(`${ok ? "\x1b[32m✓\x1b[0m" : "\x1b[31m✗\x1b[0m"} ${name}${detail ? `  \x1b[2m${detail}\x1b[0m` : ""}`);
}
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

if (!ADMIN_KEY) {
  console.error("ADMIN_KEY is required (the bootstrap key) — the suite mints its own app");
  process.exit(2);
}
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

async function call(method, url, { body, token, secret, admin } = {}) {
  const headers = { "content-type": "application/json" };
  if (token) headers.authorization = `Bearer ${token}`;
  if (secret) headers["x-secret-key"] = secret;
  if (admin) headers["x-admin-key"] = admin;
  const res = await fetch(`${API}${url}`, {
    method,
    headers,
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  const text = await res.text();
  let json = null;
  try {
    json = JSON.parse(text);
  } catch {}
  return { status: res.status, json, text };
}

async function session(externalId) {
  const out = await call("POST", "/v1/session", {
    body: { app_key: app.app_key, external_user_id: externalId ?? `agent-${Date.now()}-${Math.random().toString(36).slice(2, 6)}` },
  });
  if (out.status !== 200) throw new Error(`session failed: ${out.status} ${out.text}`);
  return out.json.token;
}

async function putContext(tools, system = "You are the test agent. Use tools when asked.") {
  const out = await call("POST", `/v1/admin/apps/${app.id}/context`, {
    secret: SK,
    body: { spec: { system, policy: {}, tools }, activate: true },
  });
  if (out.status !== 200) throw new Error(`put context: ${out.status} ${out.text}`);
  return out.json;
}

async function createAgent(token, message, extra = {}, top = {}) {
  const out = await call("POST", "/v1/runs", {
    token,
    body: { workflow: "agent", input: { message, ...extra }, ...top },
  });
  if (out.status !== 200) throw new Error(`create agent run: ${out.status} ${out.text}`);
  return out.json.run_id;
}

function canonicalJson(value) {
  if (value === null) return "null";
  if (Array.isArray(value)) return `[${value.map(canonicalJson).join(",")}]`;
  if (typeof value === "object") {
    return `{${Object.keys(value)
      .sort()
      .map((k) => `${JSON.stringify(k)}:${canonicalJson(value[k])}`)
      .join(",")}}`;
  }
  return JSON.stringify(value);
}
function idempotencyKey(runId, step, tool, args) {
  return crypto.createHash("sha256").update(canonicalJson({ runId, step, tool, args })).digest("hex");
}
function sql(query) {
  const url = process.env.DATABASE_ADMIN_URL;
  if (!url) throw new Error("DATABASE_ADMIN_URL is required for recovery checks");
  execFileSync("psql", [url, "-v", "ON_ERROR_STOP=1", "-tA", "-c", query], { stdio: ["ignore", "pipe", "pipe"] });
}

async function waitRun(token, runId, wanted, timeoutMs = 30_000) {
  const started = Date.now();
  while (Date.now() - started < timeoutMs) {
    const view = await call("GET", `/v1/runs/${runId}`, { token });
    const status = view.json?.run?.status;
    if (wanted.includes(status)) return view.json;
    if (status === "failed" && !wanted.includes("failed")) {
      throw new Error(`run failed: ${view.json?.run?.error}`);
    }
    await sleep(250);
  }
  throw new Error(`timeout waiting for run ${runId} to reach ${wanted.join("/")}`);
}

async function events(runId) {
  const out = await call("GET", `/v1/admin/apps/${app.id}/runs/${runId}/events?after=0`, { secret: SK });
  return out.json?.events ?? [];
}

async function putSecret(name, value) {
  const out = await call("PUT", `/v1/admin/apps/${app.id}/secrets/${name}`, {
    secret: SK,
    body: { value },
  });
  if (out.status !== 200) throw new Error(`put secret ${name}: ${out.status} ${out.text}`);
}

// ── local tool server ───────────────────────────────────────────────────────
const observed = [];
let active = 0;
let maxActive = 0;
const toolResults = new Map();
const server = http.createServer(async (req, res) => {
  const chunks = [];
  for await (const c of req) chunks.push(c);
  const raw = Buffer.concat(chunks).toString("utf8");
  let body = {};
  try {
    body = JSON.parse(raw);
  } catch {
    res.writeHead(400, { "content-type": "application/json" });
    res.end(JSON.stringify({ error: "bad json" }));
    return;
  }
  const ts = req.headers["x-leftspin-timestamp"];
  const sig = req.headers["x-leftspin-signature"];
  const expected =
    "sha256=" + crypto.createHmac("sha256", TOOL_SECRET).update(`${ts}.${raw}`).digest("hex");
  const signatureOk = sig === expected;
  observed.push({
    action: body.action,
    tool: body.tool,
    args: body.args,
    idempotency_key: body.idempotency_key,
    call_id: body.call_id,
    run_id: body.run_id,
    user: body.user,
    signatureOk,
    headers: {
      idem: req.headers["idempotency-key"],
      action: req.headers["x-leftspin-action"],
    },
  });
  const json = (status, value) => {
    res.writeHead(status, { "content-type": "application/json" });
    res.end(JSON.stringify(value));
  };
  if (!signatureOk) return json(401, { error: "bad signature" });
  if (body.action === "reconcile") {
    const key = body.idempotency_key;
    if (toolResults.has(key)) return json(200, { found: true, result: toolResults.get(key) });
    return json(200, { found: false });
  }
  if (body.tool === "failing") return json(500, { error: "endpoint exploded" });
  if (String(body.args?.query ?? "").startsWith("parallel")) {
    active += 1;
    maxActive = Math.max(maxActive, active);
    await sleep(250);
    active -= 1;
  }
  const key = body.idempotency_key;
  const result =
    body.tool === "book"
      ? { booked: true, ref: "BK-123", query: body.args?.query ?? null }
      : { ok: true, echoed: body.args?.query ?? null, tool: body.tool, idempotency_key: key };
  toolResults.set(key, result);
  return json(200, result);
});
await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
const port = server.address().port;
const endpoint = `http://127.0.0.1:${port}/tool`;

const echoSchema = {
  type: "object",
  properties: { query: { type: "string", minLength: 1 } },
  required: ["query"],
  additionalProperties: false,
};
const echoTool = {
  name: "echo",
  description: "Echo a query back to the user.",
  schema: echoSchema,
  mode: "idempotent",
  executor: "http",
  endpoint,
  secret: "tool_secret",
  timeout_ms: 3000,
  max_result_bytes: 8192,
  cost_micros: 7,
};

async function suite() {
  await putSecret("tool_secret", TOOL_SECRET);

  // ── 1. HTTP tool loop, signed + journaled + metered ─────────────────────
  const ctx1 = await putContext([echoTool]);
  const token = await session("agent-http");
  const run1 = await createAgent(token, "hello agent");
  const view1 = await waitRun(token, run1, ["completed"]);
  const calls1 = observed.filter((c) => c.tool === "echo" && c.run_id === run1);
  check("HTTP tool run completes a two-round loop", view1.run?.output?.text?.length > 0, view1.run?.output?.text?.slice(0, 60));
  check("the model round-trip executed the HTTP tool once", calls1.length === 1, `calls=${calls1.length}`);
  check("the tool endpoint received a valid HMAC signature", calls1[0]?.signatureOk === true, String(calls1[0]?.signatureOk));
  check("the tool endpoint received the idempotency key header", calls1[0]?.headers?.idem === calls1[0]?.idempotency_key, calls1[0]?.headers?.idem?.slice(0, 12));
  check("the tool call is recorded in the run view", view1.tool_calls?.length === 1 && view1.tool_calls[0].status === "completed", `tool_calls=${view1.tool_calls?.length}`);
  check("the tool call is recorded in the run output trace", view1.run?.output?.tool_calls?.[0]?.status === "completed", JSON.stringify(view1.run?.output?.tool_calls?.[0]?.status));
  check("tool result is visible to the model", view1.run?.output?.text != null, "final answer present");
  const ev1 = await events(run1);
  const types1 = ev1.map((e) => e.type);
  check("events include tool.call then tool.completed", types1.includes("tool.call") && types1.includes("tool.completed"), types1.filter((t) => t.startsWith("tool.")).join(","));
  check("usage records the tool call and its price", (view1.usage ?? []).some((u) => u.kind === "tool" && u.unit === "call" && Number(u.cost_micros) === 7), JSON.stringify(view1.usage ?? []));
  check("the run keeps the context prefix hash", view1.run?.app_prefix_hash === ctx1.app_prefix_hash, `run=${view1.run?.app_prefix_hash?.slice(0, 10)} ctx=${ctx1.app_prefix_hash?.slice(0, 10)}`);
  const serialized = JSON.stringify({ view: view1, events: ev1 });
  check("the tool secret never reaches the journal or run view", !serialized.includes(TOOL_SECRET), "secret absent");

  // ── 2. bounded loop: max_rounds=1 refuses before a side effect ──────────
  const before = observed.filter((c) => c.tool === "echo").length;
  const run2 = await createAgent(token, "budget check", { max_rounds: 1 });
  const view2 = await waitRun(token, run2, ["failed"]);
  check("max_rounds stops a model that asks for another tool", String(view2.run?.error ?? "").includes("tool_loop_exceeded"), view2.run?.error?.slice(0, 80));
  check("the refused round did not execute the tool", observed.filter((c) => c.tool === "echo").length === before, "no extra tool call");

  // ── 3. tool endpoint failure is a model-visible error, run completes ────
  await putContext([
    {
      name: "failing",
      description: "A tool whose endpoint fails.",
      schema: echoSchema,
      mode: "idempotent",
      executor: "http",
      endpoint,
      secret: "tool_secret",
      timeout_ms: 3000,
    },
  ]);
  const run3 = await createAgent(token, "try the failing tool");
  const view3 = await waitRun(token, run3, ["completed"]);
  check("a failing tool does not fail the whole run", view3.run?.status === "completed", view3.run?.status);
  check("the failed tool call is marked failed", view3.tool_calls?.[0]?.status === "failed" && String(view3.tool_calls?.[0]?.error ?? "").includes("500"), view3.tool_calls?.[0]?.error?.slice(0, 60));
  check("the model still produced a final answer", Boolean(view3.run?.output?.text), "answer present");

  // ── 3b. two tool calls in one round ─────────────────────────────────────
  await putContext([
    { ...echoTool, name: "alpha_tool", description: "First of two tools." },
    { ...echoTool, name: "zulu_tool", description: "Second of two tools." },
  ]);
  const runMulti = await createAgent(token, "[multi] use both tools");
  const viewMulti = await waitRun(token, runMulti, ["completed"]);
  const multiCalls = observed.filter((c) => c.run_id === runMulti);
  check("two tool calls in one model round both execute", multiCalls.length === 2 && viewMulti.tool_calls?.length === 2, `calls=${multiCalls.length} rows=${viewMulti.tool_calls?.length}`);
  check("both tool results are fed back and the model finishes", viewMulti.run?.status === "completed" && viewMulti.run?.output?.tool_calls?.length === 2, `status=${viewMulti.run?.status}`);
  check("each call in the batch has its own idempotency key", new Set(multiCalls.map((c) => c.idempotency_key)).size === 2, "two distinct keys");
  check("safe HTTP calls in one round execute concurrently", maxActive >= 2, `max concurrent=${maxActive}`);

  // ── 3c. crash recovery by side-effect mode ──────────────────────────────
  // A scheduled run gives us a window to pre-insert the intent row a crashed
  // worker would have left behind, then let the real worker resume it.
  const recoveryTool = (mode) => ({
    ...echoTool,
    name: "recover",
    description: "Recovery drill tool.",
    mode,
    cost_micros: 0,
  });
  async function recoveryRun(mode, message, preseed = false) {
    await putContext([recoveryTool(mode)]);
    const tok = await session(`agent-recover-${mode}-${Date.now()}`);
    const runId = await createAgent(tok, message, {}, { schedule_at: new Date(Date.now() + 2500).toISOString() });
    const args = { query: message.slice(0, 40) };
    const key = idempotencyKey(runId, 0, "recover", args);
    if (preseed) toolResults.set(key, { recovered: true });
    const argsJson = JSON.stringify(args).replaceAll("'", "''");
    sql(
      `insert into tool_calls (app_id,user_id,run_id,round,idx,call_id,tool,args,mode,executor,idempotency_key,status,attempts,max_result_bytes)
       select app_id,user_id,id,0,0,'pre-crash-call','recover','${argsJson}'::jsonb,'${mode}','http','${key}','running',1,65536
         from runs where id='${runId}';`
    );
    return { tok, runId, view: await waitRun(tok, runId, mode === "unreconcilable" ? ["failed"] : ["completed"]), key };
  }
  const recIdem = await recoveryRun("idempotent", "recover idempotent");
  check("idempotent tool: a crashed intent is safely re-executed", recIdem.view.run?.status === "completed" && observed.filter((c) => c.run_id === recIdem.runId && c.action === "execute").length === 1, `status=${recIdem.view.run?.status}`);
  check("idempotent tool: the intent row finishes as completed", recIdem.view.tool_calls?.[0]?.status === "completed", recIdem.view.tool_calls?.[0]?.status);

  const recRec = await recoveryRun("reconcilable", "recover reconcilable", true);
  const recActions = observed.filter((c) => c.run_id === recRec.runId).map((c) => c.action);
  check("reconcilable tool: recovery asks reconcile before executing", recActions.includes("reconcile") && !recActions.includes("execute"), recActions.join(","));
  check("reconcilable tool: the recorded result is adopted", recRec.view.tool_calls?.[0]?.result?.recovered === true, JSON.stringify(recRec.view.tool_calls?.[0]?.result ?? null));

  const recUnrec = await recoveryRun("unreconcilable", "recover unreconcilable");
  check("unreconcilable tool: an in-flight intent fails as tool_indeterminate", String(recUnrec.view.run?.error ?? "").includes("tool_indeterminate"), recUnrec.view.run?.error?.slice(0, 80));
  check("unreconcilable tool: the endpoint is never called again", observed.filter((c) => c.run_id === recUnrec.runId && c.action === "execute").length === 0, "no execute after crash");

  // ── 4. client-executed tool: suspend → result → resume ──────────────────
  await putContext([
    {
      name: "device_contacts",
      description: "Look up a contact on the user's device.",
      schema: echoSchema,
      mode: "reconcilable",
      executor: "client",
      timeout_ms: 30000,
    },
  ]);
  const run4 = await createAgent(token, "find Ada in contacts");
  const wait4 = await waitRun(token, run4, ["waiting"]);
  const pending = wait4.tool_calls?.[0];
  check("a client tool parks the run in waiting", wait4.run?.status === "waiting" && pending?.status === "waiting", `status=${wait4.run?.status} tool=${pending?.status}`);
  check("the waiting event names the tool call", wait4.run?.waiting_on?.call_id === pending?.call_id && wait4.run?.waiting_on?.kind === "tool", JSON.stringify(wait4.run?.waiting_on ?? {}).slice(0, 90));
  check("the waiting event carries the call on the run view", wait4.tool_calls?.length === 1, `tool_calls=${wait4.tool_calls?.length}`);
  const ev4 = await events(run4);
  check("events include tool.call for the client", ev4.some((e) => e.type === "tool.call" && e.data?.call_id === pending?.call_id), "tool.call present");
  const submitted = await call("POST", `/v1/runs/${run4}/tools/${pending.call_id}/result`, {
    token,
    body: { result: { contacts: ["Ada Lovelace"] } },
  });
  check("submitting the client result returns ok", submitted.status === 200 && submitted.json?.status === "completed", `${submitted.status} ${submitted.text.slice(0, 80)}`);
  const view4 = await waitRun(token, run4, ["completed"]);
  check("the run resumes and completes after the client result", view4.run?.status === "completed" && view4.run?.output?.text?.length > 0, view4.run?.status);
  check("the client result is in the run trace", view4.run?.output?.tool_calls?.[0]?.result?.contacts?.[0] === "Ada Lovelace", JSON.stringify(view4.run?.output?.tool_calls?.[0]?.result ?? null));
  const dup = await call("POST", `/v1/runs/${run4}/tools/${pending.call_id}/result`, {
    token,
    body: { result: { contacts: ["Ada Lovelace"] } },
  });
  check("a duplicate client result is idempotent", dup.status === 200 && dup.json?.duplicate === true, `${dup.status} ${dup.text.slice(0, 60)}`);
  const ev4b = await events(run4);
  check("events include tool.completed after resume", ev4b.some((e) => e.type === "tool.completed"), "tool.completed present");

  // ── 5. approval gate: approve and reject ────────────────────────────────
  await putContext([
    {
      name: "book",
      description: "Book a flight; requires a human yes.",
      schema: echoSchema,
      mode: "unreconcilable",
      executor: "http",
      endpoint,
      secret: "tool_secret",
      approval: true,
      timeout_ms: 3000,
    },
  ]);
  const run5 = await createAgent(token, "book me a flight");
  const wait5 = await waitRun(token, run5, ["waiting"]);
  const approval = (wait5.approvals ?? []).find((a) => a.status === "pending");
  check("a tool with approval:true parks on an approval row", wait5.run?.status === "waiting" && Boolean(approval), `approvals=${wait5.approvals?.length}`);
  const bookedBefore = observed.filter((c) => c.tool === "book").length;
  check("no side effect runs before the approval", bookedBefore === 0, `book calls=${bookedBefore}`);
  const approved = await call("POST", `/v1/runs/${run5}/approve`, {
    token,
    body: { approval_id: approval.id, decision: "approve" },
  });
  check("approving releases the gate", approved.status === 200, `${approved.status}`);
  const view5 = await waitRun(token, run5, ["completed"]);
  check("the approved tool runs and the agent finishes", view5.run?.status === "completed" && observed.filter((c) => c.tool === "book" && c.run_id === run5).length === 1, `status=${view5.run?.status}`);

  const run6 = await createAgent(token, "book another flight");
  const wait6 = await waitRun(token, run6, ["waiting"]);
  const approval6 = (wait6.approvals ?? []).find((a) => a.status === "pending");
  const pageBefore = observed.filter((c) => c.tool === "book").length;
  const rejected = await call("POST", `/v1/runs/${run6}/approve`, {
    token,
    body: { approval_id: approval6.id, decision: "reject" },
  });
  const view6 = await waitRun(token, run6, ["completed"]);
  check("rejecting the gate does not execute the tool", rejected.status === 200 && observed.filter((c) => c.tool === "book").length === pageBefore, `calls=${observed.filter((c) => c.tool === "book").length}`);
  check("the model sees the rejection and answers", view6.run?.output?.tool_calls?.[0]?.error?.includes("approval_rejected") && Boolean(view6.run?.output?.text), view6.run?.output?.tool_calls?.[0]?.error?.slice(0, 60));

  // ── 6. unknown client call id is a 404, not a crash ────────────────────
  const bogus = await call("POST", `/v1/runs/${run6}/tools/not-a-call/result`, {
    token,
    body: { result: { ok: true } },
  });
  check("a result for an unknown tool call is a 404", bogus.status === 404, `${bogus.status}`);

  // ── 7. per-run isolation: another user cannot submit into this run ─────
  const other = await session("agent-other");
  const roleCheck = await call("POST", `/v1/runs/${run4}/tools/${pending.call_id}/result`, {
    token: other,
    body: { result: { contacts: ["Mallory"] } },
  });
  check("another user cannot submit a tool result for this run", roleCheck.status === 404 || roleCheck.status === 409, `${roleCheck.status}`);
}

try {
  await suite();
} catch (err) {
  check("suite completed without throwing", false, String(err?.stack ?? err).slice(0, 600));
} finally {
  server.close();
  await call("DELETE", `/v1/admin/apps/${app.id}`, { admin: ADMIN_KEY }).catch(() => {});
  report("agent", results, failures);
}
