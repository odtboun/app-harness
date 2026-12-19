# Leftspin App Harness

<p align="center">
  <img src="docs/assets/cover.png" alt="Leftspin App Harness — the backend behind mobile AI features" width="100%" />
</p>

**The self-hostable service behind mobile apps with AI features and agents.** One SDK instead of a
hand-built gateway: provider keys stay server-side, multi-step jobs survive the app closing *and* the
backend dying, every user's memory and actions are isolated and audited, and the App Harness emits the
conversion signals your ad accounts actually need.

This repository *is* the App Harness — the part you run. **One container, your cloud, your keys,
Apache-2.0.** The embedded library and its CLI (`leftspin-sdk`, `leftspin init`) live in the App SDK.

> **Status: M0 — working local sandbox.** Real Rust service, real Postgres, real S3 API, real worker
> process, real SDK, real iOS/Android app. Model providers are deterministic mocks until you add keys.
> Known gaps are listed in [`AGENTS.md`](AGENTS.md).

---

## Use a coding agent

Paste this into Claude Code, Codex or Cursor, from your app's repository:

```
Read https://github.com/odtboun/app-harness/blob/main/AGENTS.md first — it has the hard
rules and the known gaps. Then add leftspin to this iOS app: ask me for the backend URL and admin
key (or use my local sandbox at http://localhost:8080). Run `leftspin init` to create the app and
write Leftspin.xcconfig, add packages/client-swift to the Xcode project, and replace exactly one call —
the one that talks to my AI backend — with client.chat(...) or client.createRun(.studioJob, ...).
Do not change my UI or business logic, and show me the diff before applying it. Then run it in the
simulator and use `leftspin runs tail <run-id>` to show me what happened.
```

The agent-reader entry point is [`AGENTS.md`](AGENTS.md); the same content is at
[`llms.txt`](llms.txt) for tools that look for it.

---

## Quickstart

```bash
make setup    # node deps + SDK build + cargo build
make dev      # postgres, minio(S3), migrations, 2 demo apps, API, worker, signal sink
make e2e      # 18 suites, 394 checks; includes killing the worker mid-job
make ios      # demo app in the iOS simulator     (android: make android)
```

`make dev` prints the health payload and the demo-app keys. The Expo app reads its publishable keys
from `apps/demo-mobile/.env.local`, which `make dev` writes for you — no manual wiring.

**Prerequisites:** Rust (stable), Node 22+, Postgres 16 (`brew install postgresql@16`), MinIO + mc
(`brew install minio minio-mc`) — or Docker + colima for the container path — and Xcode for iOS.
`make doctor` reports what's wired and what's mocked.

---

## What this is

A server-side execution layer a mobile app plugs into:

| You get | Instead of |
|---|---|
| Durable runs — journaled steps, timers, approvals, resume after a crash | A queue that loses state on redeploy |
| Per-user isolation enforced in the database, plus a hash-chained audit ledger | `WHERE user_id = ?` and hope |
| SSE streaming with sequence ids and replay after a reconnect | A WebSocket you rebuild from scratch |
| Provider-agnostic gateway (OpenRouter, fal, BYOK); keys never on device | Shipping an API key in the IPA |
| Metering per protected user, quota enforcement, cost per run | Guessing your unit economics |
| Conversion events (Meta-CAPI-shaped) with dedup and an outbox | Double-counted events that hurt ad optimisation |

**Not** an agent framework, not a BaaS, not an MMP. It is the harness your agent runs on — you bring
the context and tools, it runs the loop: durable, isolated per user, metered, with approvals.

---

## How it works

```
 iOS / Android (Expo)
   │  publishable key → user JWT, HTTPS + SSE
   ▼
 API (Rust/axum, stateless)  ─────────────►  Postgres
   │  session, runs, memory, ledger            runs · run_steps (journal) · run_events
   │  SSE tail of run_events                   memories · ledger (hash chain) · usage
   │  signed artifact URLs                     approvals · conversion_events · notifications
   │
   ├──► S3 (MinIO natively, floci/S3 in Docker)   artifacts
   └──► Worker fleet (Rust)  ───────────────►  OpenRouter · fal · push · webhook sinks
              ▲
              └── claim_run() — the only cross-tenant dispatcher (SECURITY DEFINER)
```

