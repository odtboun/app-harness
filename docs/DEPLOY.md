# Deploying the App Harness

Three targets, one artifact. The image in `deploy/allinone/` contains Postgres, the API, the worker
and the scheduler, so a single container is a complete backend with no external dependencies.

| Target | Cost | Use for |
|---|---|---|
| `maritime create --public` | **$1–2/mo** | a solo dev's own backend, a demo URL, a trial tier |
| any VPS + `deploy/vps/` | $4–6/mo | paying customers, a box you control |
| laptop (`docker run`) | 0 | development |

---

## 0. From your laptop: `harness deploy`

If you have a host with an SSH key and a DNS record already pointing at it, this is the whole
deploy — preflight, rsync, build, TLS, health check, and the admin key read back:

```bash
harness deploy --host root@203.0.113.9 --domain api.example.com --email you@example.com
```

It excludes `target/`, `node_modules/`, `.git/`, `.data/` and `.env`, so no secret leaves the
machine; the container generates its own on first boot. Provider keys can ride in `.env.deploy`
(gitignored) which `bootstrap.sh` copies to `.env` before the first start.

Then prove it, from anywhere:

```bash
HARNESS_API=https://api.example.com ADMIN_KEY=adm_… make smoke
```

`--dry-run` prints the exact `ssh`/`rsync` commands. The ssh hop is the one step that cannot be
exercised without a host; everything after it (compose, Caddy, TLS, the container) is the same
stack as §3.

## 1. maritime.sh (fastest, $1/mo)

A maritime "agent box" is a persistent Linux box that sleeps when idle and wakes on the next request.
It builds any repo with a `Dockerfile` and gives it a public HTTPS URL with no login.

```bash
npm i -g maritime-cli && maritime login

maritime create my-app \
  --repo https://github.com/<you>/<repo> \
  --dockerfile deploy/allinone/Dockerfile \
  --public --port 8080 --memory 4096
```

`--memory 4096` ($2/mo) rather than 2048: Postgres plus the API plus one worker is comfortable there,
and it is still cheaper than any VPS.

Then, once you know the URL it printed:

```bash
maritime env set my-app \
  PUBLIC_BASE_URL=https://<name>-8080.on.boat.dev \
  LLM_PROVIDER=openrouter OPENROUTER_API_KEY=sk-or-... \
  MEDIA_PROVIDER=fal FAL_KEY=... \
  # per-capability model ids (empty = that capability is unavailable, not silently mocked)
  FAL_VIDEO_UNDERSTANDING_MODEL=fal-ai/video-understanding FAL_VIDEO_MODEL=fal-ai/kling-video/... \
  --reload
```

`PUBLIC_BASE_URL` must be the public URL: it is what `stream_url` and signed artifact URLs are
minted from. Without it the container starts in dev mode (secrets unguarded, localhost URLs).

Set `LEFTSPIN_SEED_DEMO=1` to get the two demo apps and their keys in the logs on first boot.

**Two things to know before you rely on it:**

- **The box sleeps.** An idle box wakes on the next request in ~1s; the first request after a nap is
  slower, not failed. A background run that was mid-flight keeps its lease and resumes when the box
  wakes. Fine for a test backend, wrong for someone's production traffic at 3am.
- **SSE through their proxy is unverified.** Their docs describe waking on a public web URL but not
  streaming semantics. If token streaming is buffered, the run still completes and the client can
  recover: `GET /v1/runs/{id}/events?after=<last_seq>` replays from the journal. Verify with the
  check in §4 before you demo streaming.

---

## 2. A plain VPS (what a paying customer should get)

```bash
scp -r deploy/vps root@your-host:/opt/leftspin
ssh root@your-host 'cd /opt/leftspin && ./bootstrap.sh api.example.com'
```

`bootstrap.sh` installs Docker, generates `.env` with fresh secrets, starts Postgres + API + worker
+ Caddy (automatic TLS on your domain), runs migrations, and prints the admin key.

