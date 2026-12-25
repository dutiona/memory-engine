-- Give a schema 21 or 20 store back to a release that knows schema 19, with every row kept.
-- Run it with the server stopped: sqlite3 -bail memory.db < downgrade_v21_to_v19.sql
-- Exit 0 means done, any other exit means that nothing changed. Keep -bail: without it sqlite3 goes
-- on after a failed statement and can commit half of the way back.
-- Schema 20 added the index and schema 21 narrowed the trigger. The rebuild reads every fact once: it
-- makes the full-text index match, whatever happened to it at 21.
BEGIN IMMEDIATE;
DROP INDEX IF EXISTS idx_facts_home;
DROP TRIGGER IF EXISTS facts_fts_au;
CREATE TRIGGER facts_fts_au AFTER UPDATE ON facts BEGIN
    INSERT INTO facts_fts(facts_fts, rowid, content) VALUES ('delete', old.id, old.content);
    INSERT INTO facts_fts(rowid, content) VALUES (new.id, new.content);
END;
INSERT INTO facts_fts(facts_fts) VALUES ('rebuild');
UPDATE config SET value = '19' WHERE key = 'schema_version' AND value IN ('20', '21');
COMMIT;