Engine semantics, the isolation model, and the failure behaviour (leases with fencing tokens,
at-least-once + idempotent effects): [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md).

---

## Run it

### Native (default — fastest loop)

```bash
make dev          # idempotent; safe to re-run
make stop         # stops api + worker + sink (keeps data)
```

| Service | Port |
|---|---|
| API | 8080 |
| MinIO S3 / console | 9000 / 9001 |
| Signal sink (stand-in for Meta CAPI) | 8099 |
| Expo / Metro | 8081 |

Logs in `.data/logs/{api,worker,minio,sink}.log`, PIDs in `.data/pids/`.

### Docker (prod-shaped: separate containers, AWS emulator)

```bash
make up           # api, worker, postgres(:5433), floci(:4566), bucket bootstrap, sink
make keys         # point the Expo app at the container stack
make logs
make down
```

`floci` is a local AWS: S3 today, with SQS / Secrets Manager / CloudWatch available for what v1 adds.
Both paths serve `:8080`, so run one at a time. `make up` starts colima if the daemon is down.

---

## The demo app

`apps/demo-mobile` is one Expo app hosting two tenants:

- **Luma Studio** — a tier-3 media pipeline: plan → generate 2 images → review → **approval** → publish.
- **Nova** — a tier-2 streaming assistant with per-user memory.

Tabs: **Chat** (token streaming, cost-routing chip), **Studio** (progress, approval card, real
artifacts), **Activity** (run list + step journal with attempt counts), **Account** (usage, ledger
verification, memory, conversion-event dedupe).

Sign in with two different user ids to see the isolation proof — the second user sees nothing.

---

## Prove it

```bash
make e2e            # 18 suites · 394 checks: App Harness, agent, workbench, BYOK, lifecycle, cloud, stage-0 (~5 min)
make e2e-workbench  # control plane: 16 checks (apps, keys, audit, rotation, CLI)
make e2e-docker     # container path: 9 checks, includes killing the worker *container*
```

Every push runs the same suite on GitHub Actions (`.github/workflows/ci.yml`): `fmt` + `clippy -D warnings`
+ TypeScript checks, the acceptance run against a real Postgres and MinIO, and a Docker image build.
Locally, `bash scripts/ci.sh` runs exactly what CI runs.

The suite asserts the claims, not just the happy path:

| Claim | How it's tested |
|---|---|
| Keys never reach the device | token, API surface, and run payloads inspected for key material |
| Jobs survive a crash | `SIGKILL` the worker mid-render → resume, `plan` still attempt 1 — **measured 5.9 s at `LEASE_SECONDS=5`** (5 s lease + ~1 s claim poll); at the 30 s default it is ~31 s by construction. The number is the lease TTL, not process start |
| Retries are real and bounded | forced provider failure → attempt 2 succeeds; forced-always → `failed` after 3 |
| Side effects happen once | exactly one publish row after crash + resume |
| Reconnects don't lose tokens | kill the API mid-answer, resume from last seq: 27 chars + 274 replayed = 301 exact |
| Isolation is enforced | user B gets 404 on A's run, empty ledger, empty memory |
| The ledger can't be edited | a direct SQL `UPDATE` is rejected by the DB trigger |
| Billing is per protected user | meter rows, `402 quota_exceeded` on breach |
| Signals aren't double-counted | same dedup key twice → one delivery to a real HTTP sink |

---

## Workbench (the control plane)

The App Harness serves the app's end users; the workbench is how *you* operate it. Same program, separate
surface, separate blast radius — a workbench deploy must never touch streaming.

```bash
harness apps list                                   # every app + users, runs, spend, protected users
harness apps create --name "Luma" --slug luma --config '{"plan":"pilot"}'
harness apps config --app <id> --secret-key sk_… --json '{"limits":{"runs_per_day_per_user":50}}'
harness apps overview --app <id> --secret-key sk_…
harness apps rotate --app <id> --secret-key sk_…    # revokes every live session token
harness runs   --app <id> --secret-key sk_… --status waiting
harness runs   tail <run-id> --app <id> --secret-key sk_…      # live journal in a terminal
harness runs   replay <run-id> --app <id> --secret-key sk_…    # re-drive it from the journal
harness ledger --app <id> --secret-key sk_… --verify
```

