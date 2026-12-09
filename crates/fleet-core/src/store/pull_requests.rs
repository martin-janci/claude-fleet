//! Pull requests (`pull_requests`, redesign step 6.4): every PR a session's
//! branch has had, upserted by reconcile from the `gh pr view` probe it
//! already runs (`service::outcome`), and kept once the session is gone.
//! Read by `prs { action: list }` (`service::prs`).

use super::Store;
use crate::service::outcome::PrEvidence;
use rusqlite::{params, OptionalExtension, Result};
use serde::{Deserialize, Serialize};

/// One pull request, as Work › Pull requests lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestRow {
    pub id: i64,
    pub url: String,
    /// `owner/name`, from the URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_ref: Option<String>,
    /// OPEN | CLOSED | MERGED.
    pub state: String,
    #[serde(default)]
    pub draft: bool,
    /// passing | failing | pending; `None` without checks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ci_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_decision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merged_at: Option<i64>,
    /// The session that opened it (the first one seen on it). It may be gone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_alias: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<i64>,
    pub first_seen_at: i64,
    pub updated_at: i64,
    /// The diffstat, lines added and removed (gap plan G3.10). Not stored:
    /// `prs { list }` reads it from the opening session's latest probe of
    /// this PR (`sessions.pr_evidence`), so it is absent once that session
    /// is gone or on another PR.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub additions: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deletions: Option<u32>,
    /// The mission whose session opened it (gap plan G7.8, "from <mission>"
    /// on a PR). Not stored: `prs { list }` reads it from the opening
    /// session's origin, for a caller who may see that mission; absent once
    /// the session is gone, or for a session no mission started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mission_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mission_name: Option<String>,
}

/// Timeline kinds a change of a PR row writes (M15 step G2.4), on the
/// session that opened it, its URL as the detail: what an event routine on
/// a pull request fires on (`service::routines::EVENTS`).
pub const PR_EVENT_REVIEW: &str = "pr_review";
pub const PR_EVENT_CI_FAILED: &str = "pr_ci_failed";
pub const PR_EVENT_CI_PASSED: &str = "pr_ci_passed";
pub const PR_EVENT_MERGED: &str = "pr_merged";
/// A PR fleet sees for the first time, open.
pub const PR_EVENT_OPENED: &str = "pr_opened";

/// What one change of a PR row is, as timeline kinds: a PR first seen open,
/// a review decision
/// (approved, changes requested) it did not have, checks that turned
/// failing or passing, and a merge. A PR seen for the first time is news
/// for its review and checks only while open; one first seen merged or
/// closed is history, and fires nothing.
pub fn pr_events(before: Option<&PullRequestRow>, after: &PullRequestRow) -> Vec<&'static str> {
    let mut out = Vec::new();
    if before.is_none() && after.state != "OPEN" {
        return out;
    }
    if before.is_none() {
        out.push(PR_EVENT_OPENED);
    }
    let review = after.review_decision.as_deref();
    if matches!(review, Some("APPROVED" | "CHANGES_REQUESTED"))
        && before.and_then(|b| b.review_decision.as_deref()) != review
    {
        out.push(PR_EVENT_REVIEW);
    }
    let ci = after.ci_status.as_deref();
    if before.and_then(|b| b.ci_status.as_deref()) != ci {
        match ci {
            Some("failing") => out.push(PR_EVENT_CI_FAILED),
            Some("passing") => out.push(PR_EVENT_CI_PASSED),
            _ => {}
        }
    }
    if after.state == "MERGED" && before.is_some_and(|b| b.state != "MERGED") {
        out.push(PR_EVENT_MERGED);
    }
    out
}

/// The session a reconcile pass saw on a PR.
#[derive(Debug, Clone, Copy)]
pub struct PrSeenBy<'a> {
    pub session_id: i64,
    pub session_name: &'a str,
    pub host_alias: &'a str,
    pub project_id: Option<i64>,
}

const COLS: &str = "id, url, repo, number, title, head_ref, state, draft, ci_status, \
                    review_decision, merge_state, merged_at, session_id, session_name, \
                    host_alias, project_id, first_seen_at, updated_at";

