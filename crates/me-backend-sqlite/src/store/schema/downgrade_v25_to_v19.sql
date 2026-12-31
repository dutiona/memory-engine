-- Give a schema 25, 24, 23, 22, 21 or 20 store back to a release that knows schema 19, with every row kept.
-- Run it with the server stopped: sqlite3 -bail memory.db < downgrade_v25_to_v19.sql
-- Exit 0 means done, any other exit means that nothing changed. Keep -bail: without it sqlite3 goes
-- on after a failed statement and can commit half of the way back.
-- It refuses a schema it does not know: any schema_version but 19, 20, 21, 22, 23, 24 or 25, or none. A store
-- already at 19 keeps that version.
-- Schema 20 added the index, schema 25 widened it and schema 21 narrowed the trigger. The rebuild reads every fact once: it
-- makes the full-text index match, whatever happened to it at 21.
-- What schema 22 added stays: lifecycle_segments.dreamt_at, the nightly_units table, its index and
-- idx_events_outcome. Releases at 19 and 21 name their columns and ignore the rest, and dropping the
-- reports would lose the held promotions for good, since their memories stay marked.
-- What schema 23 added stays too: the prompts table, its full-text index, triggers and indexes, and
-- fact_tombstones.prompt_event_id with its index. An older release erasing a machine still empties
-- the prompts through the events' foreign key, and dropping the column would make a forgotten
-- prompt's block permanent.
-- What schema 24 added stays as well: the nightly_decisions table. An older release ignores it and
-- can neither show nor revert a decision; what was pinned or retired stays, and dropping the table
-- would let a refused proposal be held again after the next upgrade.
BEGIN IMMEDIATE;
-- The CHECK is the refusal: an unknown schema inserts a 0, which fails the script here.
CREATE TEMP TABLE way_back_guard (ok INTEGER NOT NULL CHECK (ok));
INSERT INTO way_back_guard
    SELECT count(*) = 1 FROM config WHERE key = 'schema_version' AND value IN ('19', '20', '21', '22', '23', '24', '25');
DROP TABLE way_back_guard;
DROP INDEX IF EXISTS idx_facts_home;
DROP TRIGGER IF EXISTS facts_fts_au;
CREATE TRIGGER facts_fts_au AFTER UPDATE ON facts BEGIN
    INSERT INTO facts_fts(facts_fts, rowid, content) VALUES ('delete', old.id, old.content);
    INSERT INTO facts_fts(rowid, content) VALUES (new.id, new.content);
END;
INSERT INTO facts_fts(facts_fts) VALUES ('rebuild');
UPDATE config SET value = '19' WHERE key = 'schema_version' AND value IN ('20', '21', '22', '23', '24', '25');
COMMIT;
