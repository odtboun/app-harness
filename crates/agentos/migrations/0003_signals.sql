create or replace function claim_conversion_events(p_limit int)
returns table (
  id uuid,
  app_id uuid,
  user_id uuid,
  name text,
  dedup_key text,
  payload jsonb,
  attempts int
)
language plpgsql
security definer
set search_path = public
as $$
begin
  return query
  with claimed as (
    select e.id from conversion_events e
    where e.status = 'pending' and e.next_attempt_at <= now()
    order by e.created_at
    limit p_limit
    for update skip locked
  )
  update conversion_events e
     set status = 'delivering'
    from claimed c
   where e.id = c.id
  returning e.id, e.app_id, e.user_id, e.name, e.dedup_key, e.payload, e.attempts;
end;
$$;

revoke all on function claim_conversion_events(int) from public;
grant execute on function claim_conversion_events(int) to agentos_app;
