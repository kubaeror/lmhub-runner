-- Initial arena schema (plan Task 1.1).
--
-- `sqlx::migrate!` embeds this file at compile time; there is deliberately no
-- database access during the build. Timestamps are `timestamptz`; money is
-- `numeric` (never floats) so an unknown cost stays NULL rather than becoming
-- a fabricated zero.

CREATE TABLE arenas (
  id uuid PRIMARY KEY,
  name text NOT NULL,
  task_id text NOT NULL,
  task_version int NOT NULL,
  task_prompt text NOT NULL,
  prompt_sha256 text NOT NULL,
  catalog_version text,
  config jsonb NOT NULL,
  status text NOT NULL,          -- queued|running|finished|failed|cancelled
  created_at timestamptz NOT NULL,
  started_at timestamptz,
  finished_at timestamptz,
  total_cost_usd numeric,
  error text
);

CREATE TABLE runs (
  id uuid PRIMARY KEY,
  arena_id uuid NOT NULL REFERENCES arenas(id) ON DELETE CASCADE,
  export_run_id text NOT NULL UNIQUE,
  provider_id text NOT NULL,
  model_id text NOT NULL,
  reasoning text NOT NULL,
  repetition int NOT NULL,
  attempt int NOT NULL DEFAULT 1,
  status text NOT NULL,          -- queued|starting|running|finished|failed|cancelled
  agent_status text,             -- completed|error|timeout|cancelled|limit_exceeded
  build_status text,             -- not_run|success|install_failed|build_failed|timeout
  preview_status text,           -- not_run|success|failed|unavailable
  created_at timestamptz NOT NULL,
  started_at timestamptz,
  finished_at timestamptz,
  queue_ms bigint,
  agent_ms bigint,
  install_ms bigint,
  build_ms bigint,
  screenshot_ms bigint,
  tokens jsonb,
  cost_usd numeric,
  tool_stats jsonb,
  error_kind text,
  error_message text,
  container_id text,
  volume_name text,
  export_state text NOT NULL,    -- pending|uploaded|indexed|failed
  preview_available boolean NOT NULL DEFAULT false,
  retry_of uuid REFERENCES runs(id),
  UNIQUE (arena_id, provider_id, model_id, reasoning, repetition, attempt)
);

CREATE TABLE run_tokens (
  run_id uuid PRIMARY KEY REFERENCES runs(id) ON DELETE CASCADE,
  token_hash text NOT NULL,
  expires_at timestamptz NOT NULL,
  revoked_at timestamptz
);

CREATE TABLE schedules (
  id uuid PRIMARY KEY,
  name text NOT NULL,
  task_id text NOT NULL,
  config jsonb NOT NULL,
  cron text NOT NULL,
  enabled boolean NOT NULL DEFAULT true,
  next_run_at timestamptz,
  last_run_at timestamptz
);

CREATE TABLE idempotency_keys (
  key text PRIMARY KEY,
  request_hash text NOT NULL,
  arena_id uuid NOT NULL REFERENCES arenas(id) ON DELETE CASCADE,
  created_at timestamptz NOT NULL
);

-- Queue scans, schedule dispatch, idempotency retention and token expiry
-- sweeps all filter on these columns; without them every one is a table scan.
CREATE INDEX runs_status_created_at_idx ON runs (status, created_at);
CREATE INDEX schedules_next_run_at_idx ON schedules (next_run_at);
CREATE INDEX idempotency_keys_created_at_idx ON idempotency_keys (created_at);
CREATE INDEX run_tokens_expires_at_idx ON run_tokens (expires_at);
