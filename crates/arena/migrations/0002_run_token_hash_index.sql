-- The internal LLM proxy only sees the bearer token, not the run id. Looking
-- the run up by `token_hash` must not scan every token row (plan Task 1.3).
CREATE INDEX run_tokens_token_hash_idx ON run_tokens (token_hash);