`apps list` (bootstrap key) is the operator landing page; everything else is scoped to one app's secret
key. Every mutation — app creation, config change, key rotation — lands in the app's hash-chained audit
ledger with `actor=admin`, so the audit trail covers the control plane too, not just runs.

## Deploying

One image is a complete backend (Postgres + API + worker + scheduler):

```bash
make deploy-image                 # or: docker build -f deploy/allinone/Dockerfile -t app-harness:allinone .
make deploy-local                 # run it on :8090 with demo apps, mock models

# or any VPS, from this checkout — one command, prints the admin key at the end
harness deploy --host root@host --domain api.example.com --email you@example.com
#   (--dry-run prints the ssh/rsync commands instead of running them)

# prove the deployment, then rotate its secrets
HARNESS_API=https://api.example.com ADMIN_KEY=adm_… make smoke
harness secrets rotate --file /data/secrets.env        # inside the container
```

`make smoke` runs 10 checks against the deployed URL — TLS with a real certificate, app
creation, a session, a completed chat run, the SSE replay, usage, and the ledger chain —
and stops at the first failure. Backups are `make backup` + `make drill`; see
[`docs/DEPLOY.md`](docs/DEPLOY.md) §Backups.

Then create the app on that deployment and write the Xcode config:

```bash
leftspin init --api https://<your-url> --admin-key <ADMIN_KEY> \
  --name "MyApp" --slug myapp --xcconfig ./Leftspin.xcconfig
```

Full guide, including the production boot guard and backups: [`docs/DEPLOY.md`](docs/DEPLOY.md).

## Agents with your own tools

`workflow: "agent"` runs a bounded, journaled model ↔ tool loop: declare tools in the
app context with an `http` endpoint (HMAC-signed, SSRF-checked, idempotency keyed) or
`executor: client` (the run parks and the app submits the result), with `idempotent` /
`reconcilable` / `unreconcilable` side-effect modes and optional human approvals.

```bash
curl -sX POST $API/v1/runs -H "authorization: Bearer $JWT" -H 'content-type: application/json' \
  -d '{"workflow":"agent","input":{"message":"book me a flight to Lisbon"}}'
```

Events stream `tool.call` / `tool.completed` / `tool.failed`; `GET /v1/runs/:id` shows
the tool journal. OpenAI-compatible `/v1/chat/completions` stays raw pass-through.
Details: [`docs/AGENT_TOOL_CALLS.md`](docs/AGENT_TOOL_CALLS.md).

## Scheduling, webhooks, replay, cache

```bash
# start later (the run exists now, the worker skips it until it is due)
curl -X POST $API/v1/runs -H "Authorization: Bearer $TOKEN" -d '{"workflow":"chat","input":{"message":"summarise"},"schedule_at":"2026-11-09T07:00:00Z"}'

# recurring: cron or a fixed interval, per user
curl -X POST $API/v1/schedules -H "Authorization: Bearer $TOKEN" -d '{"workflow":"subscription_audit","cron":"0 7 * * *"}'

# a webhook when a run finishes (per app, HMAC-signed over the raw body)
harness apps config --app <id> --secret-key sk_… --json '{"webhooks":{"run_completed":{"url":"https://acme.dev/hook","secret":"whsec_…"}}}'
```

Every run records the `config_version` and a `config_snapshot` it ran under, so a config edit never
rewrites history. Identical prompts are served from the exact cache (`cache.hit` in the journal, zero
cost) — per user by default, `{"cache":{"scope":"app"}}` to share within an app.

## API

Client routes take `Authorization: Bearer <user JWT>`; admin routes take `x-secret-key: sk_…`
(or `x-admin-key` for bootstrap).

