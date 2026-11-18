-- Workbench: session revocation on key rotation, and an operator-facing app list.
alter table apps add column if not exists session_epoch int not null default 1;

-- app-level rollups are cheap to keep as a view instead of N+1 queries in the CLI
create or replace view app_usage as
select a.id as app_id,
       a.name,
       a.slug,
       count(distinct u.id) as users,
       (select count(*) from runs r where r.app_id = a.id) as runs,
       (select count(*) from runs r where r.app_id = a.id and r.status = 'waiting') as waiting_runs,
       (select coalesce(sum(us.cost_micros), 0)::bigint from usage_records us
          where us.app_id = a.id and us.created_at >= date_trunc('month', now())) as spend_micros_month,
       (select count(distinct us.user_id) from usage_records us
          where us.app_id = a.id and us.kind = 'protected_user'
            and us.created_at >= date_trunc('month', now())) as protected_users_month
from apps a
left join users u on u.app_id = a.id
group by a.id, a.name, a.slug;
