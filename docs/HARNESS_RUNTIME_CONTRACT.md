# App SDK ↔ App Harness contract — one loop, two implementations

> **Status: proposed.** Subordinate to [`OFFERINGS_AND_STACK.md`](OFFERINGS_AND_STACK.md) for the compute
> model and to [`APP_HARNESS_PLAN.md`](APP_HARNESS_PLAN.md) for the harness's own design. **Authoritative
> for one thing:** the HTTP and artifact contract between `leftspin-sdk` (separate MIT repo,
> `odtboun/leftspin-harness`) and this service. Where this document and the code disagree, one of them is
> a bug — name it in a PR rather than picking a side in chat.
>
> Companions: [`EXECUTION_ENVIRONMENTS.md`](EXECUTION_ENVIRONMENTS.md) (three runtimes, A/B/C),
> [`ARCHITECTURE.md`](ARCHITECTURE.md) (engine semantics), [`ARCHITECTURE_STAGES.md`](ARCHITECTURE_STAGES.md)
> (stage topology), [`OSS_BOUNDARY.md`](OSS_BOUNDARY.md) (licence split).
>
> **Terms after the rename.** The product in this repo is the **Leftspin App Harness** (binary
> `harness`, operator commands `harness serve|worker|migrate|seed|doctor`). The library that supplies the
> loop is the **Leftspin App SDK** (`leftspin-sdk`, MIT, `odtboun/leftspin-sdk`); this document still
> calls it "the harness" because that is its role in the contract. "This runtime" means the App Harness
> service, and "runtime A/B/C" are the execution environments of `EXECUTION_ENVIRONMENTS.md`, not the
> product.

---

## 0. The decision, in one paragraph

The **harness is the spec and the loop**; the App Harness is **one implementation of that spec** plus the
four things a laptop cannot have — a journal that survives the machine, isolation you can prove,
metering, and compute. Every level of the product runs the *same* loop on the *same* contract; the level
is how much envelope a customer buys. The consequence is uncomfortable and it is the point of this
document: **anywhere this repo re-implements the loop instead of implementing the contract is a fork to
remove.** Three places do that today (§5). Two more are missing outright (§3, items 1–4).

The contract has five parts, and none of them requires new infrastructure: a versioned **app context
artifact**, a **packager whose output is a hash**, a **context-shaped run API**, **events and metrics
that decompose cost**, and **tool declarations that carry a reconciliation mode**.

---

## 1. Where the seam is — and where it is not

```
  mobile app ──► ( pk_ → JWT ) ──► runtime A: /v1/runs ──► engine workers ──► journal
                                       │                      │
                                       │                      └─► tools (declared by the app context)
                                       ▼
                                  SSE /v1/runs/:id/events

  app-harness ──► (L0) in the customer's own process, no runtime involved
                    └─► (L1+) a *client* of runtime A: POST /v1/session → /v1/runs → SSE
```

**The harness is never in the request path, at any level.** That is not a preference; it follows from
`EXECUTION_ENVIRONMENTS.md` §1: runtime A is a normal service holding DB connections, and putting a Node
process between the phone and the engine would add a hop, a second failure domain and a second place
where the prompt is assembled. The harness is (a) the OSS on-ramp, (b) the local eval/dev loop, (c) the
reference implementation the Rust one is checked against.

| Owned by the harness (the spec) | Owned by the App Harness (the envelope) |
|---|---|
| what a run *is*: shape, budget, steps, terminal event | where a run lives: Postgres journal, leases, fencing |
| prompt packaging rules + the prefix hash | storing the context artifact and which version ran |
| tool declaration shape and the three modes | executing the tool with exactly-once accounting |
| provider normalisation (usage, cache tokens) | provider credentials, quotas, metering, abuse limits |
| local journal, evals, bench | cross-machine durability, isolation, scheduling, compute |

---

## 2. The contract

### 2.1 App context as a versioned, immutable artifact

Today an app's prompting is a mutable JSON blob (`apps.config`) plus three hardcoded workflow defaults.
Replace that with an artifact the harness can produce and the App Harness can execute:

```jsonc
// POST /v1/admin/apps/:id/contexts   (x-secret-key)
{
  "config_hash": "sha256 of the canonical file set",   // computed, not supplied
  "files": {
    "app.md": "---\nname: …\n---\n<prompt body>",       // raw, byte-normalised
    "tools/search_flights.yaml": "description: …\nmode: idempotent\nschema: …",
    "prompts/refund.md": "…",
    "evals/smoke.jsonl": "…"
  }
}
→ { "version": 7, "config_hash": "…" }
```

