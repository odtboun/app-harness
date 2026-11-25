-- App Harness MVP schema
-- Multi-tenant, per-user partitioned, journaled runtime.
create extension if not exists pgcrypto;

create table if not exists apps (
  id                  uuid primary key default gen_random_uuid(),
  name                text not null,
  slug                text not null unique,
  publishable_key     text not null unique,
  secret_key_hash     text not null,
  secret_key_prefix   text not null,
  config              jsonb not null default '{}'::jsonb,
  created_at          timestamptz not null default now()
);

create table if not exists app_secrets (
  id           uuid primary key default gen_random_uuid(),
  app_id       uuid not null references apps(id) on delete cascade,
  name         text not null,
  nonce        bytea not null,
  ciphertext   bytea not null,
  created_at   timestamptz not null default now(),
  unique (app_id, name)
);

create table if not exists users (
  id            uuid primary key default gen_random_uuid(),
  app_id        uuid not null references apps(id) on delete cascade,
  external_id   text not null,
  meta          jsonb not null default '{}'::jsonb,
  created_at    timestamptz not null default now(),
  last_seen_at  timestamptz not null default now(),
  unique (app_id, external_id)
);

create table if not exists runs (
  id               uuid primary key default gen_random_uuid(),
  app_id           uuid not null references apps(id) on delete cascade,
  user_id          uuid not null references users(id) on delete cascade,
  workflow         text not null,
  status           text not null default 'queued',   -- queued|running|waiting|completed|failed|canceled
  input            jsonb not null default '{}'::jsonb,
  output           jsonb,
  error            text,
  idempotency_key  text,
  lease_owner      text,
  lease_expires_at timestamptz,
  lease_epoch      int not null default 0,
  wake_at          timestamptz,
  waiting_on       jsonb,
  attempts         int not null default 0,
  tokens_in        int not null default 0,
  tokens_out       int not null default 0,
  cost_micros      bigint not null default 0,
  created_at       timestamptz not null default now(),
  updated_at       timestamptz not null default now(),
  started_at       timestamptz,
  finished_at      timestamptz
);
create unique index if not exists runs_idem_idx on runs (app_id, user_id, idempotency_key) where idempotency_key is not null;
create index if not exists runs_claim_idx on runs (status, wake_at, created_at);
create index if not exists runs_user_idx on runs (app_id, user_id, created_at desc);

create table if not exists run_steps (
  run_id      uuid not null references runs(id) on delete cascade,
  app_id      uuid not null,
  user_id     uuid not null,
  name        text not null,
  seq         int not null default 0,
  status      text not null default 'started', -- started|completed|failed|suspended
  attempt     int not null default 0,
  result      jsonb,
  error       text,
  started_at  timestamptz not null default now(),
  finished_at timestamptz,
  primary key (run_id, name)
);

create table if not exists run_signals (
  id         uuid primary key default gen_random_uuid(),
  run_id     uuid not null references runs(id) on delete cascade,
  app_id     uuid not null,
  user_id    uuid not null,
  name       text not null,
  payload    jsonb not null default '{}'::jsonb,
  consumed   boolean not null default false,
  created_at timestamptz not null default now()
);
create index if not exists run_signals_idx on run_signals (run_id, name) where not consumed;

create table if not exists run_events (
  id         bigint generated always as identity primary key,
  run_id     uuid not null references runs(id) on delete cascade,
  app_id     uuid not null,
  user_id    uuid not null,
  seq        int not null,
  type       text not null,
  data       jsonb not null default '{}'::jsonb,
  created_at timestamptz not null default now(),
  unique (run_id, seq)
);

create table if not exists approvals (
  id          uuid primary key default gen_random_uuid(),
  run_id      uuid not null references runs(id) on delete cascade,
  app_id      uuid not null,
  user_id     uuid not null,
  step        text not null,
  status      text not null default 'pending', -- pending|approved|rejected|expired
  payload     jsonb not null default '{}'::jsonb,
  created_at  timestamptz not null default now(),
  decided_at  timestamptz,
  decided_by  text,
  note        text
);
create index if not exists approvals_pending_idx on approvals (run_id) where status = 'pending';

create table if not exists artifacts (
  id           uuid primary key default gen_random_uuid(),
  app_id       uuid not null references apps(id) on delete cascade,
  user_id      uuid not null references users(id) on delete cascade,
  run_id       uuid references runs(id) on delete set null,
  kind         text not null,                  -- image|text|audio|video
  content_type text not null,
  size         bigint not null default 0,
  storage_key  text not null,
  meta         jsonb not null default '{}'::jsonb,
  created_at   timestamptz not null default now()
);
create index if not exists artifacts_run_idx on artifacts (run_id);