| Method + path | Purpose |
|---|---|
| `POST /v1/session` | publishable key + external user id → short-lived JWT |
| `POST /v1/runs` | start `chat`, `agent`, `studio_job`, `subscription_audit` or `model_call` (idempotency key optional) |
| `GET /v1/runs` · `GET /v1/runs/{id}` | list / run + steps + approvals + artifacts + side effects |
| `GET /v1/runs/{id}/events` | SSE: `?after=<seq>`, honours `Last-Event-ID` |
| `POST /v1/runs/{id}/approve` · `/cancel` | human-in-the-loop decision; cancel is final |
| `GET /v1/artifacts/{id}` | HMAC-signed URL, usable directly in `<Image>` |
| `GET/POST /v1/memory` · `DELETE /v1/memory/{key}` | per-user memory |
| `GET /v1/ledger` | audit entries; `?verify=1` recomputes the hash chain |
| `GET /v1/usage` | spend, protected users, limits |
| `POST /v1/events` | client conversion event (deduplicated server-side) |
| `GET /v1/notifications` · `POST /v1/devices` | inbox + push token registration |
| `GET/POST /v1/admin/apps` · `GET/PATCH /v1/admin/apps/{id}` | list apps, create, patch config |
| `POST /v1/admin/apps/{id}/rotate-keys` | new keys **and** revoke live session tokens |
| `GET /v1/admin/apps/{id}/overview` · `/runs` · `/ledger` · `/signals` | ops views: spend, all users' runs, audit + chain verify, outbox |

---

## API clients (reference implementation)

The app-side client ships inside the SDK as `leftspin-sdk/client` (`npm i leftspin-sdk`; fetch-only,
no Node builtins). `packages/client-ts` below is the reference implementation of the same HTTP
surface — **not published**; read it for the wire shape, or use the SDK's `/client` entry in an app.

```ts
import { LeftspinClient } from "leftspin-client";
import { fetch as expoFetch } from "expo/fetch"; // streaming in React Native

const api = new LeftspinClient({ baseUrl: "http://localhost:8080", appKey: PUBLISHABLE_KEY, fetchImpl: expoFetch });
const session = await api.session("user-42", { meta: { source: "tiktok" } });

// streaming chat — yields { seq, type, data } until stream.end
for await (const ev of session.chat("what should I post this week?")) {
  if (ev.type === "token") append(ev.data.delta);
  if (ev.type === "route.selected") setModel(ev.data.model);
}
```

A long job with an approval gate:

```ts
const { runId } = await session.createRun("studio_job", { prompt: "coffee poster, warm light" });

for await (const ev of session.streamRun(runId)) {
  if (ev.type === "run.progress") setProgress(ev.data.percent);
  if (ev.type === "artifact.created") addImage(ev.data.url);
  if (ev.type === "run.needs_input") showApproval(ev.data.approval_id);
}

await session.approve(runId, approvalId, "approve");      // publish happens only after this
const { run, sideEffects } = await session.getRun(runId);  // sideEffects.length === 1
```

Full surface: `session`, `createRun`, `streamRun`, `getRun`, `listRuns`, `approve`, `cancel`, `memory`,
`remember`, `forget`, `ledger`, `usage`, `emitEvent`, `notifications`, `registerDevice`.

**Swift (native iOS/macOS)** — `packages/client-swift` is a zero-dependency SwiftPM package with the same
surface (`signIn`, `createRun`, `streamRun` with resumable SSE, `approve`, `memory`, `usage`, `ledger`).
Tested with `swift test` (6 unit) and against a live sandbox (`--filter LiveTests`, 2 integration).

```swift
let client = LeftspinClient(baseURL: url, appKey: publishableKey)
try await client.signIn(externalUserId: "device-user-1")
for try await event in try await client.chat("plan my week") {
    if let delta = event.delta { print(delta, terminator: "") }
}
```

---

## Writing a workflow

Workflows are re-entrant functions over the journal — the shape Restate/Temporal handlers take, so
porting later is an adapter rather than a rewrite.

