-- 0007_fairness.sql — per-app concurrency cap + fair ordering in the dispatcher.
--
-- Before this, `claim_run` was a single global FIFO: one app's 200-image batch
-- would sit in front of every other app's chat message. With one tenant that is
-- invisible; with two it is the first incident. This is the "per-app concurrency
-- caps + priority" item that must be true before the second tenant onboards
-- (ARCHITECTURE_STAGES.md §2).
--
-- Two rules, both in the same query:
--   1. cap   — an app never has more runs in flight than `config.limits.max_concurrent_runs`
--              (default 8). A run whose lease expired does not count: it is claimable again.
--   2. fair  — among eligible apps, the one with fewer runs already in flight is served
--              first, then oldest-due. So a chat app with 0 in flight beats a batch app
--              with 7, without starving the batch app forever.
--
-- Idempotent: the migrator replays every file on each run.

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
      left join (
        -- in flight = a live lease; an expired one is this function's own work queue
        select x.app_id, count(*)::int as n
          from runs x
         where x.status = 'running'
           and x.lease_expires_at is not null
           and x.lease_expires_at > now()
         group by x.app_id
      ) inflight on inflight.app_id = r.app_id
      left join apps a on a.id = r.app_id
     where (
             (r.status = 'queued' and (r.wake_at is null or r.wake_at <= now()))
          or (r.status = 'waiting' and r.wake_at is not null and r.wake_at <= now())
          or (r.status = 'running' and r.lease_expires_at is not null and r.lease_expires_at < now())
           )
       -- the cap: greatest(1, …) so a misconfigured 0 cannot wedge an app permanently
       and coalesce(inflight.n, 0) < greatest(
             1,
             coalesce((a.config -> 'limits' ->> 'max_concurrent_runs')::int, 8)
           )
     order by coalesce(inflight.n, 0) asc,
              coalesce(r.wake_at, r.created_at) asc
     limit 1
     for update of r skip locked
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

-- The dispatcher scans exactly this predicate; the existing index stops at
-- (status, wake_at, created_at), which is enough at our size.
create index if not exists runs_inflight_idx
  on runs (app_id) where status = 'running' and lease_expires_at is not null;