Storage: `app_contexts(app_id, version, config_hash, files jsonb)` with `apps.active_context_version`.
Rules:

- **Immutable.** A change is a new version. Rollback is a pointer move, not an edit — which is also the
  rollback story for a bad prompt.
- **The run records the version and the hash.** `runs.config_version` / `config_snapshot` already exist;
  extend them to point at the artifact, don't add a second versioning scheme.
- **`leftspin/` is the input format.** The CLI (`leftspin init --api …`) or a deploy step uploads the
  directory; nothing human-authored is translated on the way in.

Why this is the load-bearing piece: without it, "which prompt produced this cost" is unanswerable, the
prefix cannot be cached by construction, and the OSS directory format has no path into the product.

### 2.2 The packaged prefix (the packager is a spec, and it must be pure)

Given `(context version, user block, input)` the App Harness must produce, **server-side**:

```jsonc
{
  "app_prefix": { "bytes": "…", "hash": "sha256", "tokens_est": 1531, "tools": [ … ] },
  "user_block": { "bytes": "…", "hash": "sha256" } | null,
  "tail": "…", "tail_hash": "sha256"
}
```

Conventions, identical to `src/context/packager.ts` in the harness:

1. Sections in fixed order: system prompt → tool catalogue (only catalogued tools) → policy → examples.
2. Canonical JSON for every structured block: keys sorted, no insignificant whitespace, numbers unquoted.
3. Byte normalisation: LF only, no trailing whitespace, no trailing newline on the assembled prefix.
4. **Nothing volatile in the prefix** — no clock, no request id, no user id, no map order.
5. Tool schemas are **not** pasted into the system text; they ride in the provider's native field, and
   `app_prefix.hash = sha256(canonicalJson({ system, tools }))` so a schema edit invalidates the cache.
6. Two breakpoints: `app_prefix` (shared by every user of the app) and `user_block` (frozen at run start,
   built from `memories` + `users.meta`, never supplied by the client).

> **Packaging is server-side, always.** A client-supplied prefix would let two clients with a stale copy
> produce two cache entries for one app, and it would let an app inject whatever prompt it likes into a
> run the operator is billed for. The client sends the tail; the App Harness owns the prefix.

**Which implementation is production:** the Rust one. The TypeScript one stays the reference and the
local dev loop, and both are held to the same fixtures (§6). Two implementations is the cost of shipping
an importable library; the fixtures are how the cost stays small.

### 2.3 The run API

```
POST /v1/runs                       Authorization: Bearer <user JWT>
{
  "input": "…" | { … },
  "shape": "extract|media|converse|plan|research|transact|ui|batch",   // default "converse"
  "playbooks": ["refund"],                                            // allowlisted by the context
  "budget": { "max_steps": 6, "max_cost_usd": 0.25 },
  "idempotency_key": "…",                                             // already supported
  "schedule_at": "…"                                                  // already supported
}
→ { "run_id": "…", "status": "queued", "app_prefix_hash": "…", "stream_url": "…" }
```

The client sends **only the tail**. The app prefix comes from the active context version; the user block
is built server-side from `memories` + `users.meta` (both already exist) and frozen for the run. There is
deliberately no `user_block` field in this request — accepting one would let a client choose its own
cached prefix, which is the same mistake as accepting a client-supplied system prompt.

`workflow` stays for one release as a compatibility shim that maps the three legacy names onto a context
plus a shape; then it is deleted. Reason it cannot stay: a workflow enum can express three hardcoded
prompts, and the harness can express nine shapes, declared tools, playbooks and budgets. Everything above
"one chat prompt" is unreachable through it.

### 2.4 What every run must report

On the run resource (`GET /v1/runs/:id`) and as a terminal event, so a dashboard and the OSS README print
the same table:

```jsonc
{
  "status": "completed|failed|canceled|waiting",
  "output": "…",
  "usage": {
    "tokens_in": 0, "tokens_out": 0,
    "cache_read_tokens": 0, "cache_write_tokens": 0,
    "cost_usd": 0,
    "ttft_ms": 0
  },
  "app_prefix_hash": "…", "user_block_hash": "…", "prefix_tokens_est": 0,
  "context_version": 7
}
```

