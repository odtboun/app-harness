# Architecture — and the correctness properties behind it

## Topology (local sandbox = prod shape)

```
 Expo app (iOS / Android)
   │  pk_test_* → JWT, HTTPS + SSE
   ▼
 API (Rust/axum, stateless)  ──────────────►  Postgres 16
   │  • session, runs, memory, ledger            runs · run_steps (journal) · run_events
   │  • SSE tail of run_events                   memories · ledger (hash chain) · usage
   │  • signed artifact URLs                     approvals · conversion_events · notifications
   │
   ├──► S3 (MinIO locally / AWS S3)   artifacts, signed URLs
   └──► Worker fleet (Rust)  ───────►  OpenRouter (LLM) · fal (media) · push · webhook sinks
              ▲
              └── claim_run() — the only cross-tenant read/write (SECURITY DEFINER)
```

Local → AWS mapping (nothing in the App Harness knows the difference):

| Local | Prod |
|---|---|
| Postgres 16 (native or container) | RDS Postgres, Multi-AZ |
| MinIO `:9000` (native path) | S3 + lifecycle rules |
| **floci** `:4566` (container path) | AWS itself: S3 today, SQS/Secrets/CloudWatch/KMS-ready |
| `claim_run()` on Postgres | SQS wakeups + the same claim function (v1) |
| `.data/` + `.env` | ECS/Fargate task env + Secrets Manager |
| signal sink on `:8099` | Meta CAPI / Google / customer webhook |

Two ways to run the same code: `make dev` (native, fastest loop) and `make up` (compose: api, worker,
postgres, floci, sink). The S3 driver is identical because it is just an endpoint + credentials.

## The durable engine

**Runs are rows, not processes.** A run is claimed with a lease, executed, and persisted at every
step boundary. The client is a viewer of a log, never the owner of the work.

### Semantics

| Primitive | Guarantee |
|---|---|
| `ctx.step(name, body)` | Body runs **at most once** per (run, name); its result is committed before the next step starts. On replay the recorded result is returned and the body is skipped. |
| `ctx.sleep(name, s)` | Timer is a row (`wake_at`), so a restart does not reset it. The worker is freed while waiting. |
| `ctx.await_approval(step, payload, timeout)` | Creates an approval row, emits `run.needs_input`, notifies, suspends. Resumes only from a decided approval; the decision is journaled. |
| `apply_side_effect(kind, key, result)` | Idempotency key is unique per app. Applied once; replays read the recorded result. |
| `ctx.emit(type, data)` | Append-only event with per-run sequence, committed immediately, replayable by offset. |
| Lease | `lease_owner` + `lease_expires_at` + **`lease_epoch`** (fencing token). Every commit is conditioned on the epoch it was claimed with, so a stalled worker cannot overwrite a newer attempt. |

### Replay model

Workflows are re-entrant functions over the journal, the way Restate/Temporal handlers are. On
resume the worker rebuilds `RunCtx` from `run_steps` and re-executes the function; completed steps
short-circuit. This is why `plan` shows `attempt: 1` after a crash while `generate` shows
`attempt: 2` — planning was journaled, generation was not yet complete.

## DDIA principles, applied deliberately

This is not decoration; each one is a specific line of code you can point at.

