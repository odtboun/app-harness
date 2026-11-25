#!/usr/bin/env node
/**
 * Item 2: partner minting.
 *
 * `scripts/partner-add.sh` is the whole onboarding: create the app, issue keys, apply a
 * quota preset, print the bundle. What matters is that it is *safe to run twice* and that
 * the bundle is true — the key it prints works, and the deletion command it prints works.
 *
 *   ADMIN_KEY=… node e2e/partner.mjs
 */
import { execFile } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const API = process.env.AGENTOS_API ?? "http://localhost:8080";
const ADMIN_KEY = process.env.ADMIN_KEY ?? "";
const SLUG = `partner-e2e-${Date.now().toString(36).slice(-5)}`;

const results = [];
let failures = 0;
function check(name, ok, detail = "") {
  results.push({ name, ok });
  if (!ok) failures++;
  console.log(`${ok ? "\x1b[32m✓\x1b[0m" : "\x1b[31m✗\x1b[0m"} ${name}${detail ? `  \x1b[2m${detail}\x1b[0m` : ""}`);
}

function mint(preset) {
  return new Promise((resolve) => {
    execFile(
      path.join(ROOT, "scripts", "partner-add.sh"),
      ["ops@example.test", SLUG],
      { env: { ...process.env, ADMIN_KEY, HARNESS_API: API, PRESET: preset } },
      (err, stdout, stderr) => resolve({ err, out: String(stdout), stderr: String(stderr) })
    );
  });
}

if (!ADMIN_KEY) {
  console.error("ADMIN_KEY is required (the bootstrap key)");
  process.exit(2);
}

const first = await mint("trial");
// `app id      <uuid>` is two words of label, so parse by pattern rather than by field
// position: splitting on whitespace would return "id" instead of the uuid.
const field = (out, label) => {
  const match = out.match(new RegExp(`^\\s*${label}\\s+(\\S+)`, "m"));
  return match ? match[1] : null;
};
const appId = field(first.out, "app id");
const secret = field(first.out, "secret");

check(
  "minting prints the app id, the key and the preset",
  first.err === null && Boolean(appId) && /^sk_/.test(secret ?? "") && /trial: \$0\.50/.test(first.out),
  `id=${String(appId).slice(0, 8)} preset=${/preset\s+(\S+)/.exec(first.out)?.[1] ?? "?"}`
);

// A second run must not create a second app, and must not rotate the key silently.
const second = await mint("trial");
const list = await fetch(`${API}/v1/admin/apps`, { headers: { "x-admin-key": ADMIN_KEY } }).then((r) => r.json());
const matching = (list.apps ?? []).filter((a) => a.slug === SLUG);
check(
  "re-running is idempotent: one app, same id, no silent key rotation",
  second.err === null && matching.length === 1 && field(second.out, "app id") === appId && /already existed/.test(second.out),
  `apps=${matching.length} id=${String(field(second.out, "app id")).slice(0, 8)}`
);

// The bundle's claim that the key works.
const call = await fetch(`${API}/v1/chat/completions`, {
  method: "POST",
  headers: { "content-type": "application/json", authorization: `Bearer ${secret}` },
  body: JSON.stringify({ model: "mock", messages: [{ role: "user", content: "hi from a new partner" }] }),
});
check("the minted secret key works against the shim", call.status === 200, `status=${call.status}`);

// The bundle's deletion command: wrong confirmation refused, right one works.
const wrong = await fetch(`${API}/v1/admin/apps/${appId}?confirm=nope`, {
  method: "DELETE",
  headers: { "x-admin-key": ADMIN_KEY },
});
const right = await fetch(`${API}/v1/admin/apps/${appId}?confirm=${SLUG}`, {
  method: "DELETE",
  headers: { "x-admin-key": ADMIN_KEY },
});
check(
  "deletion needs the slug echoed back, then removes the app",
  wrong.status === 400 && right.status === 200,
  `wrong=${wrong.status} right=${right.status}`
);

console.log(
  `\n${failures === 0 ? "\x1b[32mPASS\x1b[0m" : "\x1b[31mFAIL\x1b[0m"} — partner: ${results.length - failures}/${results.length} checks`
);
process.exit(failures === 0 ? 0 : 1);