`cache_read_tokens` is not optional. It is the number the entire caching claim rests on, and today it does
not exist anywhere in `crates/agentos/src` (§5.3).

**The provider's own receipt is a second number, and it is not `cost_usd`.** `cost_usd` here is the
estimate from a price table; `provider_cost_usd` is what the provider says it will bill (OpenRouter
returns `usage.cost`; Anthropic and OpenAI do not return a receipt at all). The harness surfaces both
(`metrics.costUsd`, `metrics.providerCostUsd`) and keeps "absent" distinct from zero, because on a router
the two numbers diverge the moment it picks a different vendor. The App Harness reports the estimate today;
adding the receipt is a column on `usage_records` and a field here, not a semantic change — record it as
a follow-up rather than silently pretending the estimate is the bill.

For media there is nothing to reconcile: a generation is priced from its binding as `unit × quantity`
(`image`, `second`, `minute`, `kchar`, `job`), and that product is both the estimate a budget is checked
against and the number written to `usage_records`. Because it is known in advance, `model_call` compares it
with `input.budget.max_cost_usd` **before** submitting the job — a generated clip cannot be un-bought — and
refuses with `budget_exceeded` rather than discovering the overrun after the vendor was paid.

### 2.5 Tools: declaration carries the mode, the engine journals the intent

The declaration lives with the app context (`tools/<name>.yaml`), so what the model sees and what the
operator reviews are the same file. The handler lives in this repo (or in the harness, locally).

| Mode | Meaning | Engine behaviour on resume |
|---|---|---|
| `idempotent` | running twice is harmless | re-executes |
| `reconcilable` | the effect can be looked up by key | asks `reconcile(key)` before any re-execution |
| `unreconcilable` | neither | the run **fails** (`tool_indeterminate`), it never guesses |

The ordering rule is already implemented for side effects and must extend to tools:

```
journal intent (tool, args, idempotency_key) → execute → journal result → journal step
```

`workflows/mod.rs::apply_side_effect(kind, key, …)` is the right primitive and the right shape. What is
missing is that the *key* is derived from `(run, step, tool, canonical args)` rather than from the
provider's call id — a re-issued model call invents a new call id, and keying on it defeats the key.
`src/loop/tools.ts::idempotencyKey` is the reference implementation; port it verbatim.

### 2.5.1 Credentials are handles; identity is per run

**(a) A declaration carries a reference, never a value.** A tool declaration names its credential as a
handle (`cred_…`). The value appears in no app context, no model call and no journal entry: the journal
records `${tool, args, credential_handle}` and nothing else. A step whose args would contain a secret is a
bug in the step, not a redaction problem — redaction is a filter that must be right on every write, and
the journal is append-only, so being wrong once is permanent. Secret values live in an encrypted store,
are resolved at call time by the App Harness, and are injected by an egress proxy outside the workload; the
run never holds them. The reason is one sentence: a prompt-injected or replayed run that holds a token can
exfiltrate it, and an append-only journal makes the leak permanent.

**(b) Identity is per run, not per user.** A tool call runs under a short-lived token scoped to
`(app, run, tool)`, minted per invocation and expiring with the run. It is not the user's session JWT:
that is a session credential, one hour, scoped to this deployment's own API, and it must never be handed
to a third party. A tool that needs to know who the user is receives the run's assertion of identity, not
a bearer token that speaks for the session. Actor identity is not end-user identity; the two must not
collapse into one field.

**(c) Status.** `Designed; not implemented — gated on item 5 (tool calling) in §3`. No part of this
subsection describes behaviour that exists today. It is a constraint on the first implementation, not a
description of one: a tool layer that stores a secret value in a declaration, journals one in `args`, or
passes the session JWT to a third party is a regression against this document.

### 2.6 Media: image, audio, video — same shapes on both sides

**Normative documents:** `leftspin-harness/docs/MEDIA.md` (attachments, tail placement, cost units) and
`leftspin-harness/docs/MODEL_BINDINGS.md` (how a model is *selected and called*: one executor plus a
table of declarative bindings, so any model with any modality in or out is a config row). Field names, tail block format, capability
matrix, cost units and error codes live there and this section only records what the App Harness must do
differently. Do not re-specify shapes here; if the two disagree, the harness document wins.

