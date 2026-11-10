# Migrating an existing app backend to leftspin

You are not rewriting the app. You are replacing the one call that reaches your AI backend with one
call that reaches the runtime, and deleting the server that used to answer it.

There is nothing app-specific in the CLI or the runtime: the same four primitives serve every app.
Pick the row that matches your feature, and the migration is the same shape.

| Your feature | Primitive | Example |
|---|---|---|
| Anything that answers text, streaming | `workflow: "chat"` + `config.system_prompt` | translation, tutor, companion, summariser |
| Text that must come back as fields | `chat` + `config.json_mode: true` (returns `output.json`) | extract, classify, route, score |
| Long generation with progress and artifacts | `workflow: "studio_job"` | image sets, renders, media pipelines |
| An irreversible action behind a human tap | `studio_job`/`subscription_audit` approval gate | publish, cancel, book, charge |
| Recurring work | `POST /v1/schedules` (cron or interval) + any workflow | nightly digest, weekly audit |

The two apps below are illustrations, not special cases:

| App | Today | After |
|---|---|---|
| `translateai` | iOS → Cloud Function `/translate`, `/translate-progressive` | iOS → `client.chat(...)` (streams tokens) |
| `veramo` | iOS → Cloud Run Flask `/generate-image` (multipart + reference photos) | iOS → `client.createRun(.studioJob, …)` + approval gate |

The first maps 1:1. The second maps 1:1 for text→image; its reference photos are the one feature that
needs new work (see §5).

---

## 1. What stays yours

- **Your auth.** Supabase keeps minting the user's identity. Pass its user id as `external_user_id`
  when you open a leftspin session; that is the partition key for memory, runs, ledger and quotas.
- **Your data.** Postgres tables, files, profiles — untouched. leftspin owns runs, journal, artifacts,
  memory, usage and the audit ledger, and nothing else.
- **Your app's UI.** Screens, navigation, onboarding: no change.

## 2. What leftspin owns

Model keys (never on the device), the durable job, retries, the approval gate, artifacts, per-user
memory, metering, and the ledger. If your endpoint was doing "call a model, wait, return the result",
it disappears.

## 3. The swap, concretely

### translateai — streaming translation

Before, in Swift:

```swift
var req = URLRequest(url: URL(string: "\(backendURL)/translate-progressive")!)
req.httpMethod = "POST"
req.httpBody = try JSONEncoder().encode(["text": text, "target": target])
let (bytes, _) = try await URLSession.shared.bytes(for: req)   // hand-parsed stream
```

After:

```swift
let client = AgentOS(baseURL: leftspinURL, appKey: publishableKey)
try await client.signIn(externalUserId: supabaseUser.id.uuidString)

// the workflow reads `message`; put the target language in the text or the app's
// system_prompt — extra input fields are journaled but not sent to the model
let run = try await client.createRun(.chat, input: [
    "message": "\(text)\n\nTranslate into \(target).",
])
for try await event in client.streamRun(runId: run.runId) {
    if let delta = event.delta { append(delta) }        // same progressive UX
    if event.type == "run.needs_input" { /* not used for chat */ }
}
```

The translation instruction lives in the app's `config.system_prompt` (workbench), not in the app —
so you can change tone, glossary or formality without an App Store release:

```bash
leftspin apps config --app <id> --secret-key sk_… --json '{
  "system_prompt": "Translate into {{target_language}}. Preserve names, keep register informal, return only the translation.",
  "limits": { "runs_per_day_per_user": 500, "monthly_credits_micros": 20000000 }
}'
```

`/build-sentence` is the same shape with a different prompt. Today that means a second app (one
`config.system_prompt` each); custom workflows are how you would put both behind one app.

### veramo — image generation with an approval gate

Before:

```swift
// multipart/form-data -> /generate-image
ImageGenerationService.generate(description:styleLabel:referenceImages:)
```

After:

```swift
try await client.signIn(externalUserId: supabaseUser.id.uuidString)
let run = try await client.createRun(.studioJob, input: [
    "prompt": description,
    "style": styleLabel ?? "neutral",
])

for try await event in client.streamRun(runId: run.runId) {
    switch event.type {
    case "run.progress":      progress(event.percent ?? 0)          // "step 2/4: upscaling"
    case "artifact.created":  show(URL(string: event.data["url"]!.stringValue!)!)
    case "run.needs_input":   showPublishSheet(approvalId: event.data["approval_id"]!.stringValue!)
    default: break
    }
}
// user taps Publish
try await client.approve(run.runId, approvalId: approvalId)
```

Why this is better than the old endpoint even though the call looks similar: closing the app no longer
kills the render, the approval gate means nothing is published (or paid for) before the user says so,
and a retry cannot double-generate or double-charge.

## 4. The checklist (about an hour for the first app)

```bash
# 1. app + keys on the deployment
leftspin init --api https://<your-url> --admin-key <ADMIN_KEY> \
  --name "Veramo" --slug veramo --xcconfig ./Leftspin.xcconfig

# 2. behaviour as config, not code
leftspin apps config --app <id> --secret-key sk_… --json '{"system_prompt":"…","limits":{…}}'

# 3. in Xcode: File → Add Package Dependencies → Add Local → packages/sdk-swift
#    Info.plist: NSAllowsLocalNetworking = YES (only while pointing at localhost)

# 4. swap the service call, keep the UI
# 5. run it in the simulator, then check what happened
leftspin runs --app <id> --secret-key sk_…
leftspin runs tail <run-id> --app <id> --secret-key sk_…
```

## 5. What is not covered yet — say it before you promise it

**Reference images (veramo's img2img).** `studio_job` takes a text prompt; the reference photos the
current backend uploads to `fal` have no path yet. Options, in order of effort:

1. **Text→image only** for the first migration: same UI, lose "make it look like this photo".
2. **Image input** (~half a day): `POST /v1/uploads` (multipart → artifact + signed URL), then
   `input.images: ["https://…"]` passed to the fal adapter as `image_url`. fal already supports the
   parameter; the runtime does not send it today.
3. **Full vision** (~2 days): image understanding for chat too, moderation on upload, size caps.

Nothing else in either app is blocked: chat, streaming, durable jobs, approvals, artifacts, memory,
metering, quotas all work through the deployed container today.

## 6. Where this stops being general, and the plan

Three workflows exist today (`chat`, `studio_job`, `subscription_audit`), shaped by configuration:

| Knob (app config) | What it changes |
|---|---|
| `system_prompt` | the app's instructions — the only thing that distinguishes most chat apps |
| `json_mode` | returns `output.json` parsed, for extraction/classification apps |
| `routing.cheap_sources`, `model` | which model runs, per acquisition source or per app |
| `guardrails.blocked_terms` | refused input, with a polite canned reply |
| `limits` | runs/day, monthly spend, per-user caps |
| `cache` | exact-response caching, per user or per app |
| `webhooks` | where `run.completed` is delivered |

That covers prompt-shaped products and media pipelines. It does **not** cover, yet:

- **custom multi-step pipelines** (your own sequence of steps, not one of the three) — the engine
  already journals arbitrary steps, so this is a workflow-definition surface, not new machinery;
- **tool calling** — a run cannot call your API mid-flight;
- **image input** — §5.

If your app needs one of those, the honest answer is "not this week", not "we'll make it fit". The
robustness, isolation and billing work underneath is independent of which of these you use.

## 7. Things that will bite on the first run

- **ATS.** `http://localhost:8080` in the simulator is fine; a deployed HTTPS URL is fine; a LAN IP is
  not without an exception. Use the deployment URL and you skip the problem.
- **Quotas are real.** Default demo limits are low; `402 quota_exceeded` means config, not a bug.
- **Model slugs drift.** If a run fails with a provider error, `leftspin doctor --live` shows which
  side is wrong in ten seconds.
- **One app per app**, not one app per environment — for now, `-staging`/`-live` is two apps.
