//! Work graph retention (M12.3): the sweep the GC tick runs, and what
//! `work_admin { status | sweep_now }` reports. The rules — what is kept and
//! why — are in `store::work_retention`.
//!
//! * **Bounded.** At most [`RETENTION_TICK_CAP`] rows per table per sweep,
//!   deleted [`RETENTION_BATCH`] at a time, each batch under its own lock;
//!   a backlog drains over later ticks.
//! * **Settings only** (D23): three windows in days, `0` = keep forever; no
//!   per-org override.
//! * **Hub-internal.** The GC tick runs it; the only other trigger is the
//!   master's `work_admin { action: sweep_now }` (and the standalone
//!   desktop's own Settings, the same master).

use crate::ipc_error::{lock, IpcError};
use crate::service::settings;
use crate::store::{RetentionTable, Store};
use serde::{Deserialize, Serialize};
use std::sync::Mutex;

/// Rows deleted per lock.
pub const RETENTION_BATCH: usize = 200;
/// Rows deleted per table per sweep.
pub const RETENTION_TICK_CAP: usize = 2_000;
/// Where the last sweep is recorded: a `settings` row outside the registry,
/// so no settings path can write it.
pub const LAST_SWEEP_KEY: &str = "internal.work_retention_last_sweep";

/// The three windows, in days (`0` = forever).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetentionDays {
    pub journal: i64,
    pub tracker_items: i64,
    pub timeline_work_events: i64,
}

fn days_of(s: &Store, key: &str) -> i64 {
    let raw = s.get_setting(key).ok().flatten();
    settings::resolve(key, raw.as_deref())
        .parse()
        .unwrap_or_default()
}

impl RetentionDays {
    pub fn from_store(s: &Store) -> Self {
        // An operator's M2 `work.journal_days` counts until the new key is
        // set, but never shortens the window: it was chosen when confirmed
        // work was kept forever. `0` (forever) stands; otherwise the longer.
        let current = days_of(s, settings::WORK_RETENTION_JOURNAL_DAYS);
        let journal = match s.get_setting(settings::WORK_RETENTION_JOURNAL_DAYS) {
            Ok(Some(_)) => current,
            _ => match s
                .get_setting(settings::LEGACY_WORK_JOURNAL_DAYS)
                .ok()
                .flatten()
                .and_then(|v| v.trim().parse::<i64>().ok())
                .filter(|d| (0..=3650).contains(d))
            {
                Some(0) => 0,
                Some(d) => d.max(current),
                None => current,
            },
        };
        Self {
            journal,
            tracker_items: days_of(s, settings::WORK_RETENTION_TRACKER_ITEMS_DAYS),
            timeline_work_events: days_of(s, settings::WORK_RETENTION_TIMELINE_WORK_EVENTS_DAYS),
        }
    }

    /// Fold M2's `work.journal_days` into `work.retention.journal_days`
    /// once, so Settings shows the window the sweep uses: with the legacy
    /// key alone, the page read "365 (default)" while an old `0` kept the
    /// journal forever, and the first edit there could delete what the old
    /// value kept (review w75-1). The new key is written only when the
    /// legacy one changes the answer (never pinning today's default), then
    /// the legacy key is dropped.
    pub fn fold_legacy(s: &Store) -> Result<(), IpcError> {
        if s.get_setting(settings::LEGACY_WORK_JOURNAL_DAYS)?.is_none() {
            return Ok(());
        }
        if s.get_setting(settings::WORK_RETENTION_JOURNAL_DAYS)?
            .is_none()
        {
            let folded = Self::from_store(s).journal;
            if folded != days_of(s, settings::WORK_RETENTION_JOURNAL_DAYS) {
                settings::set(
                    s,
                    settings::WORK_RETENTION_JOURNAL_DAYS,
                    &folded.to_string(),
                )?;
            }
        }
        s.delete_setting(settings::LEGACY_WORK_JOURNAL_DAYS)?;
        Ok(())
    }

    pub fn of(&self, t: RetentionTable) -> i64 {
        match t {
            RetentionTable::Journal => self.journal,
            RetentionTable::TrackerItems => self.tracker_items,
            RetentionTable::WorkEvents => self.timeline_work_events,
            // The describe cache rides the tracker items' window but never
            // its "forever": the floor is part of the window itself, so
            // every caller (status, the sweep, a test) gets one number.
            RetentionTable::Descriptions => describe_effective_days(self.tracker_items),
            // The write-back outbox (M13.4e, D3) rides the journal's window.
            RetentionTable::TrackerWrites => self.journal,
        }
    }
}