The rule that makes media fit — **bytes never enter the prefix** — is already the reason memory was moved
out of the system prompt (§2.2). Media is the same argument at a larger size: an image is 1–4k unique
tokens per request, so it belongs in the tail and in a provider-native field, never in the cached block.

**Attachments are artifacts.** `artifacts.run_id` is nullable and the table is already tenant-scoped, so
an upload is a normal artifact row with `kind = 'attachment'` and `run_id = null`:

```
POST /v1/attachments      { data: <base64>, mime, modality, name? }
  → artifact row (kind='attachment', run_id=null, meta={modality,width,height,duration_ms,name}) + blob
  → 201 { attachment: { id, modality, mime, name, bytes, width, height, duration_ms }, url }

POST /v1/runs             { workflow: "chat", input: { message }, attachments: ["<artifact id>", …] }
```

Attachments are resolved inside the tenant transaction and must belong to the calling user; an unknown or
foreign id is `404`, not a silent empty list (the RLS trap in reverse). No new table, no new migration.

**What each workflow does with them**

| Workflow | image | audio | video |
|---|---|---|---|
| `chat` | native part to the provider | transcribed first (journaled step), transcript prepended to the message; also passed as `input_audio` when the model is audio-capable | a journaled `video.describe` step calls the media provider's video understanding (Fal `fal-ai/video-understanding`); if that model is not configured, the app must supply frames, and otherwise the run is rejected at creation (`media_unsupported`) |
| `chat` + `voice: true` | — | reply synthesised (TTS) → artifact, `output.audio_artifact_id` | — |
| `studio_job` | `kind: "image"` (default), `reference: <attachment id>` for img2img | — | `kind: "video"`: text-to-video; an **image** reference is image-to-video, a **video** reference is video-to-video (Fal Kling/Wan/LTX-2, `{prompt, video_url}`) |

**Accounting.** Media costs are recorded with the unit the provider bills in — `usage_records.unit` gains
`image`, `second`, `minute`, `kchar` and `job` beside today's `run` and `tokens`. `job` is the per-run unit:
`quantity = 1`, so the binding's price is the whole cost and a duration or character count cannot multiply
it. The `unit` column already exists and has no CHECK constraint, so this is a value, not a schema change. A
generated artifact also carries `provider`, `model` and `cost_micros` in `artifacts.meta`.

**Exactly-once.** Generation happens inside a journaled step, so a resumed run replays the artifact id
instead of paying again. That is the same property `apply_side_effect` gives a real-world side effect, and
it is why generation is a workflow step rather than an HTTP call inside the request.

**Video in is Fal's job, and the user turn never carries a chat video part.** Fal accepts video in two
shapes: *understanding* (`fal-ai/video-understanding`, `{video_url, prompt}` → `{output}`) and
*video-to-video* (Kling/Wan/LTX-2, `{prompt, video_url}`). Both need a reachable URL: the App Harness mints a
**presigned GET** on the deployment's own bucket (`S3_PUBLIC_ENDPOINT` when that bucket is only reachable
inside the network) at the moment the step executes, and falls back to its own signed artifact URL where the
blob backend cannot presign (the filesystem driver). Bytes stay where they already are — read-only, expiring,
no copy at the vendor and no second storage account — because a model provider takes a URL for media input
and never inline bytes. An attachment with no URL at all is `media_invalid` before any spend. The
understanding call is a journaled step: a resumed run replays the description instead of paying twice.

**One semantic input, a list of values.** A `fields` entry is either the string form
(`"image_url": "image_url"`) or the object form (`"image_url": {"name": "image_urls", "array": true}`), which
puts `{"image_urls": [url1, url2, …]}` in the body. An array-shaped field receives **every** attachment of
that modality in the caller's order; a scalar field receives the first, which is what every existing binding
does. `image` accepts up to `MAX_ATTACHMENTS_PER_RUN` (8) stills — the binding, not the capability table,
decides whether it can use more than one.

**The poll ceiling is configuration.** A queued job is polled until `media.poll_max_wait_ms`
(`MEDIA_POLL_MAX_WAIT_MS`, default `600000`) has elapsed, backing off from 250 ms to 1 s per request.
Exceeding it is a `media_provider_error` that names the model and the config key. A measured 280 s video job
is normal for the vendors in scope; a fixed 180 s ceiling failed it.

