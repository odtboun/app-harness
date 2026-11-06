-- Sandbox role separation: the runtime connects as a NON-superuser with RLS
-- enforced (superusers bypass RLS). Migrations/seeding use the admin URL.
do $$
begin
  if not exists (select 1 from pg_roles where rolname = 'agentos_app') then
    create role agentos_app login password 'agentos_app' nosuperuser nobypassrls;
  end if;
end $$;

grant usage on schema public to agentos_app;
grant select, insert, update, delete on all tables in schema public to agentos_app;
grant usage, select on all sequences in schema public to agentos_app;

-- Dispatcher: the only cross-tenant read/write in the system. It exists so a
-- worker can pick up the next due run without holding a tenant scope before it
-- knows which tenant that run belongs to.
create or replace function claim_run(p_worker text, p_lease_seconds int default 30)
returns table (run_id uuid, app_id uuid, user_id uuid, lease_epoch int)
language plpgsql
security definer
set search_path = public
as $$
declare
  cid uuid;
  cepoch int;
begin
  with candidate as (
    select r.id
    from runs r
    where (r.status = 'queued' and (r.wake_at is null or r.wake_at <= now()))
       or (r.status = 'waiting' and r.wake_at is not null and r.wake_at <= now())
       or (r.status = 'running' and r.lease_expires_at is not null and r.lease_expires_at < now())
    order by coalesce(r.wake_at, r.created_at)
    limit 1
    for update skip locked
  )
  update runs r
     set status = 'running',
         lease_owner = p_worker,
         lease_epoch = r.lease_epoch + 1,
         lease_expires_at = now() + make_interval(secs => p_lease_seconds),
         attempts = case when r.status = 'running' then r.attempts + 1 else r.attempts end,
         started_at = coalesce(r.started_at, now()),
         updated_at = now(),
         wake_at = null
    from candidate c
   where r.id = c.id
  returning r.id, r.lease_epoch into cid, cepoch;

  if cid is null then
    return;
  end if;
  return query select r.id, r.app_id, r.user_id, cepoch from runs r where r.id = cid;
end;
$$;

revoke all on function claim_run(text, int) from public;
grant execute on function claim_run(text, int) to agentos_app;
