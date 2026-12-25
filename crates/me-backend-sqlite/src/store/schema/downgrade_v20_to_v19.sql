-- Give a schema 20 store back to a release that knows schema 19, with every row kept.
-- Run it with the server stopped: sqlite3 memory.db < downgrade_v20_to_v19.sql
-- Schema 20 only adds the index below, so dropping it is the whole way back.
BEGIN IMMEDIATE;
DROP INDEX IF EXISTS idx_facts_home;
UPDATE config SET value = '19' WHERE key = 'schema_version' AND value = '20';
COMMIT;