**Not in v1, and this is the honest line:** no bundled transcoding (no ffmpeg, no image crate), no video
part on a chat completion provider, no duplex audio, no audio track on generated video. The mock produces
real bytes — PNG (already `providers/png.rs`), WAV, GIF — so the offline suite can assert formats rather
than trust them.

### 2.7 Compute leases

`compute` is **one tool** whose backend is a binding — `maritime` | `e2b` | `substrate` — and never a
product surface of its own. The run names the tool; the binding decides who rents the machine. State is
hydrated from the content-addressed store into a per-session machine, the work runs there, the state is
flushed back, and the machine is destroyed at run end: nothing authoritative lives on it, so a lost or
leaked machine leaks a copy of state the store already owns, and a crash costs a re-hydrate rather than a
recovery. Credentials reach the machine the same way they reach any other tool — as a handle resolved by
the egress proxy (§2.5.1), never as a value in the workspace. **The App Harness does not build hypervisors**;
it owns leases, hydration, cost attribution and the record of what touched which machine.

Reference backend: `docs/BOAT_FOR_MOBILE.md`. maritime ephemeral pricing is $0.0055/vCPU-hour +
$0.00275/GB-hour, so a 2 vCPU / 4 GB machine is ~$0.022/hr — a per-session cost in the fractions of a cent
($0.0004 for a one-minute session), with no cluster to operate and no capacity to pre-buy. The bound is
what makes compute a tool rather than a fleet: at that price, a session can be created for one run and
thrown away, which is the only shape that survives "10,000 users × always-on".

Status: `Designed; not implemented — gated on item 5`.

---

## 3. What must land in the MVP

The MVP is L1 (§4): "just hosting the harness". Each row is here because it is cheap now and expensive
after the first paying app exists.

| # | Change | Anchor today | Cost (est.) | State |
|---|---|---|---|---|
| 1 | `app_contexts` table + `active_context_version`; run records the version | `api/runs.rs::CreateRun` inserts `config_version` + `config_snapshot` — extend | 1 migration + ~1 day | **landed** — `migrations/0006_harness_contract.sql`; `POST/GET /v1/admin/apps/{id}/context` |
| 2 | Rust packager: canonical JSON, section order, `sha256({system, tools})` | `workflows/mod.rs:243 system_prompt()` returns a string | ~1–2 days | **landed** — `crates/agentos/src/prompt.rs`; byte-identical to the TS packager (§6, case 1) |
| 3 | Cache + prefix fields on the run and in `usage` | zero matches for `cache_read`, `prefix_hash`, `cached_tokens` in `crates/` | 1 migration + adapter plumbing, ~1 day | **landed** — `runs.cache_read_tokens` / `cache_write_tokens`, `usage_records` too; OpenRouter reads `prompt_tokens_details.cached_tokens` and subtracts |
| 4 | Memory moves out of the system prompt into the user block | `workflows/chat.rs:78` concatenates memory **inside** the cached block | small diff, ~half a day | **landed** — system = app prefix only; memory + `users.meta` become a second system segment |
| 5 | Tool declarations read from the context; modes enforced; intent-before-effect | `apply_side_effect` exists; modes do not, and `LlmRequest` has **no `tools` field** — this is new capability, not a port | ~8–12 days | **not started** |
| 6 | Per-run budget (`max_cost_usd`, `max_steps`) beside the existing quotas | `enforce_quota` is monthly/daily only | ~half a day | **landed (money only)** — `max_cost_usd` checked before every step, and in `model_call` against the call's own estimate before it is submitted; `max_steps` still absent |
| 7 | Per-app provider credentials | `state.rs:18 llm: Arc<dyn Llm>` is process-wide; `route_model` picks a *model* only | see §8.1 — a product decision first | **blocked on §8.1** |

**Not in the MVP, and deliberately:** compute/sandbox (L3, §2.7), schedules, multi-region, dashboards, a second
journal. The seam for L3 should still exist as a stub — one tool named `compute` with backend `"disabled"`
— because the credential-handle shape cannot be retrofitted.

---

### 3.1 What the App SDK does that the App Harness deliberately does not

The harness gained four behaviours from its first real integration (an iOS app on
`translateai/backend-harness`, `HARNESS_FEEDBACK.md`). Two are conformance surface and two are
harness-only, and the difference matters when reading a bug report from either side:

| Behaviour | App SDK | App Harness | Why |
|---|---|---|---|
| The run's user on every tool context (`ctx.user`) | yes | yes, by construction — a run belongs to a user | in-process libraries need it in the context; a hosted runtime gets it from the row |
| The provider's receipt beside the estimate | yes (`providerCostUsd`) | not yet (estimate only) | a column on `usage_records`, listed above |
| `contract` — state a JSON Schema in the tail, validate, one repair, then fail closed | yes (`contract_invalid`) | **no** | it is a prompt-shaping decision inside the loop; the App Harness packs and meters, and a workflow that wants structure asks for it in its own step |
| Orphan-intent resolution on resume (an intent with no step record is reconciled before the model is asked anything) | yes | **verify** — the engine leases and fences steps, so the shape differs; the property to check is the same: a run must never report success while an effect of unknown outcome sits in its journal | different journals, same invariant |

Everything in §2.2 and §2.4 — the packing order, the three hashes, the counters — stays conformance
surface, and §6 is where that is pinned. A behaviour that only exists on one side is named here rather
than discovered by an integrator.

## 4. The levels

These are **product levels**, not a new taxonomy: each is a subset of runtime **A**, plus **C** at the top.
See `EXECUTION_ENVIRONMENTS.md` §1 for A/B/C.

| Level | What the customer buys | What runtime A must have | Trigger to promote |
|---|---|---|---|
| **L0 — library** | the loop, packager, evals on their laptop, their key, no account | nothing | already shipping |
| **L1 — hosted run** | the same app, no ops: durable journal across deploys, per-user isolation, metered cost, the cache working | items 1–4, 6, 7; SSE replay (exists); quotas (exists) | first studio that will not self-host |
| **L2 — durable orchestration** | multi-step tool loops with real side effects, approvals surviving app-close, schedules | item 5; approvals as journal steps; one receipt per fire | first app whose value is a *completed action*, not a reply |
| **L3 — compute / workspace** | an agent operating a machine: browser, files, code | runtime **C** attaches as one `compute` tool with a backend + opaque credential handle; state pinned per run; the loop stays in A | first partner who needs "operate this site", not "answer this question" |

Nothing above L1 changes the contract — that is the test of whether this document is right. If a level
needs a new field in §2, that is a flag that the level is really a different product.

---

## 5. Corrections to what exists today

1. **`POST /v1/runs` takes a workflow enum.** `api/runs.rs::CreateRun.workflow` validated against
   `WORKFLOWS = ["chat", "studio_job", "subscription_audit"]`. Every new app shape would add a Rust
   branch — the "special-case the user's own apps" trap this repo already warns about. `chat` and
   `subscription_audit` should collapse into "run this app's context"; `studio_job` stays a workflow only
   because media has provider-async semantics that genuinely differ.
2. **Memory is concatenated inside the cached system prompt** (`workflows/chat.rs:78-86`). Every user's
   prefix is therefore unique, and because memory is written mid-conversation, even the per-user prefix
   changes between turns. The cross-user hit rate this product sells is currently ~0 — and invisible,
   because of item 3.
3. **No cache accounting exists.** `grep -rn "cache_read\|cache_hit\|prefix_hash\|cached_tokens"
   crates/agentos/src` returns nothing. Cost per run is tracked (`cost_micros`); where the tokens came
   from is not. A cost claim you cannot decompose is one you cannot defend to a buyer.
4. **The provider is process-wide** (`state.rs:18`). Every app on a deployment shares one key and one
   provider. That is fine for a single-tenant deployment and incompatible with L1 for more than one
   customer. §8.1 decides it.

---

## 6. The conformance suite (the artifact that keeps "same harness" true)

A directory of fixtures that both implementations must pass, in both CIs:

```
conformance/
  cases/tools-and-policy/
    context/                 app.md, tools/*.yaml, prompts/*.md
    input.json               { input, playbooks, shape, budget }
    expected/
      prefix.bytes           exact bytes, byte-for-byte
      prefix.sha256
      user_block.sha256
      events.jsonl           the event sequence with volatile fields blanked
      journal.json           intents, results, step order, idempotency keys
```

Rules that make it useful rather than decorative:

- **Byte equality**, not "contains". A prefix assertion that tolerates whitespace does not test caching.
- **Event sequence with volatile fields removed** (ids, timings), so it pins semantics without brittleness.
- **Journal ordering**, including the crash cases: kill after intent, after effect, after result — the four
  windows in `leftspin-harness/ARCHITECTURE.md` §3.