/// The describe cache's own EFFECTIVE window, in days (Task 5):
/// `tracker_items_days` when it keeps anything at all, else the fixed floor
/// — `tracker_items_days`'s `0` ("keep forever") must not apply to a
/// full-text cache, or `DESCRIPTION_MAX_CHARS` would be reopened by the back
/// door. See `service::work::describe::DESCRIBE_CACHE_RETENTION_FLOOR_DAYS`
/// and the matching row in `docs/work-graph.md`.
///
/// This is what `status()` reports as the row's `days` — never the raw `0`
/// — so every consumer (the desktop's retention line, `fleet-hub tracker
/// status`) reads a number that is already true and needs no special case
/// for this one table: a `days == 0` row really does mean "forever" for
/// every table including this one, because this one is never given a raw
/// `0` to report.
pub(crate) fn describe_effective_days(tracker_items_days: i64) -> i64 {
    if tracker_items_days > 0 {
        tracker_items_days
    } else {
        crate::service::work::describe::DESCRIBE_CACHE_RETENTION_FLOOR_DAYS
    }
}

fn setting_of(t: RetentionTable) -> &'static str {
    match t {
        RetentionTable::Journal | RetentionTable::TrackerWrites => {
            settings::WORK_RETENTION_JOURNAL_DAYS
        }
        // The describe cache is swept by the tracker items' own setting.
        RetentionTable::TrackerItems | RetentionTable::Descriptions => {
            settings::WORK_RETENTION_TRACKER_ITEMS_DAYS
        }
        RetentionTable::WorkEvents => settings::WORK_RETENTION_TIMELINE_WORK_EVENTS_DAYS,
    }
}

/// One sweep's deletions.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetentionSweep {
    pub at: i64,
    #[serde(default)]
    pub journal: usize,
    #[serde(default)]
    pub tracker_items: usize,
    #[serde(default)]
    pub timeline_work_events: usize,
    /// Settled rows of the write-back outbox (M13.4e), by the journal's
    /// window.
    #[serde(default)]
    pub tracker_writes: usize,
    /// The describe cache (Task 5): swept by `tracker_items`'s window, but
    /// never kept forever — see [`describe_effective_days`].
    #[serde(default)]
    pub describe_cache: usize,
}

impl RetentionSweep {
    fn add(&mut self, t: RetentionTable, n: usize) {
        match t {
            RetentionTable::Journal => self.journal += n,
            RetentionTable::TrackerItems => self.tracker_items += n,
            RetentionTable::WorkEvents => self.timeline_work_events += n,
            RetentionTable::Descriptions => self.describe_cache += n,
            RetentionTable::TrackerWrites => self.tracker_writes += n,
        }
    }
}

/// One table in `status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetentionTableStatus {
    pub table: String,
    pub setting: String,
    /// `0` = forever.
    pub days: i64,
    pub rows: i64,
    /// Dry run: what a sweep down to zero would delete now.
    pub would_delete: i64,
}

/// `work_admin { action: status }`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetentionStatus {
    pub tables: Vec<RetentionTableStatus>,
    #[serde(default)]
    pub last_sweep: Option<RetentionSweep>,
    pub tick_cap: usize,
}

/// [`status`] on a store the caller has locked (a page's data source, which
/// runs under the one lock `fetch_page_source` takes).
pub fn status_locked(s: &Store, now: i64) -> Result<RetentionStatus, IpcError> {
    let days = RetentionDays::from_store(s);
    let mut tables = Vec::new();
    for t in RetentionTable::ALL {
        tables.push(RetentionTableStatus {
            table: t.table().into(),
            setting: setting_of(t).into(),
            days: days.of(t),
            rows: s.retention_rows(t)?,
            would_delete: s.retention_eligible(t, now, days.of(t))?,
        });
    }
    let last_sweep = s
        .get_setting(LAST_SWEEP_KEY)?
        .and_then(|v| serde_json::from_str(&v).ok());
    Ok(RetentionStatus {
        tables,
        last_sweep,
        tick_cap: RETENTION_TICK_CAP,
    })
}

