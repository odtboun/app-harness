-- 0008_byok.sql — tenant provider keys, encrypted at rest.
--
-- `app_secrets` existed since 0001 and was dead: a name, a nonce, a ciphertext. Ten
-- partners means ten provider keys, decrypted per request, per app — so the table becomes
-- a real store with **envelope** encryption:
--
--   payload  ← AES-256-GCM with a per-secret data key (random, once)
--   data key ← AES-256-GCM with HARNESS_MASTER_KEY, stored beside it
--
-- Rewrapping a data key (master-key rotation) touches 60 bytes per secret and never
-- re-encrypts a payload, which is why `key_version` exists: it says which master key
-- wrapped this row, so a rotation can verify it finished.
--
-- Boundary, deliberately explicit: this protects *tenant* provider keys. The service's own
-- infrastructure secrets (the database URL, S3 credentials, the admin key) stay in the
-- environment and are out of scope — no KMS, no HSM, no per-user keys in v0.1.
--
-- Idempotent: the migrator replays every file on each boot.

alter table app_secrets add column if not exists wrapped_key bytea;
alter table app_secrets add column if not exists wrap_nonce bytea;
alter table app_secrets add column if not exists key_version int not null default 1;
alter table app_secrets add column if not exists updated_at timestamptz not null default now();

-- A row written before envelope encryption has no wrapped key; it cannot be opened and
-- must be replaced rather than silently returned as garbage. Making that explicit here
-- keeps the read path honest.
alter table app_secrets add column if not exists legacy boolean not null default false;
update app_secrets set legacy = true where wrapped_key is null and legacy = false;

create index if not exists app_secrets_app_idx on app_secrets (app_id, name);

-- app_secrets is app-level data (no user_id), like app_contexts: every user of the app may
-- read it — the worker resolves a key under a user-scoped transaction — but only an
-- app-scoped (secret key / admin) transaction may write.
alter table app_secrets enable row level security;
alter table app_secrets force row level security;
drop policy if exists app_secrets_scope on app_secrets;
create policy app_secrets_scope on app_secrets
  using (app_id = nullif(current_setting('app.app_id', true), '')::uuid)
  with check (app_id = nullif(current_setting('app.app_id', true), '')::uuid);

grant select, insert, update, delete on app_secrets to harness_app;
