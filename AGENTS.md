# AGENTS.md — read this before changing anything

You are working in the **Leftspin App Harness** (crate `harness`, binary `harness`): the
self-hostable service behind mobile apps with AI features and agents. It replaces the app's AI
backend — model keys never reach the device, multi-step jobs and hosted agent loops survive
app-close and deploys, every user is isolated, every action is auditable. This repo *is* the App Harness; the embedded library and its `leftspin` CLI are the
App SDK.

Rust service + Postgres + S3-compatible storage. TypeScript SDK, Swift package, Expo demo app.

---

## Hard rules

1. **Never put a secret key (`sk_…`) in an app.** The app holds only the publishable key (`pk_…`) and
   exchanges it for a short-lived JWT. If you are about to hardcode anything starting with `sk_`, stop.
2. **Never modify the app's UI or business logic** when migrating. The change is one service call.
   Show the diff and get approval before applying it.
3. **Migrations replay on every boot — there is no applied-migrations table** (`db.rs` keeps an
   explicit list). So every file must be idempotent, and a change that must reach a database which
   already ran the file belongs *in* that file (a grant, a rename), not in a new one that runs beside a
   stale copy. Put genuinely new schema in a new numbered file, and add it to the list in `db.rs` —
   forgetting that line looks like success.
4. **Any query touching tenant data must run inside a scoped transaction** (`db::begin(pool, &tenant)`).
   RLS silently returns zero rows outside it — this bug has shipped four times in this repo.
5. **Do not weaken the isolation walls**: the App Harness connects as the non-superuser `harness_app` role,
   and migrations/seed use `DATABASE_ADMIN_URL`. Keep it that way.
6. **Don't invent capabilities.** See "Known gaps" below before promising anything to a user.

## Run it locally

```bash
make setup          # once: database, bucket, dependencies
make dev            # Postgres + MinIO + migrations + demo apps + API :8080 + worker + signal sink
make e2e            # every suite, one aggregate (18 suites, 394 checks); keeps going after a failure
harness doctor      # wiring check; --live also calls each model provider once
```

Ports: API 8080 · Postgres 5432 · MinIO 9000/9001 · Metro 8081 · signal sink 8099.

## Add leftspin to an iOS app

```swift
// Xcode → File → Add Package Dependencies → Add Local… → packages/client-swift
import LeftspinClient
let client = LeftspinClient(baseURL: URL(string: "http://localhost:8080")!, appKey: pk)
try await client.signIn(externalUserId: yourExistingUserId)
for try await event in try await client.chat("hello") { print(event.delta ?? "") }
```

Details, including the ATS note for non-localhost URLs: `docs/IOS_CLIENT.md`.

The operator binary is `harness` (`harness serve|worker|migrate|seed|doctor`). The crate, the Postgres
database, the `harness_app` role and the `app-harness-artifacts` bucket keep their names on purpose — see
"Internal naming debt" in `README.md`.

## Create an app on a deployment

```bash
harness init --api https://<url> --admin-key <ADMIN_KEY> \
  --name "MyApp" --slug myapp --xcconfig ./Leftspin.xcconfig
```

Prints `pk_…` (goes in the app) and `sk_…` (stays on the operator's machine; use it for
`harness apps config|show|rotate` and `leftspin runs …`). The hosted, self-serve product
(claim, plans, onboarding) lives in a separate control plane and creates apps through the
same admin API.

## Migrate an existing backend endpoint

Read `docs/MIGRATION.md`. The shape is: pick the primitive (streaming text / JSON fields / artifacts /
approval gate / schedules / media), swap the call, keep the UI. Verify with:

```bash
leftspin runs --app <id> --secret-key sk_…              # what ran
leftspin runs tail <run-id> --app <id> --secret-key sk_…
```

## Media (image, audio, video)

Normative doc: `docs/SDK_HARNESS_CONTRACT.md` §2.6, which defers field names to
`app-sdk/docs/MEDIA.md`. The rule that makes it safe: **bytes never enter the system prompt**
(they are unique per request and would kill the prefix cache); media goes in the tail plus a
provider-native field. Attachments are just artifacts with `run_id = null`, so there is no separate
table:

```bash
# upload: base64 in, artifact id out
curl -sX POST $API/v1/attachments -H "authorization: Bearer $JWT" -H 'content-type: application/json' \
  -d "{\"data\":\"$(base64 -i receipt.jpg)\",\"mime\":\"image/jpeg\",\"modality\":\"image\",\"name\":\"receipt.jpg\"}"

# a run that uses it (chat also takes voice:true to synthesise the reply)
curl -sX POST $API/v1/runs -H "authorization: Bearer $JWT" -H 'content-type: application/json' \
  -d '{"workflow":"chat","input":{"message":"what is wrong with this receipt"},"attachments":["<id>"]}'
```

`studio_job` takes `input.kind` = `image` (default) or `video`, and `input.reference` = an attachment id
for img2img / image-to-video. Media costs land in `usage_records` with unit `image` / `second` /
`minute` / `kchar` — not tokens. Generation runs inside a journaled step, so a resumed run replays the
artifact instead of paying twice.

## Any model, any modality

`docs/SDK_HARNESS_CONTRACT.md` §2.6 and `app-sdk/docs/MODEL_BINDINGS.md`. There is no
adapter per vendor: one executor plus a table of **bindings**, so a new model is a config row.

```bash
curl -s $API/v1/models -H "authorization: Bearer $JWT"     # what this deployment can do, with prices
curl -sX POST $API/v1/models/video_understanding \
  -H "authorization: Bearer $JWT" -H 'content-type: application/json' \
  -d '{"input":"what happens in this clip?","attachments":["<artifact id>"]}'
```

Invoking is a **run** (`workflow: model_call`), not a request/response shortcut: journaled, leased,
replayable, metered — so a two-minute video job survives the app closing, and a replay does not pay
twice. Capabilities ship as `image`, `video`, `video_understanding`, `stt`, `tts`; an app overrides any
of them with `config.models` (an array of bindings), and a binding whose key is missing shows
`available: false` with a reason rather than failing other runs.

## Deploy

`docs/DEPLOY.md`. One image is a complete backend (`deploy/allinone`); `deploy/vps` adds Caddy and a
bootstrap script. `APP_ENV=production` refuses to boot with development secrets — that is intentional,
do not bypass it.

## Known gaps (do not claim these)

- **Tool catalogues > 8 in hosted agents** — `workflow: "agent"` accepts up to 8 inline
  tools; the SDK's catalogued `load_tool` path is local-only. Tiered tool loading in the
  hosted loop is future work.
- **Built-in compute/browser** — hosted agents execute app-owned HTTP tools or
  app-submitted client tool results; arbitrary code/browser sandboxes are not built in.
- **Video as a chat part** — no chat completion provider accepts video. A clip reaches a model through
  Fal's video understanding (a journaled `video.describe` step) or through caller-supplied frames; the
  user turn never carries video bytes.
- **Duplex / streaming audio** — audio in (transcribe) and out (TTS) work; a live voice call does not.
- **Push to a native app** — delivery is Expo Push today; native apps read the inbox.
- **Custom multi-step pipelines** — five workflows exist: `chat`, `agent` (hosted tool loop),
  `studio_job`, `subscription_audit`, `model_call` (the generic one-model invocation behind
  `POST /v1/models/{capability}`).
- **Semantic caching** — only exact (hash) caching.
- **Multi-region, SLA, BYOC** — single region; BYOC is a documented boundary, not a feature.

Everything listed as shipped and tested in this repository's e2e suites is real and exercised:
`make e2e` runs all 18 suites.