/// Row counts, the dry run and the last sweep. One short lock per query.
pub fn status(store: &Mutex<Store>, now: i64) -> Result<RetentionStatus, IpcError> {
    let days = RetentionDays::from_store(&*lock(store)?);
    let mut tables = Vec::new();
    for t in RetentionTable::ALL {
        let rows = lock(store)?.retention_rows(t)?;
        let would_delete = lock(store)?.retention_eligible(t, now, days.of(t))?;
        tables.push(RetentionTableStatus {
            table: t.table().into(),
            setting: setting_of(t).into(),
            // `days.of` already floors the describe cache's window, so that
            // row never claims "kept forever" (a `0`) while `would_delete`
            // says otherwise: every display site (the desktop's retention
            // line, `fleet-hub tracker status`) reads `days == 0` as
            // forever, with no table-specific exception.
            days: days.of(t),
            rows,
            would_delete,
        });
    }
    let last_sweep = lock(store)?
        .get_setting(LAST_SWEEP_KEY)?
        .and_then(|v| serde_json::from_str(&v).ok());
    Ok(RetentionStatus {
        tables,
        last_sweep,
        tick_cap: RETENTION_TICK_CAP,
    })
}

/// One sweep at the production caps; recorded as the last sweep.
pub fn sweep(store: &Mutex<Store>, now: i64) -> RetentionSweep {
    sweep_capped(store, now, RETENTION_BATCH, RETENTION_TICK_CAP)
}

/// One sweep: per table, batches of `batch` until `cap` rows or nothing
/// left. Best-effort, like the other GC passes: a failed batch stops that
/// table for this sweep and is logged.
pub fn sweep_capped(store: &Mutex<Store>, now: i64, batch: usize, cap: usize) -> RetentionSweep {
    let mut out = RetentionSweep {
        at: now,
        ..Default::default()
    };
    let days = match store.lock() {
        Ok(s) => {
            if let Err(e) = RetentionDays::fold_legacy(&s) {
                tracing::warn!(error = %e.message, "[work] folding work.journal_days failed");
            }
            RetentionDays::from_store(&s)
        }
        Err(_) => return out,
    };
    // The write-back outbox is one of these tables, here rather than in a
    // tracker's pass so a failing tracker's outbox still shrinks.
    for t in RetentionTable::ALL {
        let d = days.of(t);
        let n = sweep_batches(store, batch, cap, t.table(), |s, want| {
            s.retention_delete_batch(t, now, d, want)
        });
        out.add(t, n);
    }
    if let Ok(s) = store.lock() {
        if let Ok(v) = serde_json::to_string(&out) {
            if let Err(e) = s.set_setting(LAST_SWEEP_KEY, &v) {
                tracing::warn!(error = %e, "[gc] retention sweep not recorded");
            }
        }
    }
    out
}