```rust
pub async fn run(ctx: &mut RunCtx) -> Result<Value, AppError> {
    // journaled: the body runs at most once per run; replays read the recorded result
    let plan = ctx.step("plan", |io| async move {
        let out = io.llm.complete(request(model, messages, "plan", true), sink).await?;
        Ok::<_, AppError>(parse(out.text)?)
    }).await?;

    // durable timer: a row, not a blocked thread
    ctx.sleep("cooloff", 30).await?;

    // suspends the run, frees the worker, notifies the user, resumes on decision
    let decision = ctx.await_approval("approve_publish", payload, 900).await?;
    if decision["decision"] != "approved" {
        return Ok(json!({ "published": false }));
    }

    // exactly-once external effect: the idempotency key is unique per app
    ctx.step("publish", |io| async move {
        apply_side_effect(&io, "publish", &format!("publish:{}", io.run_id), json!({})).await?;
        Ok::<_, AppError>(true)
    }).await?;

    Ok(json!({ "published": true }))
}
```

`io` (a `StepIo`) gives you `llm`, `media`, `blobs`, `pool`, `tenant`, `run_id`, `attempt`, and
`emit(type, data)`. Register the workflow in `crates/harness/src/workflows/mod.rs::dispatch`.

**The one rule:** every tenant query goes through `db::begin(&pool, &tenant)`. Postgres enforces
row-level security with `FORCE` under a non-superuser role, so a query outside tenant scope silently
returns **zero rows**. That is the second isolation wall working — and the most common cause of
"why is this list empty".

---

## Repo layout

```
crates/harness/          Rust crate `harness`, binary `harness`: API + worker, engine, workflows, providers
  src/api/               HTTP surface (axum handlers)
  src/engine/            durable executor: journal, replay, leases, dispatch
  src/workflows/         chat · agent · studio_job · subscription_audit · model_call
  src/tools.rs           hosted tool schemas, idempotency key, SSRF-checked HTTP executor
  src/providers/         LLM (OpenRouter/mock) · media (fal/mock) · PNG encoder
  migrations/            schema, roles + RLS policies, dispatcher functions
packages/client-ts/            leftspin-client (TypeScript)
packages/client-swift/   LeftspinClient Swift package (iOS/macOS)
apps/demo-mobile/        Expo app (iOS + Android + web)
e2e/                     acceptance suite + container smoke test
scripts/                 dev/stop/worker helpers, signal sink, client env writer
docs/                    ARCHITECTURE · SDK_HARNESS_CONTRACT · DEPLOY · MIGRATION · NAMING
```

---

## Configuration

`.env` is read by the API and worker (`dotenvy`). Start from `.env.example`.

| Variable | Default | Notes |
|---|---|---|
| `DATABASE_URL` | `postgres://harness_app:harness_app@127.0.0.1:5432/app_harness` | app role, RLS enforced (internal name) |
| `DATABASE_ADMIN_URL` | `postgres://localhost:5432/app_harness` | migrations/seeding only (superuser) |
| `LLM_PROVIDER` | `mock` | `openrouter` to go live (needs `OPENROUTER_API_KEY`) |
| `MEDIA_PROVIDER` | `mock` | `fal` to go live (needs `FAL_KEY`) |
| `LLM_MODEL` / `LLM_CHEAP_MODEL` | Haiku / Llama 8B | cheap model serves `routing.cheap_sources` cohorts |
| `S3_ENDPOINT` / `S3_BUCKET` | MinIO / `app-harness-artifacts` | empty endpoint → filesystem blob driver |
| `S3_PUBLIC_ENDPOINT` | same as `S3_ENDPOINT` | host a model provider can reach; presigned GET urls are signed for it |
| `MEDIA_POLL_MAX_WAIT_MS` | `600000` | how long a queued media job may stay pending before the run fails |
| `SIGNAL_WEBHOOK_URL` | local sink | empty → events stay in the outbox |
| `LEASE_SECONDS` | `20` | how long a dead worker's run waits before another claims it |
| `WORKER_CONCURRENCY` | `4` | runs executed in parallel per worker process |
| `ALLOW_CHAOS` | `true` in dev | enables simulated provider failures (retry drills); keep off in prod |

Per-app behaviour (models, prompts, guardrails, quotas, cost routing) lives in the app's `config`
JSON — patch it via `PATCH /v1/admin/apps/{id}`, not in code.

### Going live on real models

