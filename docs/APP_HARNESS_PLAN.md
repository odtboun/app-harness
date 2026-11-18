# App Harness — build plan

> A build spec, written to be executed. If a requirement here isn't testable, it doesn't belong.
> **Terms after the rename:** this plan is the **Leftspin App SDK**'s (`leftspin-sdk`, MIT, CLI `leftspin`);
> the string "harness" below means that library. The service it talks to is the **Leftspin App Harness**
> (this repo, binary `harness`), and the hosted form is App Harness Cloud.
> Repo: `leftspin-harness` (separate, public, **MIT**). Package: `leftspin-sdk`.
> The App Harness (`mobile-agent-backend`) is a separate product that implements two interfaces from
> this package. The App SDK must be fully useful with **no account, no network, no service**.
>
> App Harness side of that boundary: [`HARNESS_RUNTIME_CONTRACT.md`](HARNESS_RUNTIME_CONTRACT.md) — the run
> API, the versioned app context artifact, and what must change in the App Harness for it to execute *this*
> loop rather than a parallel one.

---

## 1. Why this exists (the whole argument, in three paragraphs)

**Against raw API calls.** Calling a model API directly means rebuilding four things badly: streaming
tool-call assembly (partial JSON deltas, parallel calls, provider quirks), validation and retry semantics,
cost/token accounting, and — the expensive one — **prompt layout**. Providers discount cached input by
~90%, but only on an *identical prefix*. The natural implementation puts the dynamic user message first
and re-sends the system prompt and tool schemas as fresh tokens on every request. With a 6k-token
prefix that costs **~73% more per request than necessary** (see §8); a hand-rolled script will never
notice, because nothing in the API tells you.

**Against a general-purpose harness (Claude Code / opencode / pi) on your backend.** Those are
CLI-shaped programs for one developer in one repo: global process state, a working directory, bash,
file editing, LSP, context growth then compaction, one session at a time. Serving a mobile app means
thousands of concurrent, independent, short requests from users you don't trust — the opposite
workload. You'd ship a process manager, a filesystem, and a tool surface you don't need, and you still
wouldn't get per-request isolation or a cache-stable prefix. Their core strength — compaction of a
200k-token repo context — is dead weight when your request is 2k tokens of prefix plus one user turn.

**What this is instead.** A library, not a program. You import the loop into your own backend
(an Express handler, a Lambda, a worker). It assembles the app's context as a **byte-stable prefix**,
executes a bounded multi-step tool loop, streams, records a journal, and reports TTFT / cache-hit /
cost per run. Nothing runs as a daemon; there is no TUI, no working directory, no session directory,
no repo tooling. Everything is a function of `(app context, user input, tools)`.

| | raw API calls | general harness | **app harness** |
|---|---|---|---|
| cache-stable prefix by construction | ✗ | ✗ (dynamic context first) | **✓** |
| tool loop w/ validation + streaming assembly | rebuild it | ✓ but repo-shaped | **✓ called-shape** |
| safe for thousands of concurrent requests | depends on you | ✗ global state | **✓ stateless per call** |
| dependency + attack surface | small | large (bash, LSP, FS, plugins) | **small, ~6 deps** |
| TTFT control (prefill, first byte) | manual | tuned for TUI latency | **first-class metric** |
| per-run cost accounting | ✗ | ✗ | **✓ in the journal** |
| runs unchanged in the managed runtime | ✗ | ✗ | **✓ same interfaces** |

---

## 2. Scope

**In:** the loop · streaming · the context packager · tool interface · 3 provider adapters · local
SQLite journal · run records/metrics · `init/dev/run/eval/bench` CLI · remote adapter for the cloud runtime.

