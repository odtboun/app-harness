#!/usr/bin/env node
/**
 * Item 3: the operator UI.
 *
 * Server-rendered by the same binary, authenticated by a cookie derived from the admin
 * key. The checks are the ones that matter operationally: an unauthenticated request is
 * redirected, a wrong key is refused, and the three pages answer with the numbers an
 * incident needs (spend per app, per-user cost, per-step latency and cost, the terminal
 * event).
 *
 *   ADMIN_KEY=… node e2e/ui.mjs
 */
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const API = process.env.AGENTOS_API ?? "http://localhost:8080";
const ADMIN_KEY = process.env.ADMIN_KEY ?? "";
const apps = JSON.parse(fs.readFileSync(path.join(ROOT, ".data/demo-apps.json"), "utf8")).apps;
const nova = apps.find((a) => a.slug === "nova-chat");

const results = [];
let failures = 0;
function check(name, ok, detail = "") {
  results.push({ name, ok });
  if (!ok) failures++;
  console.log(`${ok ? "\x1b[32m✓\x1b[0m" : "\x1b[31m✗\x1b[0m"} ${name}${detail ? `  \x1b[2m${detail}\x1b[0m` : ""}`);
}

if (!ADMIN_KEY) {
  console.error("ADMIN_KEY is required");
  process.exit(2);
}

const anon = await fetch(`${API}/admin/ui`, { redirect: "manual" });
check(
  "an unauthenticated visit is sent to the sign-in page",
  anon.status === 303 && anon.headers.get("location")?.endsWith("/admin/ui/login"),
  `status=${anon.status} → ${anon.headers.get("location")}`
);

const wrong = await fetch(`${API}/admin/ui/login`, {
  method: "POST",
  headers: { "content-type": "application/x-www-form-urlencoded" },
  body: "key=not-the-key",
  redirect: "manual",
});
check("a wrong admin key is refused", wrong.status === 401, `status=${wrong.status}`);

const login = await fetch(`${API}/admin/ui/login`, {
  method: "POST",
  headers: { "content-type": "application/x-www-form-urlencoded" },
  body: `key=${encodeURIComponent(ADMIN_KEY)}`,
  redirect: "manual",
});
const setCookie = login.headers.get("set-cookie") ?? "";
const cookie = setCookie.split(";")[0];
check(
  "the right key sets an HttpOnly cookie, not a token in the URL",
  login.status === 303 && /HttpOnly/i.test(setCookie) && cookie.startsWith("harness_admin="),
  setCookie.replace(/harness_admin=[^;]+/, "harness_admin=…").slice(0, 60)
);

const authed = (url) => fetch(url, { headers: { cookie } });

const list = await authed(`${API}/admin/ui`);
const listHtml = await list.text();
check(
  "the app list shows every app with its spend",
  list.status === 200 && listHtml.includes("nova-chat") && listHtml.includes("luma-studio") && /\$\d+\.\d\d/.test(listHtml),
  `${listHtml.match(/apps\/[0-9a-f-]{36}/g)?.length ?? 0} app links`
);

const detail = await authed(`${API}/admin/ui/apps/${nova.id}`);
const detailHtml = await detail.text();
check(
  "the app page carries the per-user cost table and the run list",
  detail.status === 200 &&
    /external|__key__|compat-|ctx-/.test(detailHtml) &&
    detailHtml.includes("Users") &&
    detailHtml.includes("Runs"),
  `status=${detail.status}`
);

// A run page must answer "which step was slow and what did it cost".
const adminRuns = await fetch(`${API}/v1/admin/apps/${nova.id}/runs?limit=50`, {
  headers: { "x-secret-key": nova.secret_key },
}).then((r) => r.json());
const run = (adminRuns.runs ?? []).find((r) => r.workflow === "model_call");
check("there is a run to inspect", Boolean(run), run?.id?.slice(0, 8) ?? "none");
if (run) {
  const page = await authed(`${API}/admin/ui/apps/${nova.id}/runs/${run.id}`);
  const html = await page.text();
  check(
    "the run page shows steps with latency and cost, and the terminal event",
    page.status === 200 &&
      html.includes("prompt.pack") &&
      html.includes("llm.complete") &&
      /\d+ ms/.test(html) &&
      html.includes("Terminal event"),
    `status=${page.status}`
  );
}

console.log(
  `\n${failures === 0 ? "\x1b[32mPASS\x1b[0m" : "\x1b[31mFAIL\x1b[0m"} — admin ui: ${results.length - failures}/${results.length} checks`
);
process.exit(failures === 0 ? 0 : 1);
