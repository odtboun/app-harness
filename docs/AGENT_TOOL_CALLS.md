# Hosted agents and tool calling

`workflow: "agent"` runs a bounded, journaled model ↔ tool loop inside the App Harness.
Any agent is **context + declared tools + model binding**: the engine owns the loop,
durability, approvals, isolation and metering; the app owns the tool handlers and
credentials.

## Run one

```bash
curl -sX POST "$API/v1/runs" \
  -H "authorization: Bearer $JWT" -H 'content-type: application/json' \
  -d '{"workflow":"agent","input":{"message":"book me a flight to Lisbon"}}'
```

Run events (SSE `/v1/runs/:id/events`): `token`, `tool_call`, `tool.call`,
`tool.completed`, `tool.failed`, `model.invoked`, `run.needs_input`, `run.waiting`,
`run.completed`, `run.failed`. `GET /v1/runs/:id` returns `tool_calls` rows, and the
final output has `text` plus a `tool_calls` trace.

The OpenAI-compatible `/v1/chat/completions` surface remains a raw pass-through: tools
there are executed by the caller. Only `workflow: "agent"` runs the managed loop.

## Declaring tools

Tools are declared in the app context (`POST /v1/admin/apps/:id/context` or
`leftspin push`). A declaration is `tools[]`:

```yaml
# leftspin/tools/search_flights.yaml
description: Search flights by destination and date.
schema:
  type: object
  properties:
    destination: { type: string }
    date: { type: string }
  required: [destination]
  additionalProperties: false
mode: idempotent            # idempotent | reconcilable | unreconcilable
hot: true                   # inline schema (up to 8 inline tools in hosted agents)
executor: http              # http (default) | client
endpoint: https://api.example.com/tools/search_flights
secret: tool_signing_key    # app_secrets name; HMAC shared secret, never sent/journaled
timeout_ms: 10000
max_result_bytes: 65536
approval: false             # true / "always" gates behind a human approval
cost_micros: 0              # optional per-call metering price
```

- **HTTP tools** call an app-owned endpoint. HTTPS is required in production;
  loopback/private/link-local/metadata addresses are blocked (SSRF), redirects are not
  followed, and responses are size-capped.
- **Client tools** (`executor: client`, no endpoint) park the run in `waiting`, emit
  `tool.call`, and resume when the app submits the result. Default wait is 300s.
- Up to **8 inline tools** per hosted agent. A schema that uses unsupported JSON Schema
  keywords is rejected instead of silently unchecked.

## HTTP endpoint contract

The harness sends `POST endpoint` with JSON:

```json
{
  "action": "execute",
  "run_id": "…",
  "call_id": "r0c0:call_…",
  "tool": "search_flights",
  "args": { "destination": "LIS" },
  "idempotency_key": "sha256(canonicalJson({runId,step,tool,args}))",
  "user": { "id": "app-external-user-id" }
}
```

Headers:

```
Idempotency-Key: <idempotency_key>
X-Leftspin-Run-Id: <run_id>
X-Leftspin-Call-Id: <call_id>
X-Leftspin-Tool: <tool>
X-Leftspin-Action: execute | reconcile
X-Leftspin-Timestamp: <unix seconds>
X-Leftspin-Signature: sha256=<hex HMAC-SHA256(secret, "<timestamp>.<rawBody>")>
```

`secret` is resolved from the app's encrypted secret store at call time. The raw
secret is never sent, logged, journaled or shown to the model. The user's session JWT
is never forwarded.

Your endpoint returns **any JSON value** (within `max_result_bytes`); 2xx is success.
Non-2xx responses and transport failures become a model-visible tool error (`role:"tool"`
with `{"error":…}`) so the model can explain or choose another path. The run does not
fail. A request-level `tool_invalid` (bad config, blocked SSRF host, missing secret)
fails the run with a typed error.

### Idempotency modes and crash recovery

The intent row is written **before** the endpoint is called. If the worker dies
between intent and result, the next attempt consults the mode:

| Mode | What happens on recovery |
|---|---|
| `idempotent` | executes again; the endpoint can dedupe on `Idempotency-Key` |
| `reconcilable` | first calls `{ "action": "reconcile", "run_id", "call_id", "tool", "idempotency_key" }` (signed the same way); endpoint answers `{ "found": true, "result": … }` or `{ "found": false }`; adopts the result when found, executes only when not |
| `unreconcilable` | fails the run with `tool_indeterminate`; never executes it twice |

The idempotency key matches the SDK reference:
`sha256(canonicalJson({ runId, step, tool, args }))`, where `step = round * 1000 + index`.
`step` is the call's stable ordinal in the run, not the provider's call id.

### Approvals and bounds

- `approval: true` creates the existing approval row (`run.needs_input`), parks the
  run, and resumes on `POST /v1/runs/:id/approve`. A rejection does not execute the
  tool and is returned to the model as `approval_rejected`.
- `input.max_rounds` (default 6, max 20), `input.max_tool_calls` (default 16, max 100),
  or `config.agent.*`. Limits are checked before execution; exceeding them fails with
  `tool_loop_exceeded`.
- Multiple safe HTTP calls in one model round execute concurrently. Calls that need
  approval, client execution, or arg repair take the sequential path.
- `cost_micros` is recorded in `usage_records` (`kind: "tool"`, `unit: "call"`).

## Client-executed tools

When the model calls a `client` tool, the run waits and the app receives `tool.call`
with `{call_id, tool, args, executor:"client", mode}` (also in `run.waiting_on` and
`GET /v1/runs/:id` → `tool_calls`). Submit the result with the user's bearer token:

```bash
curl -sX POST "$API/v1/runs/$RUN_ID/tools/$CALL_ID/result" \
  -H "authorization: Bearer $JWT" -H 'content-type: application/json' \
  -d '{"result":{"contacts":["Ada Lovelace"]}}'
# or -d '{"error":"user denied contacts access"}'
```

The result endpoint returns `{ok:true, run_id, call_id, status}`; repeating the same
submission returns `{ok:true, duplicate:true}`. Unknown/foreign calls are `404`,
finished calls are `409`, oversized results are `400`. The worker resumes from the
journal and continues the loop.

## Cache and security invariants

- Tool **schemas** ride in the app prefix and are part of `app_prefix_hash`; tool
  **results** are appended as `role:"tool"` tail messages. A schema edit invalidates
  the cache; tool results never do.
- Secrets are references (`secret:` names an `app_secrets` row). The declaration,
  model context, journal, run view and events carry the name only, never the value.
- Every tool query runs under the tenant-scoped transaction; RLS stays enforced.
- Arguments are validated against the declared JSON Schema subset before any call;
  invalid arguments are returned to the model for repair without executing anything.
- `tool_calls` rows are tenant-scoped and cascade with the run/app erasure.

## Limits by design

- Up to 8 inline tools per agent; more catalogue entries are rejected rather than
  silently hidden.
- No arbitrary code execution or browser inside the harness itself — expose those as
  HTTP tools backed by your sandbox/service (or as a client tool). A sub-agent is just
  an HTTP tool whose endpoint starts another run.
- Client tool results are bounded by `max_result_bytes`; HTTP tool responses are
  capped and redirects are disabled.