- **Cost arithmetic** from a fixed usage payload, so a pricing change shows up as a fixture diff.
- Coverage over the shared subset only. The App Harness is allowed to be more (approvals, artifacts, leases,
  ledger); the suite must not force either side down to the other's feature set.

First six cases worth writing: T1 extract (no tools), T3 converse (user block), T4 plan (2 tool rounds),
T6 transact (unreconcilable + crash), O5 `load_tool` with 9 declared tools, and a prefix-edit case that
must change the hash.

**Case 1 is already real, without the fixture directory.** `leftspin push` (harness) loads
`leftspin/`, normalises it and posts the spec; the App Harness packs it independently in
`crates/agentos/src/prompt.rs`. On the `wander` fixture both sides report prefix
`9af73a0f14e6762af6647f4e7631b24544a330c4b6f0569e37aca705bd226931` and 297 estimated tokens, and the
run records that same hash. Two independent implementations of the same rules, one hash — which is the
only useful meaning of "the same harness". The fixture directory still adds the event sequence and the
journal ordering; those are not covered yet.

---

## 7. What this does not change

- **No new infrastructure.** Everything in §3 is Postgres columns, one table, and pure functions. Stage 0
  cost stays $0–20; no new service, no queue, no cache server, no sandbox.
- **The engine's durability model.** Leases, fencing, `claim_run()`, RLS and the ledger are correct as
  built; this contract sits on top of them.
- **The licence split.** `OSS_BOUNDARY.md` covers this repo (Apache-2.0 for the harness core and the API clients, MIT for the SDK).
  The harness is a separate MIT repo, and that document now carries the row and reserves the word
  "harness" for the package (see §8.2).

---

## 8. Open decisions

| # | Decision | Options | Trigger that settles it |
|---|---|---|---|
| 1 | Per-app provider credentials | (a) our key, resold per token; (b) BYO key per app, encrypted with rotation; (c) both, per-plan | the first customer who asks "whose OpenAI bill is this?" — decide before L1 has two tenants |
| 2 | Licence row for the harness repo | **Resolved.** `OSS_BOUNDARY.md` §3 now has the MIT row for `odtboun/leftspin-harness`, and "harness" is reserved for the package — its `scripts/` row no longer says "Dev/CI harness" | — |
| 3 | How `leftspin/` reaches the App Harness | **Resolved for push:** `leftspin push --api <url> --app <id> --secret-key sk_…` parses the directory and posts normalised JSON to `POST /v1/admin/apps/:id/context`; the App Harness never parses YAML. Pull-from-git remains future work | — |
| 4 | Does `studio_job` stay a workflow | keep (provider-async media semantics), or express it as a context + a `generate_media` tool | after item 5 lands and one media app runs the context path |
| 5 | Where `reconcile()` lives for L2 | app-side (the customer implements it, as in the harness) or operator-side per tool kind | the first `unreconcilable` tool in a paying app |

---

## 9. Cost per stage

| Stage | What changes | Infra delta | Engineering (est.) |
|---|---|---|---|
| 0 — now | items 1–4 | **$0** | ~4–6 days |
| 1 — first paying customer | items 5–7 + conformance suite | **$0** (uses stage-1 host already planned) | ~2–3 weeks |
| 2 — SLA | nothing in this document | — | — |
| BYOC | nothing in this document | their bill | — |

The honest summary: **items 1–4 are free in infrastructure and cheap in time (~a week), and they are what
make the cache claim true. Item 5 is the expensive one** — the App Harness has no tool calling at all today
(`LlmRequest` carries no `tools`, the provider adapter ignores `tool_calls`), so it is new capability
rather than a port. Everything after item 4 is a consequence of item 5.

Its value is that it converts "we also have an OSS harness" into "the product runs the same loop the
customer already ran locally", which is the only version of the open-core story that survives a
technical buyer's questions.

---

## References

- `leftspin-harness/ARCHITECTURE.md` — the loop, the write ordering, the four crash windows, deviations
  from `APP_HARNESS_PLAN.md`.
- `leftspin-harness/src/context/packager.ts` — the reference packager (§2.2 is a description of it).
- `leftspin-harness/src/loop/tools.ts` — idempotency key and the three modes (§2.5).
- `leftspin-harness/src/remote/client.ts` — the client side of §2.3/§2.4, and `mapEvent` as the escape
  hatch when the App Harness event vocabulary changes.