fn row(r: &rusqlite::Row<'_>) -> Result<PullRequestRow> {
    Ok(PullRequestRow {
        id: r.get(0)?,
        url: r.get(1)?,
        repo: r.get(2)?,
        number: r.get(3)?,
        title: r.get(4)?,
        head_ref: r.get(5)?,
        state: r.get(6)?,
        draft: r.get::<_, i64>(7)? != 0,
        ci_status: r.get(8)?,
        review_decision: r.get(9)?,
        merge_state: r.get(10)?,
        merged_at: r.get(11)?,
        session_id: r.get(12)?,
        session_name: r.get(13)?,
        host_alias: r.get(14)?,
        project_id: r.get(15)?,
        first_seen_at: r.get(16)?,
        updated_at: r.get(17)?,
        additions: None,
        deletions: None,
        mission_id: None,
        mission_name: None,
    })
}

/// `https://<host>/<owner>/<name>/pull/<n>` → (`owner/name`, n). Anything
/// else answers `(None, None)`: the URL is still the row's identity.
pub fn repo_and_number(url: &str) -> (Option<String>, Option<i64>) {
    let path = url
        .strip_prefix("https://")
        .and_then(|rest| rest.split_once('/'))
        .map(|(_, p)| p)
        .unwrap_or("");
    let parts: Vec<&str> = path.trim_end_matches('/').split('/').collect();
    match parts.as_slice() {
        [owner, name, "pull", n, ..] if !owner.is_empty() && !name.is_empty() => (
            Some(format!("{owner}/{name}")),
            n.parse::<i64>().ok().filter(|n| *n > 0),
        ),
        _ => (None, None),
    }
}

impl Store {
    /// Record what one probe saw of a PR. The first session seen on it stays
    /// its opener; a field this reading lacks (an older `gh` answering only
    /// the basic fields) keeps its stored value. A PR first seen merged gets
    /// gh's `mergedAt`, else this pass's time, once. Answers whether the row
    /// changed.
    pub(crate) fn upsert_pull_request_in_tx(
        tx: &rusqlite::Connection,
        url: &str,
        ci_status: Option<&str>,
        ev: Option<&PrEvidence>,
        by: PrSeenBy<'_>,
        now: i64,
    ) -> Result<bool> {
        let (repo, number) = repo_and_number(url);
        let before = tx
            .query_row(
                &format!("SELECT {COLS} FROM pull_requests WHERE url = ?1"),
                params![url],
                row,
            )
            .optional()?;
        let state = ev.and_then(|e| e.state.as_deref());
        let merged_at = ev
            .and_then(|e| e.merged_at)
            .or_else(|| (state == Some("MERGED")).then_some(now));
        // A PR whose opener was released (`session_id` NULL) takes the next
        // session's id, name and host together (w02-6): the name and host
        // of the deleted opener over a link to another session, maybe
        // another person's, named nobody rightly. SQLite reads the row's
        // old values in every SET expression, so the order does not matter.
        tx.execute(
            "INSERT INTO pull_requests (url, repo, number, title, head_ref, state, draft, \
               ci_status, review_decision, merge_state, merged_at, session_id, session_name, \
               host_alias, project_id, first_seen_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, COALESCE(?6, 'OPEN'), ?7, ?8, ?9, ?10, ?11, ?12, ?13, \
               ?14, ?15, ?16, ?16) \
             ON CONFLICT(url) DO UPDATE SET \
               title = COALESCE(excluded.title, title), \
               head_ref = COALESCE(excluded.head_ref, head_ref), \
               state = COALESCE(?6, state), \
               draft = CASE WHEN ?17 THEN excluded.draft ELSE draft END, \
               ci_status = excluded.ci_status, \
               review_decision = CASE WHEN ?17 THEN excluded.review_decision \
                 ELSE review_decision END, \
               merge_state = CASE WHEN ?17 THEN excluded.merge_state ELSE merge_state END, \
               merged_at = CASE WHEN COALESCE(?6, state) = 'MERGED' \
                 THEN COALESCE(merged_at, excluded.merged_at) ELSE NULL END, \
               session_id = COALESCE(session_id, excluded.session_id), \
               session_name = CASE WHEN session_id IS NULL \
                 THEN COALESCE(excluded.session_name, session_name) \
                 ELSE COALESCE(session_name, excluded.session_name) END, \
               host_alias = CASE WHEN session_id IS NULL \
                 THEN COALESCE(excluded.host_alias, host_alias) \
                 ELSE COALESCE(host_alias, excluded.host_alias) END, \
               project_id = COALESCE(project_id, excluded.project_id)",
            params![
                url,
                repo,
                number,
                ev.and_then(|e| e.title.as_deref()),
                ev.and_then(|e| e.head_ref.as_deref()),
                state,
                ev.is_some_and(|e| e.draft),
                ci_status,
                ev.and_then(|e| e.review_decision.as_deref()),
                ev.and_then(|e| e.merge_state.as_deref()),
                merged_at,
                by.session_id,
                by.session_name,
                by.host_alias,
                by.project_id,
                now,
                ev.is_some(),
            ],
        )?;
        let after = tx
            .query_row(
                &format!("SELECT {COLS} FROM pull_requests WHERE url = ?1"),
                params![url],
                row,
            )
            .optional()?;
        let changed = match (&before, &after) {
            (Some(b), Some(a)) => {
                let mut a = a.clone();
                a.updated_at = b.updated_at;
                &a != b
            }
            _ => true,
        };
        if changed && before.is_some() {
            tx.execute(
                "UPDATE pull_requests SET updated_at = ?2 WHERE url = ?1",
                params![url, now],
            )?;
        }
        if let Some(after) = after.as_ref().filter(|_| changed) {
            Self::write_pr_events_in_tx(tx, before.as_ref(), after, by.session_id, now)?;
        }
        Ok(changed)
    }

