# OpenAI-compatible API

Point an existing OpenAI client at the App Harness by changing two values:

```bash
curl -s http://localhost:8080/v1/chat/completions \
  -H "Authorization: Bearer sk_…" \
  -H "content-type: application/json" \
  -d '{"model":"mock","messages":[{"role":"user","content":"hello"}]}'
```

```ts
import OpenAI from "openai";
const client = new OpenAI({ baseURL: "https://api.example.com/v1", apiKey: process.env.LEFTSPIN_KEY });
const stream = await client.chat.completions.create({
  model: "anthropic/claude-3.5-haiku",
  messages: [{ role: "user", content: "hello" }],
  stream: true,
});
```

The key is the app's **secret** key (`sk_…`). It is server-side only: this surface exists
for your backend, a script, or a laptop — never for a device. An app in a user's hand
holds the publishable key and talks to `/v1/session`, `/v1/runs` through the SDK.

## A request is a run

Every call here is a normal run through `model_call`: priced, isolated by row-level
security, journaled, replayable, metered into `usage_records`, and visible in the trace
endpoint (`GET /v1/admin/apps/{id}/runs`). Nothing takes a shortcut past the engine.

That is why the shim can tell you what a call cost and why a replay costs nothing: it is
the same machine the SDK drives.

Every response carries **`x-leftspin-run-id`** — a header, so a streamed and a non-streamed
call both have it before the body starts. It is how you go from "this answer cost 102 µ$" to
the run that produced it, and how a test can compare one user's usage against the runs behind it.

### Why a repeat can cost nothing

The service has an exact response cache. Send the same messages to the same model again and
the answer is served from it: no provider call, no tokens, `cost_micros: 0` on the run, and
`GET /v1/usage` stays where it was. That is correct — you are not billed for work that was not
done — but it is worth knowing before you diagnose a metering bug that is not there. If you
need every call to be a real one, give the app a `config.cache` with `enabled: false`.

## Supported subset

| Field | Behaviour |
|---|---|
| `messages` | `system`, `user`, `assistant` and `tool` roles, forwarded verbatim (text, and `image_url` parts for vision models) |
| `stream` | OpenAI SSE: a role chunk, then content deltas, then `finish_reason`, then `data: [DONE]` |
| `stream_options.include_usage` | Adds a final chunk with `choices: []` and `usage` |
| `model` | The provider model slug, used as-is |
| `max_tokens` / `max_completion_tokens` | Both accepted; the newer name wins |
| `temperature`, `top_p`, `stop` | Passed through |
| `tools`, `tool_choice` | Passed through (see below) |
| `response_format` | `{"type":"json_object"}` or `{"type":"json_schema", …}`, passed through |
| `user` | Our external user id — used for metering and isolation |

**Tools are passed through; the caller executes them.** The model proposes `tool_calls`;
the client runs them and sends the next request with `role: "tool"` messages. The App
Harness never executes a tool, never validates its arguments, and never injects a result.
That is also why this surface needs no credential handling: no secret passes through it.

## Not supported — and refused, not ignored

Any field outside the table above returns a 400 naming it:

```json
{"error":{"message":"'n' is not supported by this deployment (supported: model, messages, …)","type":"invalid_request_error","param":"n","code":"unsupported_parameter"}}
```

This is deliberate. A client that believes it set `response_format` and silently did not
is worse than a client that fails.

| Code | Status | Meaning |
|---|---|---|
| `invalid_api_key` | 401 | Missing or wrong `Authorization: Bearer sk_…` |
| `unsupported_parameter` | 400 | A field this deployment does not implement |
| `invalid_messages` | 400 | `messages` is empty or a message has no `role` |
| `insufficient_quota` | 402 | The app's monthly credits are spent |
| `run_failed` | 500 / streamed error frame | The provider call failed; see the run's `error` |

Usage in the response is OpenAI's shape plus two additions
(`prompt_tokens_details.cached_tokens`, `leftspin_cost_micros`); clients ignore what they
do not know.

## `GET /v1/models`

One body carries both shapes: OpenAI's `{object:"list", data:[…]}` and the original
`models` array. `data[].id` is exactly the string a client sends back as `model`, and
each entry also carries our `capability`, `unit` and `price_micros_per_unit`.

## What is verified

`e2e/openai-compat.mjs` runs three real clients — the `openai` SDK for JS, the Vercel AI
SDK, and the `openai` SDK for Python — against a live deployment: streaming text, a tool
call, and the tool-result round trip. It then asserts the contract around them: a bad key
is a 401 in OpenAI's shape, an unsupported field is a typed error, the run appears in the
trace endpoint, spend lands in `usage_records` for the named user, and traffic without a
`user` is recorded as `user_source: "key"` instead of being silently attributed.

`make e2e` runs it. The clients live in `e2e/clients` (`npm --prefix e2e/clients install`).
