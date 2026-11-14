-- 0006_harness_contract.sql — the harness ↔ runtime contract.
--
-- See docs/HARNESS_RUNTIME_CONTRACT.md. Three things land here:
--
--   1. `app_contexts` — the app's prompt/tools/playbooks as a versioned, immutable
--      artefact, so a run can say which context produced it and a prompt edit is
--      attributable to a cost change. `spec` holds the *normalised* context (YAML
--      already parsed by the CLI at upload), so this service needs no YAML parser.
--   2. cache accounting — the prefix hash and the cached-token counts, on the run
--      and on the billing record. Without these the caching claim is unmeasurable.
--   3. nothing else. No new service, no queue, no index beyond the two below.
--
-- Idempotent DDL: the migrator replays every file on each run.

create table if not exists app_contexts (
  id          uuid primary key default gen_random_uuid(),
  app_id      uuid not null references apps(id) on delete cascade,
  version     int not null,
  config_hash text not null,
  spec        jsonb not null,
  created_at  timestamptz not null default now(),
  unique (app_id, version)
);
create index if not exists app_contexts_app_idx on app_contexts (app_id, version desc);

alter table apps add column if not exists active_context_version int not null default 1;

alter table runs add column if not exists context_version int;
alter table runs add column if not exists app_prefix_hash text;
alter table runs add column if not exists user_block_hash text;
alter table runs add column if not exists prefix_tokens_est int;
alter table runs add column if not exists cache_read_tokens bigint not null default 0;
alter table runs add column if not exists cache_write_tokens bigint not null default 0;

alter table usage_records add column if not exists cache_read_tokens bigint not null default 0;
alter table usage_records add column if not exists cache_write_tokens bigint not null default 0;

-- "which runs used prefix X" is the query a cost regression asks for.
create index if not exists runs_prefix_idx on runs (app_id, app_prefix_hash);

-- RLS: app_contexts is app-level data (no user_id), so it gets its own policy
-- rather than the generic tenant_scope one. Every user of the app may read it —
-- the worker packs prompts under a user-scoped transaction — and it is writable
-- only from an app-scoped (secret-key / admin) transaction.
alter table app_contexts enable row level security;
alter table app_contexts force row level security;
drop policy if exists app_contexts_scope on app_contexts;
create policy app_contexts_scope on app_contexts
  using (app_id = nullif(current_setting('app.app_id', true), '')::uuid)
  with check (app_id = nullif(current_setting('app.app_id', true), '')::uuid);

grant select, insert, update on app_contexts to agentos_app;
