#!/usr/bin/env node
/**
 * The gate: run every suite, keep going after a failure, print one aggregate.
 *
 * `make e2e` used to be a `&&` chain, so the first red suite hid every suite after it — the shim
 * failed and partner, ui and byok never ran, which is why they went unverified for weeks. This
 * runs all of them and reports the total.
 *
 * Each suite ends with a `RESULT suite=… checks=… failures=…` line (see `e2e/report.mjs`). A
 * suite that exits non-zero without printing one has crashed, and is counted as a failure rather
 * than silently missing from the total.
 */
import "../e2e/env.mjs";
import { spawn } from "node:child_process";
import path from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const API = process.env.HARNESS_API ?? "http://localhost:8080";

const STEPS = [
  { name: "client-ts build", key: "build", cmd: ["npm", "--prefix", "packages/client-ts", "run", "build"] },
  { name: "unit", key: "unit", cmd: ["cargo", "test", "--lib"], cargo: true },
  {
    name: "fairness",
    cmd: ["cargo", "test", "--test", "claim_fairness", "--", "--test-threads=1"],
    cargo: true,
  },
  {
    name: "clients install",
    cmd: ["npm", "--prefix", "e2e/clients", "install", "--silent", "--no-audit", "--no-fund"],
  },
  { name: "acceptance", cmd: ["node", "e2e/acceptance.mjs"] },
  { name: "workbench", cmd: ["node", "e2e/workbench.mjs"] },
  { name: "stage-0", cmd: ["node", "e2e/stage0.mjs"] },
  { name: "context", cmd: ["node", "e2e/context.mjs"] },
  { name: "agent", cmd: ["node", "e2e/agent.mjs"] },
  { name: "openai-compat", cmd: ["node", "e2e/openai-compat.mjs"] },
  { name: "partner", cmd: ["node", "e2e/partner.mjs"] },
  { name: "admin-ui", cmd: ["node", "e2e/ui.mjs"] },
  { name: "byok", cmd: ["node", "e2e/byok.mjs"] },
  { name: "byok-live", cmd: ["node", "e2e/byok_live.mjs"] },
  { name: "media-live", cmd: ["node", "e2e/media_live.mjs"] },
  { name: "fal-text-live", cmd: ["node", "e2e/fal_text_live.mjs"] },
  { name: "lifecycle", cmd: ["node", "e2e/lifecycle.mjs"] },
  { name: "cloud", cmd: ["node", "e2e/cloud.mjs"] },
];

async function preflight() {
  try {
    const res = await fetch(`${API}/v1/health`, { signal: AbortSignal.timeout(3000) });
    if (!res.ok) throw new Error(`status ${res.status}`);
  } catch (err) {
    console.error(
      `\x1b[31mno App Harness on ${API}\x1b[0m (${err.message}).\n` +
        `The suites talk to a running service; start one with \`make dev\`, or in the CI shape:\n` +
        `  harness serve &\n  ALLOW_CHAOS=true LEASE_SECONDS=5 harness worker &\n`
    );
    process.exit(1);
  }
}

function run(step) {
  return new Promise((resolve) => {
    const child = spawn(step.cmd[0], step.cmd.slice(1), {
      cwd: ROOT,
      env: process.env,
      stdio: ["ignore", "pipe", "pipe"],
    });
    let out = "";
    const forward = (chunk, stream) => {
      out += chunk.toString();
      stream.write(chunk);
    };
    child.stdout.on("data", (c) => forward(c, process.stdout));
    child.stderr.on("data", (c) => forward(c, process.stderr));
    child.on("close", (code) => resolve({ code, out }));
  });
}

function parse(step, out, code) {
  const result = [...out.matchAll(/^RESULT suite=(\S+) checks=(\d+) failures=(\d+)$/gm)].at(-1);
  if (result) {
    return {
      name: result[1],
      checks: Number(result[2]),
      failures: Number(result[3]),
      crashed: false,
    };
  }
  if (step.cargo) {
    // "test result: ok. 103 passed; 0 failed; …" — a compile error prints none of these.
    const m = [...out.matchAll(/test result: \w+\. (\d+) passed; (\d+) failed/g)];
    if (m.length > 0) {
      return {
        name: step.name,
        checks: m.reduce((n, x) => n + Number(x[1]), 0),
        failures: m.reduce((n, x) => n + Number(x[2]), 0),
        crashed: false,
      };
    }
  }
  // No RESULT line: either not a checking step (a build) or it died before reporting.
  return { name: step.name, checks: 0, failures: code === 0 ? 0 : 1, crashed: code !== 0 };
}

// CI already builds the client and runs the unit tests in other jobs; `--skip=build,unit` keeps
// the gate identical to `make e2e` without paying for them twice.
const skip = new Set(
  (process.argv.find((a) => a.startsWith("--skip="))?.slice("--skip=".length) ?? "")
    .split(",")
    .filter(Boolean)
);
const steps = STEPS.filter((s) => !skip.has(s.key ?? s.name));

await preflight();

const results = [];
for (const step of steps) {
  console.log(`\n\x1b[1m▸ ${step.name}\x1b[0m`);
  const started = Date.now();
  const { code, out } = await run(step);
  const r = parse(step, out, code);
  // A suite can print failures but still exit 0 (or the reverse); trust the larger number.
  if (code !== 0 && r.failures === 0) r.failures = 1;
  results.push({ ...r, seconds: ((Date.now() - started) / 1000).toFixed(1), code });
}

const checks = results.reduce((n, r) => n + r.checks, 0);
const failures = results.reduce((n, r) => n + r.failures, 0);
const crashed = results.filter((r) => r.crashed);

console.log("\n" + "─".repeat(64));
for (const r of results) {
  const mark = r.crashed ? "\x1b[31mCRASH\x1b[0m" : r.failures > 0 ? "\x1b[31mFAIL\x1b[0m" : "\x1b[32mok\x1b[0m";
  const counts = r.checks > 0 ? `${r.checks - r.failures}/${r.checks}` : "—";
  console.log(`  ${mark.padEnd(16)} ${r.name.padEnd(18)} ${counts.padStart(8)}  ${r.seconds}s`);
}
console.log("─".repeat(64));

const total = failures > 0 || crashed.length > 0;
const line = `${results.length} suites, ${checks} checks, ${failures} failure${failures === 1 ? "" : "s"}`;
console.log(total ? `\n\x1b[31m${line}\x1b[0m` : `\n${line} \x1b[32m— all green\x1b[0m`);
for (const r of crashed) console.log(`  \x1b[31m✗\x1b[0m ${r.name} exited ${r.code} without reporting`);
process.exit(total ? 1 : 0);
