-- Local development database/role for docker-compose.dev.yml.
--
-- The official postgres image runs this file only on a fresh data directory.
-- It is written to be re-runnable anyway; the grants also repair a database
-- that POSTGRES_DB already created as the postgres superuser (PG 15+ no longer
-- gives ordinary roles CREATE on the public schema).
--
-- Credentials here are deliberately local-only. Never reuse them outside a
-- developer machine.

DO $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'arena') THEN
        CREATE ROLE arena LOGIN PASSWORD 'arena';
    END IF;
END
$$;

SELECT 'CREATE DATABASE lmhub_arena OWNER arena'
WHERE NOT EXISTS (SELECT 1 FROM pg_database WHERE datname = 'lmhub_arena')\gexec

GRANT ALL PRIVILEGES ON DATABASE lmhub_arena TO arena;

\connect lmhub_arena

-- The arena backend runs its migrations as the arena role. Making arena the
-- schema owner keeps CREATE TABLE/INDEX working on PostgreSQL 15+ without
-- granting superuser or bypassing the migration path.
ALTER SCHEMA public OWNER TO arena;
GRANT ALL ON SCHEMA public TO arena;