Point an A record at the host before running: Caddy needs the domain to resolve.

### The single-box runbook (the shape to run for a few partners)

One 2 vCPU / 4 GB box carries ~100–200 concurrent SSE streams, the worker, and Postgres. The layout
that survives contact with a first incident:

1. **DNS behind Cloudflare, proxy on.** Caddy still terminates TLS with a real certificate (Cloudflare
   in *Full (strict)*), so the origin is verified and the client sees a CDN address. Two settings matter:
   keep **SSE un-buffered** (Cloudflare does not buffer `text/event-stream`, but a Page Rule that caches
   `/v1/*` would break it — do not add one), and set the origin's `real_ip_header CF-Connecting-IP` so the
   rate limiter buckets by client rather than by Cloudflare edge.
2. **Blobs in R2, not on the box.** `S3_ENDPOINT=https://<account>.r2.cloudflarestorage.com`,
   `S3_BUCKET=app-harness-artifacts`, `S3_REGION=auto`. R2 has no egress fee, which is the difference
   between a $5 box and a $40 bill when a partner serves images. Artifacts still go through presigned
   URLs, so nothing is public.
3. **Backups off the box**, to R2 as well (`BACKUP_S3_URL=s3://leftspin-backups/db`) and a nightly timer
   — see §Backups.
4. **The database stays on the box** until it hurts: one Postgres, one volume, `EXIT` on disk pressure.
   The failure that ends this arrangement is not query load, it is disk (artifacts in R2 fix that) or a
   single box dying — which is why the backup drill is not optional.
5. **`harness doctor` after every deploy.** It fails loudly on an RLS-bypassing role, a table that only
   ENABLEs RLS, an unreachable bucket, a master key that cannot read its own secrets, or a missing
   migration.

---

## 3. Your laptop

```bash
docker build -f deploy/allinone/Dockerfile -t app-harness:allinone .
docker run --rm -p 8080:8080 -v leftspin-data:/data \
  -e LLM_PROVIDER=mock -e LEFTSPIN_SEED_DEMO=1 app-harness:allinone
```

That is a complete backend with fake models on `http://localhost:8080` — the same API a deployed box
serves, so an app built against it does not change when you point it at production.

---

## 4. After it is up: connect an app

```bash
export LEFTSPIN_API=https://<your-url>
harness apps create --name "MyApp" --slug myapp --api $LEFTSPIN_API
# → publishable pk_...  (goes in the app)    secret sk_... (stays on your machine)
```

Give the iOS app the base URL and the publishable key, then call `signIn(externalUserId:)` and
`chat(...)`. See `docs/IOS_CLIENT.md`.

Verify the deployment before you point an app at it:

```bash
curl -s $LEFTSPIN_API/v1/health                      # {"ok":true,...}
harness apps list --api $LEFTSPIN_API                # control plane reachable
curl -N "$LEFTSPIN_API/v1/runs/<id>/events" -H "Authorization: Bearer <jwt>"   # SSE is not buffered
```

If the SSE call returns everything at once instead of token by token, the proxy is buffering:
streaming is broken through that host, the run is not. Use polling (`?after=`) until it is fixed.

---

## What the container does on boot

1. Generates JWT/admin/artifact secrets and both database passwords into `/data/secrets.env`.
2. `initdb` on first boot, starts Postgres, creates the database.
3. Runs `harness migrate` as the superuser, then rotates the `harness_app` role's password to the
   generated one — the migration's built-in development password never survives a real deploy.
4. Starts `harness serve --with-worker`: API, durable worker, and the schedule ticker in one process.

State is `/data` (Postgres data directory + artifacts). Delete the volume and you have a clean box.

## Guard rails

With `APP_ENV=production` the binary refuses to boot when:

- `JWT_SECRET`, `ADMIN_KEY` or `ARTIFACT_SIGNING_SECRET` are the sandbox defaults or shorter than 32 chars
- `PUBLIC_BASE_URL` is not `https://`
- `APP_DB_PASSWORD` is unset (the role would keep the public development password)