    /// Let go of the opener of every PR these sessions opened, in the
    /// transaction that deletes their rows (w05-2). `session_id` has no FK
    /// and a session id is reused once its row is gone, so a PR would
    /// otherwise put its events on, and fire the routines of, whichever
    /// session takes the id next. `session_name` stays as the snapshot until
    /// the next session seen on the PR becomes its opener, name and host
    /// with it.
    pub(crate) fn release_pr_openers_in(
        tx: &rusqlite::Connection,
        session_ids: &[i64],
    ) -> Result<()> {
        let mut stmt =
            // The opener's person stays with the row (migration 231), so
            // the PR is still theirs once the session is gone (w17-3).
            tx.prepare_cached(
                "UPDATE pull_requests \
                    SET opener_person_id = (SELECT owner_person_id FROM sessions WHERE id = ?1), \
                        session_id = NULL \
                  WHERE session_id = ?1",
            )?;
        for id in session_ids {
            stmt.execute([id])?;
        }
        Ok(())
    }

    /// The person whose session opened the PR, recorded when that session's
    /// row was deleted (migration 231). `None`: not known.
    pub fn pr_opener_person(&self, pr_id: i64) -> Result<Option<i64>> {
        Ok(self
            .conn
            .query_row(
                "SELECT opener_person_id FROM pull_requests WHERE id = ?1",
                [pr_id],
                |r| r.get::<_, Option<i64>>(0),
            )
            .optional()?
            .flatten())
    }

    /// Write [`pr_events`] of one change on the timeline of the session that
    /// opened the PR, or of the session that saw it when the opener's row
    /// is gone. Quiet: no bus frame, a routine's tick reads them.
    fn write_pr_events_in_tx(
        tx: &rusqlite::Connection,
        before: Option<&PullRequestRow>,
        after: &PullRequestRow,
        seen_by: i64,
        now: i64,
    ) -> Result<()> {
        let kinds = pr_events(before, after);
        if kinds.is_empty() {
            return Ok(());
        }
        let opener = match after.session_id {
            Some(id) => tx
                .query_row("SELECT id FROM sessions WHERE id = ?1", [id], |r| {
                    r.get::<_, i64>(0)
                })
                .optional()?,
            None => None,
        };
        let session = opener.unwrap_or(seen_by);
        for kind in kinds {
            tx.execute(
                "INSERT INTO session_events (session_id, at, kind, detail) VALUES (?1, ?2, ?3, ?4)",
                params![session, now, kind, after.url],
            )?;
        }
        Ok(())
    }

