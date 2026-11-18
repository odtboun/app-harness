-- ───────────────────────── stage 0 additions ────────────────────────────────
-- 1. config versioning: every run records which config produced it
-- 2. scheduled + recurring runs
-- 3. exact response cache (per-user by default, app-wide opt-in)
-- 4. run replay lineage

alter table apps add column if not exists config_version int not null default 1;
alter table runs add column if not exists config_version int;
alter table runs add column if not exists config_snapshot jsonb;
alter table runs add column if not exists replayed_from uuid;

-- ─────────────────────────── scheduled runs ─────────────────────────────────
create table if not exists schedules (
  id            uuid primary key default gen_random_uuid(),
  app_id        uuid not null,
  user_id       uuid not null,
  workflow      text not null,
  input         jsonb not null default '{}'::jsonb,
  cron          text,                       -- 5-field cron; null when every_seconds is set
  every_seconds int,
  next_at       timestamptz not null,
  claimed_at    timestamptz,
  last_run_id   uuid,
  runs_created  int not null default 0,
  status        text not null default 'active',   -- active | paused
  created_at    timestamptz not null default now(),
  constraint schedules_has_trigger check (cron is not null or every_seconds is not null)
);
create index if not exists schedules_due_idx on schedules (status, next_at);

-- ────────────────────────── exact response cache ────────────────────────────
-- scope='user' (default): only the same user can hit the entry, so the
-- per-user isolation claim stays literally true. scope='app' is opt-in for
-- static prompts and is the only case where two users share a cached answer.
create table if not exists response_cache (
  id          bigint generated always as identity primary key,
  app_id      uuid not null,
  scope       text not null default 'user',
  owner       uuid,
  cache_key   text not null,
  model       text not null,
  output      jsonb not null,
  hits        int not null default 0,
  created_at  timestamptz not null default now(),
  last_hit_at timestamptz
);
create unique index if not exists response_cache_key_idx
  on response_cache (app_id, scope, coalesce(owner, '00000000-0000-0000-0000-000000000000'::uuid), cache_key);

-- ──────────────────────────── dispatcher for due schedules ──────────────────
-- security definer, like claim_run: the scheduler process must see every tenant's
-- due rows, but the app role itself stays RLS-scoped. A 60s lease makes a crashed
-- scheduler harmless: the row becomes claimable again and the caller's compare-and-
-- swap on `next_at` prevents a double fire.
create or replace function claim_due_schedules(p_limit int)
returns table (
  id uuid, app_id uuid, user_id uuid, workflow text, input jsonb,
  cron text, every_seconds int, next_at timestamptz
)
language plpgsql
security definer
set search_path = public
as $$
begin
  return query
  with due as (
    select s.id from schedules s
     where s.status = 'active'
       and s.next_at <= now()
       and (s.claimed_at is null or s.claimed_at < now() - interval '60 seconds')
     order by s.next_at
     for update skip locked
     limit p_limit
  )
  update schedules s set claimed_at = now()
    from due
   where s.id = due.id
  returning s.id, s.app_id, s.user_id, s.workflow, s.input,
            s.cron, s.every_seconds, s.next_at;
end $$;

revoke all on function claim_due_schedules(int) from public;
grant execute on function claim_due_schedules(int) to harness_app;

-- ─────────────────────────────── grants + RLS ───────────────────────────────
grant select, insert, update, delete on schedules to harness_app;
grant select, insert, update, delete on response_cache to harness_app;
grant usage, select on sequence response_cache_id_seq to harness_app;

alter table schedules enable row level security;
alter table schedules force row level security;
drop policy if exists tenant_scope on schedules;
create policy tenant_scope on schedules
  using (app_id = nullif(current_setting('app.app_id', true), '')::uuid
         and (current_setting('app.scope', true) = 'app'
              or user_id = nullif(current_setting('app.user_id', true), '')::uuid))
  with check (app_id = nullif(current_setting('app.app_id', true), '')::uuid
         and (current_setting('app.scope', true) = 'app'
              or user_id = nullif(current_setting('app.user_id', true), '')::uuid));

alter table response_cache enable row level security;
alter table response_cache force row level security;
drop policy if exists tenant_scope on response_cache;
create policy tenant_scope on response_cache
  using (app_id = nullif(current_setting('app.app_id', true), '')::uuid
         and (current_setting('app.scope', true) = 'app'
              or scope = 'app'
              or owner = nullif(current_setting('app.user_id', true), '')::uuid))
  with check (app_id = nullif(current_setting('app.app_id', true), '')::uuid
         and (current_setting('app.scope', true) = 'app'
              or scope = 'app'
              or owner = nullif(current_setting('app.user_id', true), '')::uuid));