The container sets `APP_ENV=production` only when `PUBLIC_BASE_URL` is provided. A laptop `docker run`
therefore starts in dev mode, and a deployed box cannot forget to configure itself.

## Rotating secrets

The container generates its secrets on first boot and keeps them in `/data/secrets.env`.
To rotate without an ssh session into a shell:

```bash
docker compose -f compose.prod.yaml exec -T leftspin harness secrets rotate --file /data/secrets.env
docker compose -f compose.prod.yaml restart leftspin
```

`--keep-admin` leaves `ADMIN_KEY` alone (rotating the key you are using mid-incident is a
lockout); `--rotate-db` also changes the `harness_app` password with `ALTER ROLE` and rewrites
`DATABASE_URL`, which needs `DATABASE_ADMIN_URL` inside the container. The file is replaced
atomically at mode 0600 and keys the tool does not own are preserved.

What rotation does, verified on a running stack: every session token minted with the old
`JWT_SECRET` is rejected (`401`) after the restart, and a fresh `/v1/session` works. Artifact
URLs signed with the old secret stop working at the same moment.

## Tenant provider keys (BYOK)

A partner can bring their own provider key. It lives in `app_secrets`, encrypted at rest with
`HARNESS_MASTER_KEY`, and is decrypted per request for the tenant that is running — never in the
environment, never in a journal, never in a log.

```bash
openssl rand -base64 32                      # HARNESS_MASTER_KEY, once per deployment
curl -X PUT $API/v1/admin/apps/$APP/secrets/llm_api_key \
  -H "x-secret-key: $SK" -H 'content-type: application/json' -d '{"value":"sk-or-v1-…"}'
curl $API/v1/admin/apps/$APP/secrets -H "x-secret-key: $SK"          # names + versions, never values
curl -X POST $API/v1/admin/apps/$APP/secrets/llm_api_key/verify -H "x-secret-key: $SK"
```

**How it is stored.** Each secret gets its own random data key; the payload is AES-256-GCM under that
data key, and the data key is AES-256-GCM under the master key (`nonce`, `ciphertext`, `wrapped_key`,
`wrap_nonce`, `key_version`). Rewrapping a data key touches ~60 bytes and never re-encrypts the payload,
which is why rotation is a one-pass operation rather than a rewrite.

**Rotation.**

```bash
# .env: keep the old key for reads, add the new one, bump the version
HARNESS_MASTER_KEY_PREVIOUS=<old>
HARNESS_MASTER_KEY=<new>
HARNESS_MASTER_KEY_VERSION=2

harness secrets rewrap --version 2      # payloads untouched, data keys moved
# restart, confirm `harness doctor` says every secret is readable, then delete the PREVIOUS line
```

A row that cannot be unwrapped is reported and left alone — a rotation that half-fails must not destroy
the secrets it could not read, and the command exits non-zero. `harness doctor` fails loudly when a
secret exists with a `key_version` this deployment cannot unwrap.

**Boundary.** This protects *tenant* provider keys. The deployment's own infrastructure secrets (database
URL, S3 credentials, admin key) stay in the environment and are out of scope: no KMS, no HSM, no per-user
keys in v0.1.

## Backups

Postgres is inside the container, so a backup is a dump plus somewhere to put it. Two scripts do the work;
both run on the host, both are safe to run by hand, and the nightly job is a timer around them:

```bash
scripts/backup.sh          # dump, then offload if a target is configured
scripts/restore-drill.sh   # restore the newest dump into a scratch DB, print row counts
```

Both run from the repo checkout on the host. On the VPS path (`/opt/leftspin`) that is
`/opt/leftspin/scripts/backup.sh` if the checkout was copied whole; adjust the paths below to wherever it
actually lives.