**Out, deliberately** (each is either the App Harness's job or a general-harness feature we reject):
durability across machines · multi-tenancy · sandboxes/containers · quotas and billing · dashboards ·
MCP client · RAG/vector store · context compaction · multi-agent orchestration · TUI · plugins.

---

## 3. The three nouns

```
AppContext ──► PrefixBlock (immutable, hashed)  ─┐
                                                 ├──► Request ──► Provider ──► Stream
Memory + user input ──► TailBlock (per request) ─┘         │
                                                            ▼
                                              ToolCall ──► Tool ──► result ──► step (journaled)
```

- **AppContext** — a directory on disk (`leftspin/`). Files, not database rows, so prompts live in git.
- **PrefixBlock** — canonical bytes derived from AppContext. Same app + same commit ⇒ same hash ⇒ cache hit.
- **Run** — a journaled sequence of steps, each with input hash, tokens, cost, TTFT contribution.

---

## 4. App context format

```
leftspin/
  app.md                 # YAML frontmatter (name, model policy, guardrails) + body = system prompt
  prompts/<step>.md      # optional per-step prompt overrides
  tools/<name>.yaml      # tool declarations (schema only; handlers are code)
  evals/<name>.jsonl     # {input, expect: {...}, tags: []}
```

**Prefix assembly order is fixed** — this is the whole cache strategy:

1. `app.md` system prompt (body only; frontmatter is config, not prompt)
2. tool schemas — sorted by tool name, canonical JSON (see §5)
3. policy block — guardrails, model routing table, output contract
4. examples — optional, from `app.md` frontmatter

**Tail, per request:** memory block (if enabled) → user input → attached artifacts (text only in v1).

**Rules that must be enforced in code, with tests:**
- no timestamps, request ids, user ids, or random content inside the prefix;
- LF newlines, no trailing whitespace, no tabs;
- canonical JSON: keys sorted, no insignificant whitespace, numbers unquoted;
- templates rendered with fixed whitespace (a single `join`, never mixed interpolation);
- `prefixHash = sha256(prefixBytes)` recorded on every request.

---

## 5. Interfaces (the contract the App Harness also implements)

```ts
export type Event =
  | { t: "step.start"; step: number }
  | { t: "text.delta"; text: string }
  | { t: "tool.call"; id: string; name: string; args: unknown }
  | { t: "tool.result"; id: string; ok: boolean; output?: unknown; error?: string }
  | { t: "run.metrics"; ttftMs: number; tokensIn: number; tokensOut: number;
      cacheReadTokens: number; cacheWriteTokens: number; costUsd: number }
  | { t: "run.end"; status: "ok" | "error" | "waiting" };

export interface Provider {
  name: string;
  stream(req: ChatRequest, signal: AbortSignal): AsyncIterable<ChatEvent>;
  countTokens?(text: string): number;      // optional; fall back to provider usage
  pricing: { in: number; cachedIn: number; out: number }; // USD per token
}

export interface Store {                    // local: SqliteStore · remote: HttpStore (cloud)
  createRun(init: RunInit): Promise<string>;
  appendEvents(runId: string, events: Event[]): Promise<void>;
  putStep(runId: string, step: StepRecord): Promise<void>;
  getRun(runId: string): Promise<RunRecord | null>;
}

export interface Tool {
  name: string;
  description: string;
  schema: JSONSchema;
  mode: "idempotent" | "reconcilable" | "unreconcilable";  // §6
  timeoutMs?: number;
  run(args: unknown, ctx: ToolCtx): Promise<unknown>;
  reconcile?(key: string): Promise<unknown | undefined>;   // required when mode is "reconcilable"
}

export interface Harness {
  run(input: RunInput, opts?: { signal?: AbortSignal; onEvent?: (e: Event) => void }): Promise<RunResult>;
  stream(input: RunInput): AsyncIterable<Event>;
}
```

Two implementations of `Store` is the entire cloud migration story: `new Harness({ store: new HttpStore(url, key) })`.

---

## 6. The loop (the only algorithm)

```
steps = 0
messages = [prefixAsSystem, ...tail]
while steps < maxSteps:
    emit step.start
    for await ev of provider.stream(...): forward deltas, accumulate tool_call fragments
    if no tool calls: emit run.end; break
    for each call (parallel, bounded to 4):
        validate(args) → on invalid: one repair retry with a schema error message, then fail the step
        record step intent {tool, args, idempotencyKey = sha256(runId, step, callId)}
        if mode != "idempotent" and intent exists in journal: reconcile() first
        execute with timeout → append result
        cost += measured tokens × pricing
    steps += 1
    if cost > budget: emit run.end(status="error", reason="budget")
```

**Non-negotiables:** never execute a tool before its intent is journaled; never exceed `maxSteps`;
always release with a terminal event; `AbortSignal` kills in-flight provider calls *and* tools.

---

## 7. Milestones (each ends with passing tests)

**M0 — loop + streaming (3 days).** One provider (OpenAI-compatible), text only, no tools.
*Accept:* streamed text equals non-streamed output; abort stops within 100 ms; empty/malformed SSE handled.

**M1 — packager + cache (4 days).** App context parsing, canonical prefix, hash, cache markers
(Anthropic `cache_control` on the last prefix block; OpenAI relies on ≥1024-token stable prefix).
*Accept:* 100 runs with identical prefix produce **one** hash; changing one byte of `app.md` changes it;
`cacheReadTokens > 0` on run 2+ against a live provider; unit test proves canonical JSON stability.

**M2 — tools + local journal (4 days).** Tool interface, parallel calls, schema-validate, timeouts,
idempotency keys, three modes, SQLite store, resume from journal after a killed process.
*Accept:* a 3-step tool run killed after step 2 resumes at step 2 with one execution per side effect;
invalid args produce one repair attempt then a typed error; a `reconcilable` tool is reconciled rather
than re-executed.

**M3 — eval + bench (3 days).** `leftspin eval` (pass rate per tag, p50/p95 latency, cost/run) and
`leftspin bench` (naive prompt layout vs harness, same model, N=100) printing the §8 table.
*Accept:* bench output is reproducible within ±5% and reads from the run journal, not estimates.

**M4 — remote adapter (2 days).** `HttpStore` + `RemoteHarness` against the App Harness's
`POST /v1/session` → `POST /v1/runs` → SSE. Same interfaces.
*Accept:* the same app runs locally and against the App Harness with a single config change.

**M5 — npm publish (1 day).** `leftspin-sdk`, README whose first code block needs no account,
CI on Node 22, `npm pack` size < 200 kB.

Total: ~3 weeks of focused work. Nothing after M2 is a prerequisite for a public release at M1+M2.

---

## 8. The numbers this prints (and must keep printing)

Measured on 1M requests with a 6k-token prefix, 85% cache-hit rate, list pricing:

| layout | cost/req | per 1M req |
|---|---|---|
| dynamic-first (naive) | $0.0222 | $22,200 |
| cache-stable prefix | $0.0084 | $8,430 |

Same model, same prompts, **62% cheaper**. `bench` must reproduce this within ±5% or the claim comes down.

---

## 9. What the harness honestly cannot do (say it in the README)

- **Survive a machine dying mid-run.** Local runs resume from SQLite on the same box; nothing survives
  the box. That's the App Harness's journal.
- **Serve many tenants safely.** Isolation, quotas and fairness are the App Harness's job; the harness is
  single-tenant by construction.
- **Run untrusted code.** There is no sandbox here and there won't be one; `runCode`-style tools are
  delegated to a compute provider by the App Harness.
- **Learn across users.** The outcome loop needs volume and cross-run data — runtime only.

That list is the cloud's pitch, printed on the OSS page. It's not a weakness; it's the conversion path.

---

## 10. Rules for the build

1. **No daemon, no working directory, no global mutable state.** Everything is per-call.
2. **Six runtime dependencies, maximum.** Providers are `fetch`; SQLite is `better-sqlite3`; that's it.
3. **Every feature ships with its test.** If it can't be tested in `node --test`, cut it.
4. **No plugins, no tool marketplace, no compaction, no RAG.** Refuse scope creep in v1 — this is what
   keeps a one-person OSS project alive.
5. **The README's first block runs with zero configuration and zero account**, against a mock provider,
   and shows a metrics line. That first 30 seconds is the entire distribution strategy.

---

# Part II — Task shapes, prior art, and the opinions

> Read before writing code: Hermes [`prompt-assembly.md`](https://github.com/NousResearch/hermes-agent/blob/main/website/docs/developer-guide/prompt-assembly.md)
> and [`architecture.md`](https://github.com/NousResearch/hermes-agent/blob/main/website/docs/developer-guide/architecture.md);
> OpenClaw [`architecture/overview`](https://raw.githubusercontent.com/clawdocs/clawdocs.github.io/gh-pages/docs/architecture/overview.md)
> and [`architecture/heartbeat`](https://raw.githubusercontent.com/clawdocs/clawdocs.github.io/gh-pages/docs/architecture/heartbeat.md).
> We borrow mechanisms, never code, and never their workloads.

## 11. Task shapes the harness must handle

Every shape below must run on the same loop. The metric column is what the harness optimises when the
shape is selected — that's the point of naming them.

| # | Shape | Typical input → output | Primary metric | Steps | Cache profile | Failure today |
|---|---|---|---|---|---|---|
| T1 | **Extract / classify** | photo or text → validated JSON | cost, TTFT | 1 | app prefix hot | key on client; schema drift |
| T2 | **Generate media** | prompt → image/video/audio | finish rate | 1–3 | app prefix hot; provider async | dies at 80%, double-charged on retry |
| T3 | **Converse** | turn → streamed text | TTFT, tokens/turn | 1–4 | app prefix + user block | no memory; reconnect restarts |
| T4 | **Plan + execute** | goal → result via tools | finish rate, cost | 5–12 | prefix hot, tool results grow tail | hand-rolled loop, no ceiling |
| T5 | **Research** | question → cited answer | cost, tail latency | 8–20 | heavy tail → **scout** | context blowup, no budget |
| T6 | **Transact** | intent → one real side effect | correctness | 2–6 | prefix hot | double charge, no approval |
| T7 | **Operate UI** | goal → steps on a website | finish rate | 5–30 | prefix hot, screenshots in tail | nothing exists (delegated to compute) |
| T8 | **Proactive** | timer → maybe a nudge | relevance, cost | 1–3 | prefix + user block | duplicate pushes, cron fleet |
| T9 | **Batch** | N items → N results | throughput, cost/item | 1/item | prefix hot, high volume | rate limits, no fairness |

The harness never special-cases these. It exposes one `run()` and reports which shape ran in the journal,
so cost and latency can be attributed per shape later.

## 12. What we borrow, and what we deliberately don't

| Source | Their mechanism | What we take | What we don't take |
|---|---|---|---|
| Hermes | Prompt assembled in tiers **stable → context → volatile**, all inside the *cached* system prompt; nothing injected mid-turn because that breaks the cache | The rule, and the tier names. Becomes our **two cache breakpoints** (§13/O1) | Identity (`SOUL.md`), git/worktree context, operator hints |
| Hermes | Session store: SQLite + FTS5, **lineage across compressions** | Lineage ids so a compressed run keeps its ancestry | Multi-platform session isolation |
| Hermes | **Deferred tool loading** — catalog first, full schema on demand | A hot set inline (≤8 schemas) + a one-line catalog + `load_tool` | The three-hop dance for hot tools (that costs a turn) |
| Hermes | **Subagents** with isolated context; only the summary returns | `scout()`: a nested loop on a cheap model with a hard return budget | Tool inheritance, nested delegation |
| Hermes | One tool name, many backends (local / Docker / SSH / Daytona / Modal / Vercel) | Same indirection: `compute` is one tool with backend config | Shipping any backend in the OSS package |
| Hermes | **Single-writer store** (SQLite WAL: concurrent readers, one writer) + a `compression_locks` table for the operations that genuinely can't race | Lock only what can race: a per-`(app, user)` advisory lock around state-writing steps. No queue, no process | A database per host |
| Hermes | **Session lineage** (`parent_session_id`) + an `api_content` sidecar holding the *exact bytes sent to the API*, kept specifically for cache-stable replay | Lineage ids and a wire-bytes record per request (§13/O11) | Compression-driven session splitting |
| Hermes | **Cron**: fresh session per fire, per-job model *and* reasoning-effort pins, event-triggered fires, **no-agent mode** (a script on a schedule, zero LLM), preflight validation that blocks a job *before* it can spend tokens, fire identity + durable delivery receipt, and cron jobs cannot create cron jobs | Our `trigger`, a zero-LLM fast path for completion pushes, preflighted apps, one receipt per fire, no recursive scheduling (§13/O6) | Platform delivery routing |
| Hermes | **Memory**: bounded (2.2k + 1.4k chars), curated, injected as a **frozen snapshot at session start** — explicitly to preserve the prefix cache; writes persist immediately but appear next session; `session_search` (FTS5) fills the gaps | A frozen, bounded per-user block + search behind a tool (§13/O4) | Memory as general-purpose prose |
| Hermes | **Skills**: a catalog in the prompt with full `SKILL.md` loaded on demand; and the guidance that a skill is a *better home than memory* for facts a recurring run needs every time | Playbook catalog in the prefix, body loaded to the tail on demand, allowlisted per app (§13/O7) | SKILL.md tooling and conventions |
| OpenClaw | Heartbeat's four guards: active hours, busy deferral, event wakes, flood guard, plus a `NO_REPLY` reply contract | The guards and "silence is a valid outcome", layered on the Hermes-style trigger in O6 | Channel and peer routing |
| Cloudflare + Pi | **Lifecycle capability**: the harness owns the loop/transcript/inbox/tools; the *host* supplies storage + wake-ups, and the harness never schedules itself | Our `Store` **plus a `Wake` interface** (§14) so the same harness runs on a local timer or on the App Harness's `wake_at` (§13/O12) | Running inside a Durable Object; their package topology |
| Cloudflare + Pi | Harness tables namespaced (`pi_*`) inside the host's SQLite | Prefix any table the harness writes into a host database | Sharing the host's schema |
| Cloudflare + Pi | **Inbox** of follow-ups and steers as a first-class structure, not new runs | An inbox on the run: mid-run user messages are steers, ordered and delivered between steps (O13) | Their transcript format |
| Cloudflare + Pi | Exposes a **watch of session state** and refuses to pick the transport | `watch(runId)` as the primary surface; SSE, callbacks and WebSockets are all adapters on top | Choosing a wire protocol for the host |
| Cloudflare + Pi | Harness is an **optional peer dependency**, experimental, one minor version pinned per host release | Version handshake: the App Harness declares the harness majors it supports and refuses others (D13) | Peer-dep mechanics |
| Both | Provider adapter normalises to one event stream | Our `Provider` interface (§5) | Their provider matrices |
| OpenClaw | Sandbox **off by default**, optional backends | Default: no sandbox. Compute is the App Harness's job | Bundling Docker/SSH sandboxes |

Rejected outright: filesystem/bash/LSP tools, context compaction, plugin marketplaces, a long-lived
daemon, and any notion of an agent *persona* (the app's voice lives in `app.md`, not in an identity file).

## 12b · How Hermes answers the five things we first took from OpenClaw

| Question | OpenClaw | Hermes | What we adopt |
|---|---|---|---|
| **Two turns racing on one user** | per-session queue; one Gateway process serialises | SQLite **WAL** (concurrent readers, one writer) + a `compression_locks` table for operations that truly can't race | Lock *only* state-writing steps per `(app, user)` with a Postgres advisory lock. No queue, no process. |
| **Scheduled / proactive runs** | heartbeats as system-owned automations: active hours, busy deferral, event wakes, flood guard, `NO_REPLY` | **cron**: fresh session per fire, per-job model + reasoning pin, event-triggered fires via a webhook route, **no-agent mode** (a script, zero LLM), preflight that blocks a misconfigured job before it spends a token, fire identity + durable delivery receipt, and jobs can't create jobs | Hermes's trigger model, preflight, receipt and zero-LLM path; keep OpenClaw's guards as the safety layer. |
| **Memory** | markdown + search index; retrieved, never injected | **bounded** (2.2k / 1.4k chars), curated, injected as a **frozen snapshot at session start** explicitly to preserve the prefix cache; writes land immediately and appear next session; `session_search` (FTS5) fills gaps | Bounded frozen per-user block **plus** `memory.search()` behind a tool (O4). Both halves, not just retrieval. |
| **Reusable instructions** | skill directories, allowlisted per agent | **skills**: catalog in the prompt, full `SKILL.md` on demand; a skill beats a memory entry for facts a recurring run always needs | Playbook catalog in the prefix, body loaded to the tail (O7), allowlisted per app. |
| **Sandboxing** | off by default, optional Docker/SSH backends | terminal tools with six backends behind one tool name; approvals for dangerous commands; secrets never in the prompt | `compute` as one tool with backend config (O10); no backend shipped in this package. |

Two Hermes implementation details worth stealing that aren't marketed as features, and that make cost
measurable rather than arguable:

- **`api_content`-style wire-byte record** (O11) — the only way to explain a cost change after a prompt edit.
- **Lineage ids on splits** (`parent_session_id`). Our equivalent: when a run's context is trimmed or a
  playbook is swapped, record `parent_run_id`, so the journal stays one tree instead of N orphans.

## 12c · What Cloudflare's Pi integration teaches

Cloudflare shipped `PiHarness` — a first-class adapter that runs the Pi harness inside a Durable Object,
giving it SQLite storage and a **Lifecycle job**: heartbeat while working, due when the next sleeping task
wakes, complete when there's nothing to do, and if the object is evicted mid-run the alarm restarts it and
the run continues from Pi's re-opened storage.

Three things worth taking:

1. **The split is exactly ours, formalised.** Harness = loop + transcript + inbox + tools. Host = storage +
   wake. That's `pi` + `PiHarness`, and it's our `leftspin-sdk` + the App Harness. The difference: they
   express the host contract as an interface. We should too (O12), because it's the thing that lets one
   harness run in three places: a laptop timer, a customer's Node process, our worker fleet.
2. **The minimal durable-job shape is three fields.** Heartbeat while running, a due time, and completion
   when idle — plus re-entrancy on eviction. That's a smaller, cleaner description of what our `wake_at` +
   lease heartbeat + terminal status already do, and it's worth stating this way in our own docs.
3. **They do not own the transport.** The adapter gives you a *watch of state* and lets you send it however
   you like. Libraries that pick a wire protocol stop being libraries.

And one strategic read: a hyperscaler making harnesses pluggable into its durable compute is evidence that
**the harness layer is being absorbed by platforms**. That's fine for us — we're not selling the harness —
but it's the reason the paid product has to be the durability + isolation + per-user-state envelope, and the
harness has to be good enough to spread on its own. It also sets the bar for what "not a wrapper" means:
Pi is ~a loop and an inbox. Ours must be a loop, an inbox, a two-breakpoint cache, a budget, and a
playbook catalog, or we've shipped a generic harness with mobile colouring.

## 13. The opinions — what makes this not a wrapper

Each is small to build and none of them is what a general harness would choose. These are the reason the
package exists.

**O1 · Two cache breakpoints: app prefix, then user block.** A general harness caches one prompt per
session. An app has *millions* of sessions that share 90% of their prefix. So: `[appPrefix]` (identity,
tools, policy — identical for every user, cache-hit across the whole user base) → `[userBlock]` (profile,
memory summary, preferences — stable per user, changes daily) → `[tail]` (this request). Two breakpoints,
two hit rates, both reported. **No harness does this, because no harness has many users per prefix.**

**O2 · Budget-first, not turn-first.** Every run declares `maxSteps` *and* `maxCostUsd` before the first
token. Exceeding either ends the run with a typed event, not an exception. General harnesses count turns;
mobile apps need a money ceiling per request, because the payer is the app, not the caller.

**O3 · The degenerate path costs nothing.** A one-shot request must not pay for the loop's machinery: no
tool registry walk, no journal write on the critical path (async), one provider call, first byte as fast as
the provider allows. T1/T2 are the majority of mobile volume and must never be slower than a raw fetch.

**O4 · Memory is a frozen, bounded snapshot — details are searched, not prepended.** Hermes caps memory
(2.2k / 1.4k chars), injects it as a snapshot frozen at session start *specifically to preserve the prefix
cache*, and lets writes land immediately without mutating the running prompt. Adopt exactly that per user:
the userBlock is a bounded snapshot written on a boundary (new day, new session, explicit refresh), never
mid-run. Anything that doesn't fit goes behind `memory.search()`, which the loop calls only when the task
needs it. This is the resolution of the cache-vs-memory tension: bounded injection for continuity, search
for recall.

**O5 · Hot tools inline, the rest behind `load_tool`.** Tool schemas are prefix tokens; a 30-tool app pays
for 30 schemas on every request. Inline the 8 most-used, list the rest as one line each, load a schema on
demand. Crossover: this wins above ~12 tools even after paying one cache miss for the load.

**O6 · Proactive runs are a trigger type, with a zero-LLM fast path.** `trigger: "user" | "event" |
"schedule"` (Hermes's cron model, not a bespoke heartbeat system), plus, from OpenClaw's heartbeat, the
guards that keep it from misfiring: active hours, busy deferral, event wakes, flood guard, and a
`NO_REPLY`/silent outcome. Two more rules from Hermes's cron are worth copying verbatim: **preflight the
app before the run** (keys resolve, playbooks valid, tool allowlist present — otherwise block and alert
once, spending zero tokens), and **one receipt per fire** so a completion push is delivered exactly once
across restarts. And the cheapest win: most T8 runs need no model at all — "your render is done" is a
template plus a JSON payload. Give that path a first-class shape (Hermes calls it no-agent mode) so
proactive pushes cost nothing instead of one LLM call per user.

**O7 · Playbooks load as tail blocks, never into the prefix.** A booking playbook, a media playbook — 300
lines of instructions each. Putting them in the prefix makes every app's cache cold the moment it has two
journeys. They append to the tail for the run that needs them and disappear.

**O8 · A scout is a cheaper loop, not a second agent.** `scout(task)` runs a nested loop on a small model
with a hard token budget and returns **text only**. It costs one tail block in the parent and saves the
parent's context from ten tool results. No shared memory, no tool inheritance, no nesting.

**O9 · The journal is the only state.** No in-memory session object survives a call. A run is a sequence of
steps in SQLite (or the App Harness's Postgres); resume = replay from the last completed step. That's why the
same app runs locally and in the cloud with one config change.

**O10 · Compute is a tool, never a feature.** `compute({class, cmd})` with backend config — no fs, no bash,
no sandbox in this package. A harness that ships a shell becomes a security product; ours stays a library.

**O11 · Record the bytes you actually sent.** Hermes keeps an `api_content` sidecar — the exact string
sent to the API when it differs from the stored message — purely so a replay reproduces the same prefix and
the cache behaves. Do the same: journal `{appPrefixHash, userBlockHash, prefixTokens, tailBytesHash}` per
request. Without it, "the same run cost 40% more on replay" is unexplainable, and a prompt change can't be
attributed to a cost change.

**O12 · The harness declares what it needs; the host provides it.** No scheduler inside the harness. It
requires exactly two capabilities from whatever runs it: a `Store` (durable event/step history) and a `Wake`
(schedule a resume, heartbeat while working, clear when done). Local: a timer + SQLite. Customer's backend:
their own. App Harness: a `wake_at` row and the worker fleet. This is the single interface that makes one
harness run in three places, and it's what Cloudflare does with `PiHarness` inside a Durable Object —
worth copying exactly, down to the three-field shape (heartbeat while running, due time, completion when
idle). A harness that owns its own scheduler can't be embedded anywhere it doesn't control the clock.

**O13 · Mid-run user messages are an inbox, not a new run.** A mobile user taps "make it cheaper" while a
render is in flight, or sends a second message before the first finishes. Pi models this as an **inbox** of
follow-ups and steers, delivered between steps. Do the same: messages arrive in a queue on the run, are
delivered at step boundaries (never mid-provider-call), and are journaled as steers so replay stays exact.
Rules: last-writer-wins per steer kind, at most one delivered per step, and a steer can cancel but never
rewrite history.

## 14. Interface deltas these opinions require (extends §5)

```ts
export interface RunInput {
  input: string | object;
  user?: { id: string; profile?: Record<string, unknown> };  // → userBlock
  trigger?: "user" | "event" | "schedule";                   // O6
  shape?: "extract" | "media" | "converse" | "plan" | "research" | "transact" | "ui" | "batch";
  playbooks?: string[];                                      // O7, allowlisted per app
  budget?: { maxSteps: number; maxCostUsd: number };         // O2
  inbox?: InboxMessage[];                                    // O13, delivered between steps
}

export interface Wake {                                      // O12 — the only durability the harness needs
  schedule(runId: string, at: Date): Promise<void>;           // "resume me then"
  heartbeat(runId: string): Promise<void>;                    // "still working"
  clear(runId: string): Promise<void>;                        // "nothing left to do"
}

export interface InboxMessage {                              // O13
  kind: "steer" | "cancel" | "note";
  text: string;
  at: number;
}

export interface CachePlan {                                  // O1
  appPrefix: { bytes: string; hash: string; breakpoint: true };
  userBlock?: { bytes: string; hash: string; breakpoint: true };
  tail: string;
}

export interface Tool {
  // …§5 fields…
  hot?: boolean;        // O5: schema inlined into appPrefix; otherwise catalog-only
}

export interface Harness {
  run(input: RunInput, opts?: RunOptions): Promise<RunResult>;
  stream(input: RunInput): AsyncIterable<Event>;
  watch(runId: string): AsyncIterable<Event>;               // transport-agnostic re-attach
  scout(task: string, opts?: { maxTokens?: number }): Promise<string>;   // O8
}
```

**Metrics every run must emit** (this is what the README table prints): `ttft_ms`, `steps`,
`tokens_in`, `tokens_out`, `cache_read_tokens`, `cache_write_tokens`, `app_prefix_hash`,
`user_block_hash`, `cost_usd`, `shape`. If a metric is missing, the run is not compliant.

## 15. What would make this plan wrong

- If a single breakpoint (app prefix only) gets ≥80% of the achievable savings, **O1 is over-built** —
  measure it in M1 and drop the user block.
- If real apps have ≤8 tools, **O5 is unnecessary** — keep the simpler version and delete `load_tool`.
- If no design partner wants proactive runs in the first two months, **O6 waits** — it's the only opinion
  that requires the App Harness to schedule anything.
- If nobody embeds the harness in their own backend after three months, **O12 collapses to `Store`** — the
  `Wake` interface only earns its keep if the harness runs in a host we don't control.
- If steers never appear in real apps, **O13 goes** — an inbox is only justified when runs are long enough
  for a user to change their mind mid-flight.
