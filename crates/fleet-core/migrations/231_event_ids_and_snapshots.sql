-- 231: three fixes of the 2026-12-02 reviews that need the schema.
--
-- session_events (w34-1)
--   `id` was a plain rowid, so deleting the session that held the newest
--   events lowered MAX(id) and the next events took ids at or below the
--   fleet-wide cursors that read `id > cursor` (event routines'
--   `routines.event_cursor`, Control's feed and journal): those events were
--   never seen. The table is rebuilt with AUTOINCREMENT, and its sequence
--   starts above every stored cursor, so an id is never handed out twice.
--   No trigger or view names the table.
--
-- pull_requests.opener_person_id (w17-3)
--   whose session opened the PR, written when that session's row is deleted
--   (`release_pr_openers_in`). A PR whose opener is gone was visible only to
--   the hub's own reader and a one-person hub; now its opener's person
--   keeps seeing it. NULL = not known (an unclaimed opener, or a row
--   released before this migration).
--
-- search_items_ai / search_items_au (w12-6)
--   a ticket's doc is titled by its fleet key (`display_key`, migration 169;
--   what every list shows), so `FLT-12` finds it; the tracker's raw key
--   moves to the body when the two differ, and the doc follows a change of
--   either.
--
-- sessions_release_refs_bd (w13-3, w34-2): see the trigger.
--
-- The rebuild and the ALTER are not idempotent, so the entry is guarded.
--
-- The rebuild copies out and back rather than `ALTER TABLE … RENAME`: a
-- rename re-parses every trigger in the schema and fails on any that names
-- a column not there yet, which is the state of a branch-numbered database
-- whose skipped main migrations (065's `stale_working_at`, 036's
-- `lost_reason`) `repair_skipped_main_migrations` adds only after the
-- pending ones ran, while a later rebuild of `sessions_row_version_bump`
-- already names them.
CREATE TEMP TABLE session_events_231 AS
SELECT id, session_id, at, kind, detail, claude_session_id FROM session_events;
DROP TABLE session_events;
CREATE TABLE session_events (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  session_id INTEGER NOT NULL,
  at INTEGER NOT NULL,
  kind TEXT NOT NULL,
  detail TEXT,
  claude_session_id TEXT
);
INSERT INTO session_events (id, session_id, at, kind, detail, claude_session_id)
SELECT id, session_id, at, kind, detail, claude_session_id FROM temp.session_events_231;
DROP TABLE temp.session_events_231;
CREATE INDEX idx_session_events_session ON session_events(session_id, at DESC);

-- An empty table has no sequence row yet.
INSERT INTO sqlite_sequence (name, seq)
SELECT 'session_events', 0
 WHERE NOT EXISTS (SELECT 1 FROM sqlite_sequence WHERE name = 'session_events');
UPDATE sqlite_sequence
   SET seq = max(
         seq,
         (SELECT coalesce(max(event_cursor), 0) FROM routines),
         coalesce((SELECT CAST(json_extract(value, '$.cursor') AS INTEGER) FROM settings
                    WHERE key = 'control.feed_state' AND json_valid(value)), 0),
         coalesce((SELECT CAST(json_extract(value, '$.cursor') AS INTEGER) FROM settings
                    WHERE key = 'control.journal_state' AND json_valid(value)), 0))
 WHERE name = 'session_events';

ALTER TABLE pull_requests ADD COLUMN opener_person_id INTEGER;

DROP TRIGGER IF EXISTS search_items_ai;
DROP TRIGGER IF EXISTS search_items_au;
CREATE TRIGGER search_items_ai AFTER INSERT ON work_items BEGIN
  INSERT INTO search_docs (kind, ref, item_id, title, body, at)
  VALUES ('item', CAST(new.id AS TEXT), new.id,
          trim(coalesce(nullif(new.display_key, ''), new.key, '') || ' ' || coalesce(new.title, '')),
          trim(coalesce(new.notes, '') || ' ' ||
               coalesce(CASE WHEN json_valid(new.meta) THEN json_extract(new.meta, '$.description') END, '') ||
               CASE WHEN nullif(new.display_key, '') IS NOT NULL AND new.display_key != coalesce(new.key, '')
                    THEN ' ' || coalesce(new.key, '') ELSE '' END),
          new.updated_at)
  ON CONFLICT (kind, ref) DO UPDATE SET
    item_id = excluded.item_id, title = excluded.title, body = excluded.body, at = excluded.at;
END;
CREATE TRIGGER search_items_au AFTER UPDATE OF key, display_key, title, notes, meta ON work_items BEGIN
  INSERT INTO search_docs (kind, ref, item_id, title, body, at)
  VALUES ('item', CAST(new.id AS TEXT), new.id,
          trim(coalesce(nullif(new.display_key, ''), new.key, '') || ' ' || coalesce(new.title, '')),
          trim(coalesce(new.notes, '') || ' ' ||
               coalesce(CASE WHEN json_valid(new.meta) THEN json_extract(new.meta, '$.description') END, '') ||
               CASE WHEN nullif(new.display_key, '') IS NOT NULL AND new.display_key != coalesce(new.key, '')
                    THEN ' ' || coalesce(new.key, '') ELSE '' END),
          new.updated_at)
  ON CONFLICT (kind, ref) DO UPDATE SET
    item_id = excluded.item_id, title = excluded.title, body = excluded.body, at = excluded.at;
END;
-- Re-index the items that have a fleet key of their own (a no-op UPDATE
-- of `display_key` fires the trigger above).
UPDATE work_items SET display_key = display_key
 WHERE display_key IS NOT NULL AND display_key != '' AND display_key != coalesce(key, '');

-- What names a session by id without a foreign key lets go of it when the
-- row is deleted, on every delete path: session ids are reused rowids, and
-- the next session to take the id must inherit none of this (w13-3: a
-- Library row or a download followed the id to another person's session;
-- w34-2: Jev's proposals and runs did). The snapshot columns stay.
CREATE TRIGGER IF NOT EXISTS sessions_release_refs_bd BEFORE DELETE ON sessions BEGIN
  UPDATE pull_requests
     SET opener_person_id = old.owner_person_id, session_id = NULL
   WHERE session_id = old.id;
  UPDATE library_items
     SET owner_person_id = coalesce(old.owner_person_id, owner_person_id), session_id = NULL
   WHERE session_id = old.id;
  UPDATE downloads
     SET owner_person_id = coalesce(old.owner_person_id, owner_person_id), session_id = NULL
   WHERE session_id = old.id;
  UPDATE decision_runs SET subject_kind = 'session_gone'
   WHERE subject_kind = 'session' AND subject_id = CAST(old.id AS TEXT);
  UPDATE decision_runs SET subject_kind = 'session_turn_gone'
   WHERE subject_kind = 'session_turn' AND subject_id LIKE CAST(old.id AS TEXT) || ':%';
  UPDATE routine_decisions SET session_id = NULL WHERE session_id = old.id;
END;

-- The runs list resolves a `claude -p` run's session through every
-- conversation the session held (w34-5); the table's own index leads with
-- the session.
CREATE INDEX IF NOT EXISTS idx_conversations_claude ON conversations(claude_session_id);

INSERT OR IGNORE INTO schema_version (version) VALUES (231);
