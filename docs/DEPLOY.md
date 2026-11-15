# Deploying leftspin

Three targets, one artifact. The image in `deploy/allinone/` contains Postgres, the API, the worker
and the scheduler, so a single container is a complete backend with no external dependencies.

| Target | Cost | Use for |
|---|---|---|
| `maritime create --public` | **$1–2/mo** | a solo dev's own backend, a demo URL, a trial tier |
| any VPS + `deploy/vps/` | $4–6/mo | paying customers, a box you control |
| laptop (`docker run`) | 0 | development |

---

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

---

## 3. Your laptop

```bash
docker build -f deploy/allinone/Dockerfile -t leftspin:allinone .
docker run --rm -p 8080:8080 -v leftspin-data:/data \
  -e LLM_PROVIDER=mock -e LEFTSPIN_SEED_DEMO=1 leftspin:allinone
```

That is a complete backend with fake models on `http://localhost:8080` — the same API a deployed box
serves, so an app built against it does not change when you point it at production.

---

## 4. After it is up: connect an app

```bash
export LEFTSPIN_API=https://<your-url>
leftspin apps create --name "MyApp" --slug myapp --api $LEFTSPIN_API
# → publishable pk_...  (goes in the app)    secret sk_... (stays on your machine)
```

Give the iOS app the base URL and the publishable key, then call `signIn(externalUserId:)` and
`chat(...)`. See `docs/IOS_CLIENT.md`.

Verify the deployment before you point an app at it:

```bash
curl -s $LEFTSPIN_API/v1/health                      # {"ok":true,...}
leftspin apps list --api $LEFTSPIN_API               # control plane reachable
curl -N "$LEFTSPIN_API/v1/runs/<id>/events" -H "Authorization: Bearer <jwt>"   # SSE is not buffered
```

If the SSE call returns everything at once instead of token by token, the proxy is buffering:
streaming is broken through that host, the run is not. Use polling (`?after=`) until it is fixed.

---

## What the container does on boot

1. Generates JWT/admin/artifact secrets and both database passwords into `/data/secrets.env`.
2. `initdb` on first boot, starts Postgres, creates the database.
3. Runs `agentos migrate` as the superuser, then rotates the `agentos_app` role's password to the
   generated one — the migration's built-in development password never survives a real deploy.
4. Starts `agentos serve --with-worker`: API, durable worker, and the schedule ticker in one process.

State is `/data` (Postgres data directory + artifacts). Delete the volume and you have a clean box.

## Guard rails

With `APP_ENV=production` the binary refuses to boot when:

- `JWT_SECRET`, `ADMIN_KEY` or `ARTIFACT_SIGNING_SECRET` are the sandbox defaults or shorter than 32 chars
- `PUBLIC_BASE_URL` is not `https://`
- `APP_DB_PASSWORD` is unset (the role would keep the public development password)

The container sets `APP_ENV=production` only when `PUBLIC_BASE_URL` is provided. A laptop `docker run`
therefore starts in dev mode, and a deployed box cannot forget to configure itself.

## Backups

Postgres is inside the container, so back it up like any database:

```bash
docker exec <container> su postgres -c "pg_dump leftspin" | gzip > leftspin-$(date +%F).sql.gz
```

Do a restore drill before the first paying customer; an untested backup is a wish.