    /// Open PRs whose row has not moved since `stale_before` and that no
    /// live session shows (review w06-17): reconcile refreshes a PR only
    /// while a session sits on its branch, so one whose session was killed
    /// before the merge read "Open" for good. `(url, host_alias)`, the
    /// stalest first, at most `limit`.
    pub fn orphan_open_pull_requests(
        &self,
        stale_before: i64,
        limit: u32,
    ) -> Result<Vec<(String, String)>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT url, host_alias FROM pull_requests p \
              WHERE state = 'OPEN' AND updated_at < ?1 AND host_alias IS NOT NULL \
                AND NOT EXISTS (SELECT 1 FROM sessions s \
                                 WHERE s.pr_url = p.url AND s.lost_at IS NULL) \
              ORDER BY updated_at, id LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![stale_before, limit], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect()
    }

    /// Write what a direct `gh pr view` read of an orphaned PR answered
    /// (review w06-17). Its opener, name, host and project stay as they
    /// are; its change events go on the opener's timeline while that row
    /// exists, and nowhere otherwise. Answers whether the row changed.
    pub fn refresh_pull_request(
        &self,
        url: &str,
        ci_status: Option<&str>,
        ev: &PrEvidence,
        now: i64,
    ) -> Result<bool> {
        let tx = self.conn.unchecked_transaction()?;
        let Some(before) = tx
            .query_row(
                &format!("SELECT {COLS} FROM pull_requests WHERE url = ?1"),
                params![url],
                row,
            )
            .optional()?
        else {
            return Ok(false);
        };
        let state = ev.state.as_deref();
        let merged_at = ev
            .merged_at
            .or_else(|| (state == Some("MERGED")).then_some(now));
        tx.execute(
            "UPDATE pull_requests SET \
               title = COALESCE(?2, title), \
               head_ref = COALESCE(?3, head_ref), \
               state = COALESCE(?4, state), \
               draft = ?5, \
               ci_status = ?6, \
               review_decision = ?7, \
               merge_state = ?8, \
               merged_at = CASE WHEN COALESCE(?4, state) = 'MERGED' \
                 THEN COALESCE(merged_at, ?9) ELSE NULL END \
             WHERE url = ?1",
            params![
                url,
                ev.title.as_deref(),
                ev.head_ref.as_deref(),
                state,
                ev.draft,
                ci_status,
                ev.review_decision.as_deref(),
                ev.merge_state.as_deref(),
                merged_at,
            ],
        )?;
        let after = tx.query_row(
            &format!("SELECT {COLS} FROM pull_requests WHERE url = ?1"),
            params![url],
            row,
        )?;
        let mut same = after.clone();
        same.updated_at = before.updated_at;
        let changed = same != before;
        if changed {
            tx.execute(
                "UPDATE pull_requests SET updated_at = ?2 WHERE url = ?1",
                params![url, now],
            )?;
            let opener: Option<i64> = match after.session_id {
                Some(id) => tx
                    .query_row("SELECT id FROM sessions WHERE id = ?1", [id], |r| r.get(0))
                    .optional()?,
                None => None,
            };
            if let Some(opener) = opener {
                Self::write_pr_events_in_tx(&tx, Some(&before), &after, opener, now)?;
            }
        }
        tx.commit()?;
        Ok(changed)
    }

    /// The pull request at `url`.
    pub fn pull_request_by_url(&self, url: &str) -> Result<Option<PullRequestRow>> {
        self.conn
            .query_row(
                &format!("SELECT {COLS} FROM pull_requests WHERE url = ?1"),
                params![url],
                row,
            )
            .optional()
    }

    /// Whether a merged pull request came from `branch` (mission
    /// improvements M2): its work is on the base branch, however it was
    /// merged (a squash leaves no common commit for git to see). Only in
    /// `project` when one is named: another repository's branch of the same
    /// name says nothing about this one's.
    pub fn branch_pull_request_merged(&self, branch: &str, project: Option<i64>) -> Result<bool> {
        self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM pull_requests \
              WHERE state = 'MERGED' AND head_ref = ?1 \
                AND (?2 IS NULL OR project_id IS NULL OR project_id = ?2))",
            params![branch, project],
            |r| r.get(0),
        )
    }

    /// Every pull request, the most recently changed first. `states` narrows
    /// to those states (OPEN, CLOSED, MERGED); empty is all of them. The
    /// filter is SQL, so one state walks `idx_pull_requests_state_updated`
    /// instead of reading every PR ever seen.
    pub fn list_pull_requests(&self, states: &[&str]) -> Result<Vec<PullRequestRow>> {
        let filter = if states.is_empty() {
            String::new()
        } else {
            format!("WHERE state IN ({}) ", vec!["?"; states.len()].join(", "))
        };
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {COLS} FROM pull_requests {filter}ORDER BY updated_at DESC, id DESC"
        ))?;
        let rows = stmt.query_map(rusqlite::params_from_iter(states), row)?;
        rows.collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(state: &str) -> PrEvidence {
        PrEvidence {
            state: Some(state.into()),
            title: Some("Fix login".into()),
            head_ref: Some("fix/login".into()),
            review_decision: Some("APPROVED".into()),
            ..PrEvidence::default()
        }
    }

    const URL: &str = "https://github.com/o/r/pull/42";

    fn by(id: i64, name: &str) -> PrSeenBy<'_> {
        PrSeenBy {
            session_id: id,
            session_name: name,
            host_alias: "trn",
            project_id: Some(3),
        }
    }

    #[test]
    fn the_url_names_the_repo_and_number() {
        assert_eq!(repo_and_number(URL), (Some("o/r".into()), Some(42)));
        assert_eq!(
            repo_and_number("https://ghe.example.com/a/b/pull/7/files"),
            (Some("a/b".into()), Some(7))
        );
        assert_eq!(
            repo_and_number("https://github.com/o/r/issues/4"),
            (None, None)
        );
        assert_eq!(repo_and_number("not a url"), (None, None));
    }

    /// A merged branch counts in its own project only: another repository's
    /// branch of the same name says nothing about this one's.
    #[test]
    fn a_merged_branch_counts_in_its_own_project() {
        let s = Store::open_in_memory().unwrap();
        Store::upsert_pull_request_in_tx(
            &s.conn,
            URL,
            None,
            Some(&ev("MERGED")),
            by(1, "api"),
            100,
        )
        .unwrap();
        assert!(s.branch_pull_request_merged("fix/login", Some(3)).unwrap());
        assert!(s.branch_pull_request_merged("fix/login", None).unwrap());
        assert!(!s.branch_pull_request_merged("fix/login", Some(4)).unwrap());
        assert!(!s.branch_pull_request_merged("other", Some(3)).unwrap());
    }

    #[test]
    fn a_pr_is_recorded_once_and_keeps_the_session_that_opened_it() {
        let s = Store::open_in_memory().unwrap();
        assert!(Store::upsert_pull_request_in_tx(
            &s.conn,
            URL,
            Some("pending"),
            Some(&ev("OPEN")),
            by(1, "api"),
            100
        )
        .unwrap());
        // The same reading again changes nothing.
        assert!(!Store::upsert_pull_request_in_tx(
            &s.conn,
            URL,
            Some("pending"),
            Some(&ev("OPEN")),
            by(1, "api"),
            160
        )
        .unwrap());
        // A second session on the branch is not its opener.
        Store::upsert_pull_request_in_tx(
            &s.conn,
            URL,
            Some("passing"),
            Some(&ev("OPEN")),
            by(2, "review"),
            200,
        )
        .unwrap();
        let rows = s.list_pull_requests(&[]).unwrap();
        assert_eq!(rows.len(), 1);
        let r = &rows[0];
        assert_eq!(
            (r.session_id, r.session_name.as_deref()),
            (Some(1), Some("api"))
        );
        assert_eq!((r.repo.as_deref(), r.number), (Some("o/r"), Some(42)));
        assert_eq!(r.ci_status.as_deref(), Some("passing"));
        assert_eq!((r.first_seen_at, r.updated_at), (100, 200));
        assert_eq!(r.merged_at, None);
    }

    /// w05-2: a deleted opener lets go of its PR, so a session that reuses
    /// its id gets none of the PR's events; the next one seen on it does.
    #[test]
    fn a_deleted_opener_lets_go_of_its_pr() {
        let s = Store::open_in_memory().unwrap();
        s.insert_host("trn", None).unwrap();
        let ana = s
            .upsert_session("ana", "trn", None, None, 1, 1, "running", None)
            .unwrap();
        Store::upsert_pull_request_in_tx(
            &s.conn,
            URL,
            None,
            Some(&ev("OPEN")),
            by(ana, "ana"),
            100,
        )
        .unwrap();
        s.delete_session(ana).unwrap();
        let row = s.pull_request_by_url(URL).unwrap().unwrap();
        assert_eq!(row.session_id, None);
        assert_eq!(row.session_name.as_deref(), Some("ana"), "the name stays");
        // Bob's session takes the id; Ana resumes in another one.
        let bob = s
            .upsert_session("bob", "trn", None, None, 1, 1, "running", None)
            .unwrap();
        assert_eq!(bob, ana, "the id is reused");
        let resumed = s
            .upsert_session("ana-2", "trn", None, None, 1, 1, "running", None)
            .unwrap();
        Store::upsert_pull_request_in_tx(
            &s.conn,
            URL,
            Some("failing"),
            Some(&ev("OPEN")),
            by(resumed, "ana-2"),
            200,
        )
        .unwrap();
        let row = s.pull_request_by_url(URL).unwrap().unwrap();
        assert_eq!(row.session_id, Some(resumed));
        // w02-6: the new opener's name comes with its id.
        assert_eq!(row.session_name.as_deref(), Some("ana-2"));
        let on = |sid: i64| -> i64 {
            s.conn
                .query_row(
                    "SELECT COUNT(*) FROM session_events WHERE session_id = ?1 AND kind LIKE 'pr_%'",
                    [sid],
                    |r| r.get(0),
                )
                .unwrap()
        };
        assert_eq!(on(bob), 0, "nothing lands on the reused id");
        assert!(on(resumed) > 0);
    }

    #[test]
    fn a_basic_reading_keeps_what_it_cannot_see() {
        let s = Store::open_in_memory().unwrap();
        Store::upsert_pull_request_in_tx(&s.conn, URL, None, Some(&ev("OPEN")), by(1, "api"), 100)
            .unwrap();
        // An older gh: url and checks only.
        Store::upsert_pull_request_in_tx(&s.conn, URL, Some("failing"), None, by(1, "api"), 200)
            .unwrap();
        let r = &s.list_pull_requests(&[]).unwrap()[0];
        assert_eq!(r.title.as_deref(), Some("Fix login"));
        assert_eq!(r.review_decision.as_deref(), Some("APPROVED"));
        assert_eq!(r.state, "OPEN");
        assert_eq!(r.ci_status.as_deref(), Some("failing"));
    }

    #[test]
    fn states_filter_the_list() {
        let s = Store::open_in_memory().unwrap();
        Store::upsert_pull_request_in_tx(&s.conn, URL, None, Some(&ev("OPEN")), by(1, "a"), 100)
            .unwrap();
        Store::upsert_pull_request_in_tx(
            &s.conn,
            "https://github.com/o/r/pull/43",
            None,
            Some(&ev("MERGED")),
            by(2, "b"),
            200,
        )
        .unwrap();
        let merged = s.list_pull_requests(&["MERGED"]).unwrap();
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].number, Some(43));
        assert_eq!(
            merged[0].merged_at,
            Some(200),
            "first seen merged: this pass's time"
        );
        let all = s.list_pull_requests(&[]).unwrap();
        assert_eq!(
            all.iter().map(|r| r.number).collect::<Vec<_>>(),
            vec![Some(43), Some(42)]
        );
        let both = s.list_pull_requests(&["OPEN", "MERGED"]).unwrap();
        assert_eq!(both, all);
        assert!(s.list_pull_requests(&["CLOSED"]).unwrap().is_empty());
    }

    /// One state reads its rows through the (state, updated_at) index.
    #[test]
    fn one_state_walks_the_state_index() {
        let s = Store::open_in_memory().unwrap();
        let plan: Vec<String> = s
            .conn
            .prepare(&format!(
                "EXPLAIN QUERY PLAN SELECT {COLS} FROM pull_requests WHERE state IN (?) \
                 ORDER BY updated_at DESC, id DESC"
            ))
            .unwrap()
            .query_map(["OPEN"], |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        assert!(
            plan.iter()
                .any(|d| d.contains("idx_pull_requests_state_updated")),
            "{plan:?}"
        );
    }
}
