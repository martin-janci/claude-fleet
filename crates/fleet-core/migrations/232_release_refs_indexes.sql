-- 232: the session-delete trigger answered by indexes, routine decisions
-- about someone else's session dropped with it, two agent-table indexes,
-- and the device that minted a named token.
--
-- sessions_release_refs_bd (231) re-issued:
--   * review w26-2: every statement it runs on a session delete is now
--     answered by an index. `decision_runs.subject_id LIKE '<id>:%'` read
--     every `session_turn` row (case-insensitive LIKE on a BINARY index);
--     it is the range `runs.rs` already uses. `library_items`, `downloads`
--     and `routine_decisions` get partial indexes on `session_id`.
--   * review w01-1: a routine's decision about a session its owner did not
--     own was hidden by `sees_session` while the session lived; with the
--     id released it read as a fleet event and was shown to every reader
--     of the routine. Such decisions go with the session; the routine
--     owner's own keep their row with the id released.
DROP TRIGGER IF EXISTS sessions_release_refs_bd;
CREATE TRIGGER sessions_release_refs_bd BEFORE DELETE ON sessions BEGIN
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
   WHERE subject_kind = 'session_turn'
     AND subject_id >= CAST(old.id AS TEXT) || ':'
     AND subject_id < CAST(old.id AS TEXT) || ';';
  DELETE FROM routine_decisions
   WHERE session_id = old.id
     AND EXISTS (SELECT 1 FROM routines r
                  WHERE r.id = routine_decisions.routine_id
                    AND r.owner_person_id IS NOT old.owner_person_id);
  UPDATE routine_decisions SET session_id = NULL WHERE session_id = old.id;
END;

CREATE INDEX IF NOT EXISTS idx_library_items_session
  ON library_items(session_id) WHERE session_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_downloads_session
  ON downloads(session_id) WHERE session_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_routine_decisions_session
  ON routine_decisions(session_id) WHERE session_id IS NOT NULL;

-- Review w61-5: a budgeted rule's day cost and a job's actions were full
-- scans of tables that are never swept.
CREATE INDEX IF NOT EXISTS agent_jobs_rule ON agent_jobs(rule_id, updated_at);
CREATE INDEX IF NOT EXISTS agent_actions_job ON agent_actions(job_id);
-- Review w27-2: gc now sweeps expired agent records every pass.
CREATE INDEX IF NOT EXISTS agent_records_expires
  ON agent_records(expires_at) WHERE expires_at IS NOT NULL;

-- control_tokens
--   created_by_device  the paired device (`client_tokens.id`) that created
--                      the named token; NULL = the master token or a row
--                      older than this column. Revoking that device revokes
--                      its live tokens with it (review w06-23 / w18-7: a
--                      stolen laptop's minted token outlived its revoke).
ALTER TABLE control_tokens ADD COLUMN created_by_device INTEGER;

INSERT OR IGNORE INTO schema_version (version) VALUES (232);
