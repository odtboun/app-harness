-- Operator lifecycle controls: disable an app without destroying its data, so a
-- cancelled/unpaid partner can be stopped immediately and re-enabled or deleted later.
-- Every migration replays on boot; this file must stay idempotent.
alter table apps add column if not exists disabled_at timestamptz;
