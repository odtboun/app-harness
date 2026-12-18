-- 0009_cloud_quotas.sql — indexes for the hosted-plan ceilings.
--
-- `runs_per_month` counts runs by (app_id, created_at) and `storage_bytes` sums
-- `artifacts.size` by app_id. Without these the monthly-runs check and the storage check
-- scan every run/artifact row of the app on each request. Additive and idempotent: the
-- migrator replays every file on each boot.

create index if not exists runs_app_created_idx on runs (app_id, created_at desc);
create index if not exists artifacts_app_idx on artifacts (app_id);
