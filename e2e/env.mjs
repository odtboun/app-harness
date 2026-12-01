/**
 * Load `.env` the way the server does, for suites run outside `make`.
 *
 * Every suite used to assume its environment was already exported, so `node e2e/partner.mjs`
 * on a clean shell died with "ADMIN_KEY is required" — a red result with nothing wrong in the
 * code, and exactly what a reader following AGENTS.md hits. Import this first; it does not
 * override anything already set, so `ADMIN_KEY=… node e2e/partner.mjs` still wins.
 */
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");

export function loadEnv(file = path.join(ROOT, ".env")) {
  let text;
  try {
    text = fs.readFileSync(file, "utf8");
  } catch {
    return { loaded: 0, file };
  }
  let loaded = 0;
  for (const raw of text.split("\n")) {
    const line = raw.trim();
    if (!line || line.startsWith("#")) continue;
    const eq = line.indexOf("=");
    if (eq < 0) continue;
    const key = line.slice(0, eq).trim().replace(/^export\s+/, "");
    let value = line.slice(eq + 1).trim();
    if (
      (value.startsWith('"') && value.endsWith('"')) ||
      (value.startsWith("'") && value.endsWith("'"))
    ) {
      value = value.slice(1, -1);
    }
    if (process.env[key] === undefined) {
      process.env[key] = value;
      loaded++;
    }
  }
  return { loaded, file };
}

loadEnv();