create table if not exists memories (
  id          uuid primary key default gen_random_uuid(),
  app_id      uuid not null references apps(id) on delete cascade,
  user_id     uuid not null references users(id) on delete cascade,
  key         text not null,
  value       jsonb not null,
  created_at  timestamptz not null default now(),
  updated_at  timestamptz not null default now(),
  unique (app_id, user_id, key)
);

create table if not exists ledger (
  id          bigint generated always as identity primary key,
  app_id      uuid not null,
  user_id     uuid,
  run_id      uuid,
  actor       text not null,                   -- sdk|runtime|agent|admin
  action      text not null,
  resource    text not null,
  detail      jsonb not null default '{}'::jsonb,
  prev_hash   text not null default '',
  hash        text not null default '',
  created_at  timestamptz not null default now()
);
create index if not exists ledger_app_idx on ledger (app_id, id desc);
create index if not exists ledger_run_idx on ledger (run_id, id);

create table if not exists usage_records (
  id           bigint generated always as identity primary key,
  app_id       uuid not null,
  user_id      uuid not null,
  run_id       uuid,
  kind         text not null,                  -- llm|media|run|protected_user
  quantity     double precision not null default 0,
  unit         text not null,
  cost_micros  bigint not null default 0,
  created_at   timestamptz not null default now()
);
create index if not exists usage_app_idx on usage_records (app_id, created_at desc);

create table if not exists conversion_events (
  id              uuid primary key default gen_random_uuid(),
  app_id          uuid not null,
  user_id         uuid not null,
  run_id          uuid,
  name            text not null,
  dedup_key       text not null,
  payload         jsonb not null default '{}'::jsonb,
  source          text not null default 'server',  -- server|client
  status          text not null default 'pending', -- pending|delivered|failed|dropped
  attempts        int not null default 0,
  next_attempt_at timestamptz not null default now(),
  delivered_at    timestamptz,
  created_at      timestamptz not null default now(),
  unique (app_id, dedup_key)
);
create index if not exists conversion_pending_idx on conversion_events (status, next_attempt_at);

create table if not exists notifications (
  id         uuid primary key default gen_random_uuid(),
  app_id     uuid not null,
  user_id    uuid not null,
  run_id     uuid,
  title      text not null,
  body       text not null,
  data       jsonb not null default '{}'::jsonb,
  read_at    timestamptz,
  created_at timestamptz not null default now()
);
create index if not exists notifications_user_idx on notifications (app_id, user_id, created_at desc);

create table if not exists devices (
  id         uuid primary key default gen_random_uuid(),
  app_id     uuid not null,
  user_id    uuid not null,
  platform   text not null,
  token      text not null,
  created_at timestamptz not null default now(),
  unique (app_id, token)
);

-- idempotent side effects (the demo's "cancel subscription" / "publish" external call)
create table if not exists side_effects (
  id              uuid primary key default gen_random_uuid(),
  app_id          uuid not null,
  user_id         uuid not null,
  run_id          uuid,
  kind            text not null,
  idempotency_key text not null,
  status          text not null default 'applied',
  result          jsonb not null default '{}'::jsonb,
  created_at      timestamptz not null default now(),
  unique (app_id, idempotency_key)
);

-- ─────────────────────────── append-only ledger ────────────────────────────
create or replace function ledger_immutable() returns trigger as $$
begin
  -- Append-only for everything that speaks SQL as the app... except an explicit erasure:
  -- deleting an app (or, later, honouring a user's delete request) has to be able to
  -- remove its audit trail. The escape hatch is a transaction-local GUC that only the
  -- migration/admin connection sets, and the ledger still records who asked.
  if current_setting('harness.erasure', true) = 'on' then
    return old;
  end if;
  raise exception 'ledger is append-only';
end;
$$ language plpgsql;

drop trigger if exists ledger_no_update on ledger;
create trigger ledger_no_update before update or delete on ledger
  for each row execute function ledger_immutable();

-- ─────────────────────── row level security (second wall) ──────────────────
do $$
declare t text;
begin
  foreach t in array array['runs','run_steps','run_events','run_signals','approvals',
                            'artifacts','memories','ledger','usage_records',
                            'conversion_events','notifications','devices','side_effects']
  loop
    execute format('alter table %I enable row level security', t);
    execute format('alter table %I force row level security', t);
    execute format('drop policy if exists tenant_scope on %I', t);
    execute format($p$
      create policy tenant_scope on %I
        using (
          app_id = nullif(current_setting('app.app_id', true), '')::uuid
          and (
            current_setting('app.scope', true) = 'app'
            or user_id = nullif(current_setting('app.user_id', true), '')::uuid
          )
        )
        with check (
          app_id = nullif(current_setting('app.app_id', true), '')::uuid
          and (
            current_setting('app.scope', true) = 'app'
            or user_id = nullif(current_setting('app.user_id', true), '')::uuid
          )
        )
    $p$, t);
  end loop;
end $$;