```bash
# .env
LLM_PROVIDER=openrouter   OPENROUTER_API_KEY=sk-or-...
MEDIA_PROVIDER=fal        FAL_KEY=...
LLM_MODEL=anthropic/claude-3.5-haiku      # any OpenRouter slug that supports streaming
FAL_MODEL=fal-ai/flux/schnell

harness doctor --live     # one real call per provider: model, latency, tokens, cost, or the error
```

`doctor --live` runs the **same adapters the App Harness uses**, so a green probe means the key, model slug,
streaming parser, and fal queue/polling path all work. If a model rejects `response_format`, the adapter
retries once without it instead of failing the run.

---

## The durability drill (60 seconds, by hand)

```bash
make dev
# start a render in the app (Studio → Start durable render), then:
scripts/worker.sh stop          # SIGKILL the worker mid-render
scripts/worker.sh start
```

The run resumes where it stopped and parks at *Publish these renders?* — nothing was published,
because the approval gate is real. The journal shows `plan attempt=1`, `generate attempt=2`.

---

## Troubleshooting

| Symptom | Cause / fix |
|---|---|
| `Address already in use (8080)` | another stack is up: `make stop` and/or `docker compose down` |
| `make up` → cannot connect to Docker daemon | colima isn't running: `colima start` (or `brew services start colima`); on a checksum error `colima stop && colima delete -f && colima start` |
| Expo app still uses old keys | `EXPO_PUBLIC_*` is inlined at bundle time — restart Metro after `make seed` / `make keys` |
| A list/endpoint is unexpectedly empty | tenant scope missing in that query (see "the one rule"); RLS returns zero rows by design |
| No artifacts / `blob_backend: filesystem` | MinIO down → fallback driver; `mc mb local/app-harness-artifacts` |
| Runs sit in `queued` | no worker: `pgrep -f "harness worker"` then `scripts/worker.sh start` |
| Postgres missing | `brew services start postgresql@16`; `createdb app_harness` (dev.sh does this) |

---

## Known limits

Mocks are deterministic and offline; the live OpenRouter/fal paths are implemented but unexercised
until you add keys. Push is inbox + local notification (no APNs/FCM credentials in the sandbox). SSE
reads with a 55 ms poll (`pg_notify` is emitted; a listener is the v1 optimisation). Single region,
single Postgres: M0 proves correctness, not throughput. The full list of known gaps is in
[`AGENTS.md`](AGENTS.md).

---

## The old name

`agentos` was the working name of the service before it became the App Harness. It survives only where
changing it would rewrite history or another deployment's data: the SQL migration files' own headers, and
whatever a database created before the rename still calls itself. Everything a reader or an operator
touches — the crate (`crates/harness`), the binary, the database (`app_harness`), the role
(`harness_app`), the bucket (`app-harness-artifacts`) and every env var (`HARNESS_*`) — is named for the
product.

---

## Docs

| Doc | What's in it |
|---|---|
| [`docs/AGENT_TOOL_CALLS.md`](docs/AGENT_TOOL_CALLS.md) | hosted agents: tool declarations, signed webhooks, client tools, approvals, crash modes |
| [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) | engine semantics, isolation model, DDIA properties, failure modes |
| [`docs/SDK_HARNESS_CONTRACT.md`](docs/SDK_HARNESS_CONTRACT.md) | the HTTP and artifact contract between the App SDK and the service |
| [`docs/DEPLOY.md`](docs/DEPLOY.md) | one-container deploy on a VPS or a laptop, backups and the production guard |
| [`docs/OSS_BOUNDARY.md`](docs/OSS_BOUNDARY.md) | what is Apache-2.0, what is MIT, and why |
| [`docs/NAMING.md`](docs/NAMING.md) | names for the service, SDK, plans and identifiers |
| [`docs/MIGRATION.md`](docs/MIGRATION.md) | replace one existing backend endpoint without touching the UI |
| [`docs/OPENAI_COMPAT.md`](docs/OPENAI_COMPAT.md) | the OpenAI-compatible text surface |
| [`docs/IOS_CLIENT.md`](docs/IOS_CLIENT.md) | adding the Swift package to an Xcode app (ATS, base URL, key model) |
