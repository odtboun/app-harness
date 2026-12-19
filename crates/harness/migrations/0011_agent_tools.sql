-- 0011_agent_tools.sql — hosted agent tool loop.
--
-- One row per model-requested tool call. The intent row is written *before* the
-- call leaves the process: a crash between intent and result is a row we can
-- reconcile, never a guess. `(run_id, idempotency_key)` is unique and the key
-- is derived from (run, round/index, tool, canonical args), matching
-- app-sdk/src/loop/tools.ts::idempotencyKey.
--
-- Every migration replays on boot; keep this file idempotent.

create table if not exists tool_calls (
  id               uuid primary key default gen_random_uuid(),
  app_id           uuid not null,
  user_id          uuid not null,
  run_id           uuid not null references runs(id) on delete cascade,
  round            int not null,
  idx              int not null,
  call_id          text not null,
  tool             text not null,
  args             jsonb not null default '{}'::jsonb,
  mode             text not null default 'idempotent',       -- idempotent|reconcilable|unreconcilable
  executor         text not null default 'http',             -- http|client
  idempotency_key  text not null,
  status           text not null default 'pending',          -- pending|running|waiting|completed|failed|indeterminate|expired
  result           jsonb,
  error            text,
  attempts         int not null default 0,
  approval_step    text,
  expires_at       timestamptz,
  max_result_bytes int not null default 65536,
  started_at       timestamptz,
  finished_at      timestamptz,
  created_at       timestamptz not null default now(),
  updated_at       timestamptz not null default now(),
  unique (run_id, idempotency_key),
  unique (run_id, call_id)
);
create index if not exists tool_calls_run_idx on tool_calls (run_id, round, idx);
create index if not exists tool_calls_status_idx on tool_calls (run_id, status);

alter table tool_calls enable row level security;
alter table tool_calls force row level security;
drop policy if exists tenant_scope on tool_calls;
create policy tenant_scope on tool_calls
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
  );

grant select, insert, update, delete on tool_calls to harness_app;
