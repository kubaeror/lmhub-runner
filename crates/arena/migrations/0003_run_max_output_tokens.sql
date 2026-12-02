-- The proxy enforces each run's completion cap; store it on the run row so a
-- worker cannot ask for more than the arena configured (plan Task 1.3).
ALTER TABLE runs
  ADD COLUMN max_output_tokens int NOT NULL DEFAULT 16384
  CHECK (max_output_tokens > 0);