/// The bounded delete loop every retention sweep shares: `one(store, want)`
/// deletes at most `want` rows and says how many went; it runs under its
/// own lock per batch (never across batches), `batch` at a time, until
/// `cap` rows are gone or a batch comes back short. Best-effort, like the
/// other GC passes: a failed batch is logged under `what` and stops this
/// loop (a poisoned lock stops it too). Returns the rows deleted.
pub(crate) fn sweep_batches(
    store: &Mutex<Store>,
    batch: usize,
    cap: usize,
    what: &str,
    mut one: impl FnMut(&Store, usize) -> Result<usize, IpcError>,
) -> usize {
    let mut done = 0;
    while done < cap {
        let want = batch.min(cap - done);
        let n = match store.lock() {
            Ok(s) => one(&s, want),
            Err(_) => break,
        };
        match n {
            Ok(n) => {
                done += n;
                if n < want {
                    break;
                }
            }
            Err(e) => {
                tracing::warn!(table = what, error = %e, "[gc] retention sweep failed");
                break;
            }
        }
    }
    done
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> Mutex<Store> {
        Mutex::new(Store::open_in_memory().unwrap())
    }

    #[test]
    fn the_legacy_journal_window_never_shortens_and_yields_to_the_new_key() {
        let st = store();
        let days = |st: &Mutex<Store>| RetentionDays::from_store(&st.lock().unwrap());
        assert_eq!(
            days(&st),
            RetentionDays {
                journal: 365,
                tracker_items: 180,
                timeline_work_events: 180
            }
        );
        let legacy = |v: &str| {
            st.lock()
                .unwrap()
                .set_setting(settings::LEGACY_WORK_JOURNAL_DAYS, v)
                .unwrap()
        };
        legacy("30");
        assert_eq!(days(&st).journal, 365, "never shorter than the default");
        legacy("900");
        assert_eq!(days(&st).journal, 900, "a longer M2 window stands");
        legacy("0");
        assert_eq!(days(&st).journal, 0, "forever stands");
        settings::set(
            &st.lock().unwrap(),
            settings::WORK_RETENTION_JOURNAL_DAYS,
            "0",
        )
        .unwrap();
        assert_eq!(days(&st).journal, 0, "the new key wins, 0 included");
    }

    /// Review w75-1: the first sweep writes what the legacy key meant into
    /// the key Settings shows, and drops the legacy key. A legacy value that
    /// changes nothing pins no default.
    #[test]
    fn the_first_sweep_folds_the_legacy_journal_window_into_the_new_key() {
        for (legacy, want) in [("0", Some("0")), ("900", Some("900")), ("30", None)] {
            let st = store();
            {
                let s = st.lock().unwrap();
                s.set_setting(settings::LEGACY_WORK_JOURNAL_DAYS, legacy)
                    .unwrap();
            }
            sweep(&st, 1_000_000);
            let s = st.lock().unwrap();
            assert_eq!(
                s.get_setting(settings::WORK_RETENTION_JOURNAL_DAYS)
                    .unwrap()
                    .as_deref(),
                want,
                "{legacy}"
            );
            assert_eq!(
                s.get_setting(settings::LEGACY_WORK_JOURNAL_DAYS).unwrap(),
                None
            );
        }
    }

    #[test]
    fn the_tick_cap_holds_and_the_dry_run_equals_what_the_sweeps_remove() {
        let st = store();
        for i in 0..13 {
            st.lock()
                .unwrap()
                .append_journal(
                    Some(&format!("c{i}")),
                    None,
                    "progress",
                    "hook",
                    Some("b"),
                    None,
                )
                .unwrap();
        }
        let now = crate::service::catalog::now_secs() + 400 * 86_400;
        let dry = status(&st, now).unwrap().tables[0].would_delete;
        assert_eq!(dry, 13);
        let swept: Vec<usize> = (0..4)
            .map(|_| sweep_capped(&st, now, 2, 5).journal)
            .collect();
        assert_eq!(swept, [5, 5, 3, 0], "at most the cap per sweep");
        assert_eq!(swept.iter().sum::<usize>() as i64, dry);
        assert_eq!(status(&st, now).unwrap().tables[0].rows, 0);
    }

    /// M13.4e: the write-back outbox is swept here, by the journal's window,
    /// capped per tick like the tables: settled rows go, a pending one never
    /// does, and `0` keeps them all.
    #[test]
    fn the_write_back_outbox_is_swept_capped_and_pending_rows_stay() {
        let st = store();
        let t = st
            .lock()
            .unwrap()
            .add_tracker("jira", "J", "https://acme.atlassian.net")
            .unwrap()
            .id;
        for i in 0..5 {
            let url = format!("https://github.com/o/r/pull/{i}");
            st.lock()
                .unwrap()
                .enqueue_tracker_write(&crate::store::NewTrackerWrite {
                    tracker_id: t,
                    item_key: "ABC-1",
                    op: crate::store::WRITE_OP_PR_REMOTE_LINK,
                    url: &url,
                    title: "PR",
                    link_id: None,
                    claude_session_id: None,
                    session_org_id: None,
                    body: None,
                    external_id: None,
                })
                .unwrap();
        }
        {
            let s = st.lock().unwrap();
            let due = s
                .due_tracker_writes(t, crate::service::catalog::now_secs() + 1, 10)
                .unwrap();
            // Four settled, one left pending.
            for w in &due[..4] {
                s.finish_tracker_write(w.id).unwrap();
            }
        }
        let now = crate::service::catalog::now_secs() + 400 * 86_400;
        let outbox = |st: &Mutex<Store>, now: i64| {
            status(st, now)
                .unwrap()
                .tables
                .into_iter()
                .find(|t| t.table == "tracker_writes")
                .expect("a status row for the outbox")
        };
        let row = outbox(&st, now);
        assert_eq!(
            (row.setting.as_str(), row.days, row.rows, row.would_delete),
            (settings::WORK_RETENTION_JOURNAL_DAYS, 365, 5, 4),
            "status reports the outbox: every row, the settled ones to go"
        );
        assert_eq!(sweep_capped(&st, now, 2, 3).tracker_writes, 3, "the cap");
        assert_eq!(sweep_capped(&st, now, 2, 3).tracker_writes, 1);
        assert_eq!(sweep_capped(&st, now, 2, 3).tracker_writes, 0);
        let left = st.lock().unwrap().due_tracker_writes(t, now, 10).unwrap();
        assert_eq!(left.len(), 1, "the pending write is never swept");
        let row = outbox(&st, now);
        assert_eq!((row.rows, row.would_delete), (1, 0));

        settings::set(
            &st.lock().unwrap(),
            settings::WORK_RETENTION_JOURNAL_DAYS,
            "0",
        )
        .unwrap();
        st.lock().unwrap().finish_tracker_write(left[0].id).unwrap();
        assert_eq!(outbox(&st, now + 4_000 * 86_400).would_delete, 0);
        assert_eq!(
            sweep(&st, now + 4_000 * 86_400).tracker_writes,
            0,
            "0 keeps forever"
        );
    }

    #[test]
    fn zero_keeps_forever_through_the_settings() {
        let st = store();
        st.lock()
            .unwrap()
            .append_journal(Some("c"), None, "progress", "hook", Some("b"), None)
            .unwrap();
        settings::set(
            &st.lock().unwrap(),
            settings::WORK_RETENTION_JOURNAL_DAYS,
            "0",
        )
        .unwrap();
        let now = crate::service::catalog::now_secs() + 4_000 * 86_400;
        assert_eq!(status(&st, now).unwrap().tables[0].would_delete, 0);
        assert_eq!(sweep(&st, now).journal, 0);
        assert_eq!(status(&st, now).unwrap().tables[0].rows, 1);
    }

    #[test]
    fn a_sweep_is_recorded_and_status_reports_it() {
        let st = store();
        let now = 1_000_000_000;
        assert!(status(&st, now).unwrap().last_sweep.is_none());
        let swept = sweep(&st, now);
        let s = status(&st, now).unwrap();
        assert_eq!(s.last_sweep, Some(swept));
        assert_eq!(
            s.tables
                .iter()
                .map(|t| t.table.as_str())
                .collect::<Vec<_>>(),
            [
                "work_journal",
                "work_items",
                "session_events",
                "work_item_descriptions",
                "tracker_writes"
            ]
        );
        assert_eq!(s.tick_cap, RETENTION_TICK_CAP);
        // The record is not a setting anyone can write.
        assert!(settings::set(&st.lock().unwrap(), LAST_SWEEP_KEY, "{}").is_err());
    }

    /// Task 5: one tracker item with an old cached description and one with
    /// a fresh one; the sweep (default `work.retention.tracker_items_days`
    /// = 180) takes only the old one.
    #[test]
    fn the_describe_cache_is_swept_with_the_tracker_items() {
        let st = store();
        let (old_id, fresh_id) = {
            let s = st.lock().unwrap();
            let t = s
                .add_tracker("jira", "J", "https://acme.atlassian.net")
                .unwrap()
                .id;
            let old_id = s
                .upsert_tracker_item(
                    t,
                    &crate::store::TrackerItemWrite {
                        external_id: "1".into(),
                        key: Some("ABC-1".into()),
                        title: "Old".into(),
                        status_name: "Done".into(),
                        status_category: "done".into(),
                        ..Default::default()
                    },
                )
                .unwrap()
                .id;
            let fresh_id = s
                .upsert_tracker_item(
                    t,
                    &crate::store::TrackerItemWrite {
                        external_id: "2".into(),
                        key: Some("ABC-2".into()),
                        title: "Fresh".into(),
                        status_name: "Done".into(),
                        status_category: "done".into(),
                        ..Default::default()
                    },
                )
                .unwrap()
                .id;
            s.put_description(old_id, "old text", 8).unwrap();
            s.put_description(fresh_id, "fresh text", 10).unwrap();
            (old_id, fresh_id)
        };
        let now = crate::service::catalog::now_secs();
        st.lock()
            .unwrap()
            .conn_for_test()
            .execute(
                "UPDATE work_item_descriptions SET fetched_at = ?1 WHERE item_id = ?2",
                rusqlite::params![now - 200 * 86_400, old_id],
            )
            .unwrap();
        let swept = sweep(&st, now);
        assert_eq!(swept.describe_cache, 1);
        let s = st.lock().unwrap();
        assert_eq!(
            s.cached_description(old_id, 100_000_000, now).unwrap(),
            None
        );
        assert_eq!(
            s.cached_description(fresh_id, 100_000_000, now)
                .unwrap()
                .as_deref(),
            Some("fresh text")
        );
    }

    /// The ruling that binds this task: `0` ("keep forever" for every other
    /// window here) must NOT apply to the describe cache — it sweeps at a
    /// fixed 30-day floor instead.
    #[test]
    fn a_zero_tracker_items_window_still_floors_the_describe_cache_at_30_days() {
        let st = store();
        settings::set(
            &st.lock().unwrap(),
            settings::WORK_RETENTION_TRACKER_ITEMS_DAYS,
            "0",
        )
        .unwrap();
        let (old_id, fresh_id) = {
            let s = st.lock().unwrap();
            let t = s
                .add_tracker("jira", "J", "https://acme.atlassian.net")
                .unwrap()
                .id;
            let old_id = s
                .upsert_tracker_item(
                    t,
                    &crate::store::TrackerItemWrite {
                        external_id: "1".into(),
                        key: Some("ABC-1".into()),
                        title: "Old".into(),
                        status_name: "Done".into(),
                        status_category: "done".into(),
                        ..Default::default()
                    },
                )
                .unwrap()
                .id;
            let fresh_id = s
                .upsert_tracker_item(
                    t,
                    &crate::store::TrackerItemWrite {
                        external_id: "2".into(),
                        key: Some("ABC-2".into()),
                        title: "Fresh".into(),
                        status_name: "Done".into(),
                        status_category: "done".into(),
                        ..Default::default()
                    },
                )
                .unwrap()
                .id;
            s.put_description(old_id, "old text", 8).unwrap();
            s.put_description(fresh_id, "fresh text", 10).unwrap();
            (old_id, fresh_id)
        };
        let now = crate::service::catalog::now_secs();
        // 40 days old: kept forever by `tracker_items_days = 0` everywhere
        // else, but past the describe cache's 30-day floor.
        st.lock()
            .unwrap()
            .conn_for_test()
            .execute(
                "UPDATE work_item_descriptions SET fetched_at = ?1 WHERE item_id = ?2",
                rusqlite::params![now - 40 * 86_400, old_id],
            )
            .unwrap();
        let swept = sweep(&st, now);
        assert_eq!(swept.tracker_items, 0, "0 keeps the tracker item forever");
        assert_eq!(swept.describe_cache, 1, "but not the describe cache");
        let s = st.lock().unwrap();
        assert_eq!(
            s.cached_description(old_id, 100_000_000, now).unwrap(),
            None
        );
        assert_eq!(
            s.cached_description(fresh_id, 100_000_000, now)
                .unwrap()
                .as_deref(),
            Some("fresh text")
        );
    }

    /// The bug a re-review caught: with `work.retention.tracker_items_days`
    /// at `0`, the describe cache's status row must report the EFFECTIVE
    /// 30-day floor as `days`, not the raw `0` — a `0` there reads to every
    /// consumer (the desktop's retention line, `fleet-hub tracker status`)
    /// as "kept forever", which is false for this table and contradicted by
    /// `would_delete` on the very same row.
    #[test]
    fn a_zero_tracker_items_window_reports_the_30_day_floor_in_status() {
        let st = store();
        settings::set(
            &st.lock().unwrap(),
            settings::WORK_RETENTION_TRACKER_ITEMS_DAYS,
            "0",
        )
        .unwrap();
        let old_id = {
            let s = st.lock().unwrap();
            let t = s
                .add_tracker("jira", "J", "https://acme.atlassian.net")
                .unwrap()
                .id;
            let old_id = s
                .upsert_tracker_item(
                    t,
                    &crate::store::TrackerItemWrite {
                        external_id: "1".into(),
                        key: Some("ABC-1".into()),
                        title: "Old".into(),
                        status_name: "Done".into(),
                        status_category: "done".into(),
                        ..Default::default()
                    },
                )
                .unwrap()
                .id;
            s.put_description(old_id, "old text", 8).unwrap();
            old_id
        };
        let now = crate::service::catalog::now_secs();
        st.lock()
            .unwrap()
            .conn_for_test()
            .execute(
                "UPDATE work_item_descriptions SET fetched_at = ?1 WHERE item_id = ?2",
                rusqlite::params![now - 40 * 86_400, old_id],
            )
            .unwrap();
        let s = status(&st, now).unwrap();
        let row = s
            .tables
            .iter()
            .find(|t| t.table == "work_item_descriptions")
            .expect("a status row for the describe cache");
        assert_eq!(row.days, 30, "the effective window, not the raw 0");
        assert_eq!(row.would_delete, 1, "the 40-day-old row is past the floor");
        assert_eq!(row.rows, 1);
    }
}