**`backup.sh`** runs `pg_dump -Fc` (custom format: already compressed, restorable per table) into
`$BACKUP_DIR/leftspin-<UTC timestamp>.dump` — a directory outside the container's `/data` volume, because a
dump stored on the volume it is meant to survive protects nothing. It then proves the archive is readable
(`pg_restore -l`, at least 10 entries) and refuses to report success otherwise.

It reads `DATABASE_ADMIN_URL` (falling back to `DATABASE_URL`) and `BACKUP_DIR` (default `.data/backups`),
and keeps the newest `BACKUP_KEEP` dumps (default 14). The host needs `postgresql-client` at least as new as
the server: the script detects the mismatch, prefers a version-matched Homebrew binary when one exists
(`/opt/homebrew/opt/postgresql@16/bin/pg_dump`), and otherwise exits with the exact package to install.
Inside the container the same dump is available without a host client:

```bash
docker compose -f compose.prod.yaml exec -T leftspin sh -c \
  'su postgres -c "pg_dump -Fc -d leftspin"' > leftspin-$(date -u +%Y%m%dT%H%M%SZ).dump
```

If `BACKUP_S3_URL` is set (`s3://bucket/prefix`), the dump is uploaded with `aws s3 cp` using the host's own
credential chain, then verified by size and, for single-part uploads, by ETag/MD5; `BACKUP_CLEANUP=1`
deletes the local copy only after that verification. With no target configured the backup is one disk
failure away from not existing — configure it before the first customer.

**Nightly timer.** systemd, on the box that runs the deployment:

```ini
# /etc/systemd/system/leftspin-backup.service
# (paths are examples; use the checkout's real location)
[Unit]
Description=leftspin database backup
After=docker.service

[Service]
Type=oneshot
ExecStart=/opt/leftspin/scripts/backup.sh
```

```ini
# /etc/systemd/system/leftspin-backup.timer
[Unit]
Description=nightly leftspin backup

[Timer]
OnCalendar=*-*-* 03:15:00
Persistent=true

[Install]
WantedBy=timers.target
```

```bash
systemctl enable --now leftspin-backup.timer
systemctl list-timers leftspin-backup.timer     # next run, last run, last result
```

`Persistent=true` matters: a box that was asleep or rebooting at 03:15 runs the backup when it comes back
rather than skipping the night. cron works the same way if the host already uses it —
`15 3 * * * /opt/leftspin/scripts/backup.sh` — but the timer is preferred because the result lands in
`systemctl` instead of a mail spool nobody reads.

**`restore-drill.sh`** takes the newest dump, restores it into a scratch database
(`<db>_drill_<pid>`, dropped on exit), asserts that `runs`, `ledger` and `usage_records` exist, prints the
`ledger` row count and the newest chain hash (an empty hash means the audit trail did not survive). It is the
only thing that proves the dump is restorable: `pg_dump` succeeding means the file was written, not that it
can be loaded, and a schema migration that lands between dump and restore is exactly the case a drill
catches.

**An untested backup is a wish.** Run `restore-drill.sh` before the first paying customer, and after any
migration that changes a table the drill counts. If it prints zeros, the deployment has no backups,
whatever the directory listing says. This is the same rule as PITR in
[`ARCHITECTURE_STAGES.md`](ARCHITECTURE_STAGES.md) §2: durability is not replication, and a backup is not
a backup until it has been restored.

### Drill log

| Date | Dump | Contents | Drill |
|---|---|---|---|
| 2026-11-25 | 21.6 MB, 149 archive entries | 19 tables | **PASS** — restored `runs`, `ledger`, `usage_records`; 8,775 ledger rows; chain head `54b3dd60…`; scratch DB dropped |
| 2026-11-18 | 8.9 MB, 146 entries | 19 tables | **PASS** — 6,930 ledger rows, chain head present |

Both runs were `scripts/backup.sh` → `scripts/restore-drill.sh` against Postgres 16.14, with no manual
steps between them. A new row belongs here after any change to the dump format, the volume layout, or the
Postgres image — the table is the evidence, not the scripts' existence.