| Principle (Kleppmann) | Where it shows up |
|---|---|
| **Log-based message brokers** — an append-only log with per-consumer offsets beats transient queues | `run_events` is a per-run log; `seq` is the offset; the SDK resumes with `after`/`Last-Event-ID`. A reconnect is a seek, not a lost stream. |
| **At-least-once delivery + idempotent consumers = effectively-once** | Dispatch can redeliver a run (crash after side effect, before commit). `side_effects` has a unique `(app_id, idempotency_key)`; conversion events have unique `(app_id, dedup_key)`; step bodies are memoized. |
| **Fencing tokens** — a lock without a token cannot stop a paused actor | `claim_run()` increments `lease_epoch`; every write is `where lease_owner = $worker and lease_epoch = $epoch`. Late writes from a partitioned worker are rejected. |
| **Unreliable networks & clocks** — timeouts, retries, no shared clock | All timers/leases use **database time** (`now()`), never the process clock. Retries back off exponentially (`2^attempt`) and are bounded (3 attempts → `failed`, quarantined). |
| **Partitioning by tenant** — key every record by the entity whose consistency you need | Every tenant table carries `(app_id, user_id)` and is indexed/queried by it; worker claim order is per-run, not global. |
| **Defense in depth** — assumptions fail | Isolation is enforced twice: request scoping in Rust (JWT is the only source of ids) **and** Postgres RLS with `FORCE`, under a non-superuser role. A missing `WHERE` cannot leak rows. |
| **Materialized views / read models** | `run_steps` is the derived view of "what happened", `runs.status` the summary; the journal is the source of truth. |
| **Bounded queues & backpressure** | Workers claim one run at a time per slot; journal writes are per-step; quota checks bound admission; SSE readers page by 200 events. |
| **Derived data is rebuildable** | Ledger chain can be verified from scratch; usage is derivable from runs; artifacts are addressed by key, not by in-memory state. |

## Isolation, concretely

1. `POST /v1/session` is the only place `app_id` is resolved from a key. Everything else reads
   `app_id`/`user_id` from the signed JWT — never from a request body.
2. Every tenant query opens a transaction and sets `app.app_id`, `app.user_id`, `app.scope` via
   `set_config(..., true)` (transaction-local).
3. Policies compare against those GUCs with `nullif(current_setting(...), '')::uuid`, so an
   unset scope matches nothing (default deny).
4. `app.scope = 'app'` is used only by the trusted worker and app-level admin queries; it can
   still never cross `app_id`.
5. The App Harness role `harness_app` is `NOSUPERUSER NOBYPASSRLS`. Superusers bypass RLS, so this is
   load-bearing for the guarantee.
6. The ledger is append-only at the database level (trigger) and hash-chained per app.

## Streaming

- Worker writes `run_events` rows (seq, type, data) and issues `pg_notify('run_events', run_id)`.
- API streams rows `> after` as SSE with `id:` = seq, polling at 55 ms (listener upgrade is v1).
- The client dedupes on `(seq, type)`, so a reconnect cannot duplicate a token.
- Chat deltas come from a channel inside the step body: provider → mpsc → journal writer. The
  final text is committed to the step result, so the journal and the stream agree.

## Money and signals

- **Metering** happens at run completion, in the same transaction as the status flip where possible:
  one `run` row, one `llm` row (tokens), `media` rows per artifact, and a `protected_user` row that
  is inserted only if the user has none this month (that is the billable unit).
- **Quota** is checked at admission against month-to-date spend and per-user daily runs; a breach
  returns `402 quota_exceeded` and records a conversion event, so the app can render a paywall.
- **Signals** are a transactional outbox: inserts into `conversion_events` happen with the work,
  delivery is a separate loop with retries/backoff/dead-lettering. `claim_conversion_events()` is
  another SECURITY DEFINER dispatcher so delivery can see across tenants without weakening RLS.
  Payloads are Meta-CAPI shaped (`event_id`, `action_source=app`, hashed `external_id`), and only
  events the App Harness actually observed are emitted.

## Failure modes

| Failure | What happens |
|---|---|
| Worker killed mid-step | Lease expires → another worker claims with a higher epoch → completed steps replay from the journal, the in-flight step re-runs. |
| API restarts | Stateless: clients reconnect to SSE with `after`; no tokens lost. |
| Client disconnects / app closes | Run continues; notifications + inbox hold the result; the next open replays the journal. |
| Provider 429/500 | Step fails → run requeues with `2^n` backoff (max 3) → `failed` + notification; no side effect applied twice. |
| Duplicate client signal | `(app_id, dedup_key)` unique → second is a no-op and reported as `deduplicated: true`. |
| Webhook down | Outbox retries with backoff, then marks `failed` (visible in admin); never silently drops. |
