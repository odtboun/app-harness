# AGENTS.md — read this before changing anything

You are working in **leftspin** (repo/crate name: `agentos`): a hosted runtime for mobile apps with AI
features. It replaces the app's AI backend — model keys never reach the device, multi-step jobs survive
app-close and deploys, every user is isolated, every action is auditable.

Rust runtime + Postgres + S3-compatible storage. TypeScript SDK, Swift package, Expo demo app.

---

## Hard rules

1. **Never put a secret key (`sk_…`) in an app.** The app holds only the publishable key (`pk_…`) and
   exchanges it for a short-lived JWT. If you are about to hardcode anything starting with `sk_`, stop.
2. **Never modify the app's UI or business logic** when migrating. The change is one service call.
   Show the diff and get approval before applying it.
3. **Never hand-edit `crates/agentos/migrations/*.sql` after they have run somewhere.** Add a new
   numbered file; the migrator replays all of them.
4. **Any query touching tenant data must run inside a scoped transaction** (`db::begin(pool, &tenant)`).
   RLS silently returns zero rows outside it — this bug has shipped four times in this repo.
5. **Do not weaken the isolation walls**: the runtime connects as the non-superuser `agentos_app` role,
   and migrations/seed use `DATABASE_ADMIN_URL`. Keep it that way.
6. **Don't invent capabilities.** See "Known gaps" below before promising anything to a user.

## Run it locally

```bash
make setup          # once: database, bucket, dependencies
make dev            # Postgres + MinIO + migrations + demo apps + API :8080 + worker + signal sink
make e2e            # 39 runtime + 16 workbench + 17 stage-0 checks; must stay green
leftspin doctor     # wiring check; --live also calls each model provider once
```

Ports: API 8080 · Postgres 5432 · MinIO 9000/9001 · Metro 8081 · signal sink 8099.

## Add leftspin to an iOS app

```swift
// Xcode → File → Add Package Dependencies → Add Local… → packages/sdk-swift
import AgentOS
let client = AgentOS(baseURL: URL(string: "http://localhost:8080")!, appKey: pk)
try await client.signIn(externalUserId: yourExistingUserId)
for try await event in try await client.chat("hello") { print(event.delta ?? "") }
```

Details, including the ATS note for non-localhost URLs: `docs/IOS_CLIENT.md`.

## Create an app on a deployment

```bash
leftspin init --api https://<url> --admin-key <ADMIN_KEY> \
  --name "MyApp" --slug myapp --xcconfig ./Leftspin.xcconfig
```

Prints `pk_…` (goes in the app) and `sk_…` (stays on the operator's machine; use it for
`leftspin apps config|show|rotate` and `leftspin runs …`).

## Migrate an existing backend endpoint

Read `docs/MIGRATION.md`. The shape is: pick the primitive (streaming text / JSON fields / artifacts /
approval gate / schedules), swap the call, keep the UI. Verify with:

```bash
leftspin runs --app <id> --secret-key sk_…              # what ran
leftspin runs tail <run-id> --app <id> --secret-key sk_…
```

## Deploy

`docs/DEPLOY.md`. One image is a complete backend (`deploy/allinone`); `deploy/vps` adds Caddy and a
bootstrap script. `APP_ENV=production` refuses to boot with development secrets — that is intentional,
do not bypass it.

## Known gaps (do not claim these)

- **Tool calling / agent loops** — a run cannot call the app's own API mid-flight.
- **Image input (img2img / vision)** — `studio_job` takes a text prompt; reference photos have no path.
- **Push to a native app** — delivery is Expo Push today; native apps read the inbox.
- **Custom multi-step pipelines** — three workflows exist: `chat`, `studio_job`, `subscription_audit`.
- **Semantic caching** — only exact (hash) caching.
- **Multi-region, SLA, BYOC** — single region; BYOC is a documented boundary, not a feature.

Everything else in `docs/OFFERING.md` marked `0 ✅` in `docs/OFFERING_STAGES.md` is real and tested.
