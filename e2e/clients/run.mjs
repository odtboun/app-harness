/**
 * Three real clients, one deployment — the point of the shim.
 *
 *   OPENAI_BASE_URL=http://localhost:8080/v1 OPENAI_API_KEY=sk_… node e2e/clients/run.mjs
 *
 * Prints one JSON line per client; the parent suite asserts on them. A client that cannot
 * run here says why rather than failing silently — a skipped test that looks green is
 * worse than no test.
 */
import { execFile } from "node:child_process";
import { fileURLToPath } from "node:url";
import path from "node:path";

const BASE = (process.env.OPENAI_BASE_URL ?? "http://localhost:8080/v1").replace(/\/+$/, "");
const KEY = process.env.OPENAI_API_KEY ?? "";
const MODEL = process.env.OPENAI_MODEL ?? "mock";
if (!KEY) {
  console.error("OPENAI_API_KEY is required (the app's sk_… key)");
  process.exit(2);
}

const report = [];
const say = (row) => {
  report.push(row);
  console.log(JSON.stringify(row));
};

// ── 1. openai (JS), streaming text ──────────────────────────────────────────
async function openaiJs() {
  const { default: OpenAI } = await import("openai");
  const client = new OpenAI({ baseURL: BASE, apiKey: KEY });

  let text = "";
  const stream = await client.chat.completions.create({
    model: MODEL,
    messages: [{ role: "user", content: "Say hello in one short sentence." }],
    stream: true,
    stream_options: { include_usage: true },
  });
  let usage = null;
  let finish = null;
  for await (const chunk of stream) {
    text += chunk.choices[0]?.delta?.content ?? "";
    if (chunk.choices[0]?.finish_reason) finish = chunk.choices[0].finish_reason;
    if (chunk.usage) usage = chunk.usage;
  }
  say({
    client: "openai-js",
    ok: text.length > 0 && Boolean(finish) && usage !== null,
    chars: text.length,
    finish,
    usage: usage ? { prompt: usage.prompt_tokens, completion: usage.completion_tokens } : null,
  });

  // ── tool call, then the follow-up turn the client is responsible for ──────
  const tools = [
    {
      type: "function",
      function: {
        name: "lookup_receipt",
        description: "Look up a receipt by query",
        parameters: {
          type: "object",
          properties: { query: { type: "string" } },
          required: ["query"],
        },
      },
    },
  ];
  const withTool = await client.chat.completions.create({
    model: MODEL,
    messages: [{ role: "user", content: "find receipt 42" }],
    tools,
    stream: false,
  });
  const call = withTool.choices[0]?.message?.tool_calls?.[0];
  say({
    client: "openai-js-tools",
    ok: withTool.choices[0]?.finish_reason === "tool_calls" && Boolean(call?.function?.name),
    finish: withTool.choices[0]?.finish_reason,
    name: call?.function?.name ?? null,
    arguments: call?.function?.arguments ?? null,
  });

  if (!call) return;
  const second = await client.chat.completions.create({
    model: MODEL,
    messages: [
      { role: "user", content: "find receipt 42" },
      { role: "assistant", content: null, tool_calls: [call] },
      { role: "tool", tool_call_id: call.id, content: "42.00" },
    ],
  });
  say({
    client: "openai-js-tools-roundtrip",
    ok: second.choices[0]?.finish_reason === "stop" && Boolean(second.choices[0]?.message?.content),
    finish: second.choices[0]?.finish_reason,
  });
}

// ── 2. Vercel AI SDK ────────────────────────────────────────────────────────
async function vercel() {
  const { createOpenAI } = await import("@ai-sdk/openai");
  const { streamText } = await import("ai");
  const provider = createOpenAI({ baseURL: BASE, apiKey: KEY });
  const result = streamText({
    model: provider.chat(MODEL),
    prompt: "Say hello in one short sentence.",
  });
  let text = "";
  for await (const delta of result.textStream) text += delta;
  say({ client: "vercel-ai-sdk", ok: text.length > 0, chars: text.length });
}

// ── 3. openai (Python) ──────────────────────────────────────────────────────
function pythonClient() {
  const here = path.dirname(fileURLToPath(import.meta.url));
  const script = path.join(here, "python_client.py");
  return new Promise((resolve) => {
    execFile(
      "python3",
      [script],
      { env: { ...process.env, OPENAI_BASE_URL: BASE, OPENAI_API_KEY: KEY, OPENAI_MODEL: MODEL } },
      (err, stdout, stderr) => {
        if (err) {
          const missing = /ModuleNotFoundError|No module named 'openai'/.test(String(stderr));
          say({
            client: "openai-python",
            ok: false,
            skipped: missing,
            reason: missing
              ? "the openai python package is not installed here (pip install openai); the request shape it sends is asserted by the raw checks"
              : String(stderr).slice(0, 300),
          });
          return resolve();
        }
        const line = String(stdout).trim().split("\n").pop();
        try {
          resolve(say(JSON.parse(line)));
        } catch {
          say({ client: "openai-python", ok: false, reason: `unparseable output: ${line}` });
          resolve();
        }
      }
    );
  });
}

for (const run of [openaiJs, vercel, pythonClient]) {
  try {
    await run();
  } catch (err) {
    say({ client: run.name, ok: false, reason: String(err?.message ?? err).slice(0, 300) });
  }
}

const failed = report.filter((r) => !r.ok && !r.skipped);
process.exit(failed.length === 0 ? 0 : 1);
