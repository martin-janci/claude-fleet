//! The tracker sync tick (work graph M3.3): poll, don't subscribe.
//!
//! Started only by a process that owns its fleet — `FleetTasks::
//! start_tracker_sync` on a standalone desktop, and `fleet-hub serve` — so a
//! paired desktop never becomes a second brain for the hub's trackers
//! (review C20; `tests_startup.rs` pins it). Its interval is
//! `work.sync_interval_secs` (default 300; `0` turns it off).
//!
//! One pass, per tracker, sequentially (single-flight across passes):
//!
//! 1. every enabled view, from its watermark minus [`OVERLAP_SECS`] — or
//!    whole, when it has none or its last whole listing is older than
//!    [`FULL_EVERY_SECS`] (favourite-filter membership is exact only then);
//! 2. every linked item by id (so a ticket that left every view still
//!    refreshes), capped at [`LINKED_MAX`];
//! 3. bare keys with this tracker's prefixes (typed before it was
//!    connected), by key, capped at [`UNBOUND_MAX`] — a key the tracker does
//!    not know is not asked again for [`NEGATIVE_TTL_SECS`];
//! 4. upsert by `(tracker_id, external_id)`, deduped on `(id, updated)`
//!    inside the pass; ids a by-id fetch misses become *unavailable*;
//! 5. bind bare refs, journal status moves, stamp `last_sync_at`.
//!
//! Which trackers run: `ok`, `rate_limited` and `unreachable` (transient) —
//! not `auth_failed` or `captcha` (a person has to act; `test` resets
//! them), nor `unconfigured`. A 429 waits out `Retry-After` plus jitter.
//! Events only on a real change: the store compares before it writes.
//!
//! **Metrics** (work graph M11.4): each pass that runs records, per tracker,
//! its duration, the items the provider listed or fetched, the items that
//! changed, the event frames the store emitted under the pass's own locks,
//! and the error it ended with ([`SyncMetrics`]). In memory only — reset on
//! restart — and read by the master's `work_admin { action: status }`.
//! Work graph M13.1 adds the items a pass skipped (one item's store failed;
//! it is retried next pass) and how many passes in a row skipped some, so
//! `fleet_health` can say "sync skipping items" instead of staying `ok`.

use super::{
    list_all_complete, needs_credential, provider_for, Fetched, Incremental, ItemRef, TrackerError,
    TrackerNet, TrackerProvider, ViewDef, WorkItemSnapshot,
};
use crate::ipc_error::{lock, IpcError};
use crate::store::{ItemUpsertOutcome, Store, TrackerItemWrite, TrackerRow};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// `work.sync_interval_secs` default.
pub const DEFAULT_INTERVAL_SECS: u64 = 300;
/// A watermark window is widened by this much (C27: minute precision, and
/// the tracker's search is eventually consistent).
pub const OVERLAP_SECS: i64 = 120;
/// A view is listed whole at least this often.
pub const FULL_EVERY_SECS: i64 = 3600;
/// Most linked items refreshed by id per pass.
pub const LINKED_MAX: i64 = 500;
/// Most unlisted "mine" items re-read by id per pass.
pub const STALE_MINE_MAX: i64 = 100;
/// Most bare keys looked up per pass.
pub const UNBOUND_MAX: usize = 100;
/// A key the tracker did not know is not asked again for this long.
pub const NEGATIVE_TTL_SECS: i64 = 3600;
/// Wait after a 429 with no `Retry-After`.
pub const DEFAULT_RETRY_SECS: u64 = 60;
/// Longest a 429's `Retry-After` parks a tracker: a tracker (or anyone
/// answering for one) must not be able to park the sync until a restart.
pub const MAX_RETRY_SECS: u64 = 3600;

/// States a pass runs for.
pub fn runnable(state: &str) -> bool {
    matches!(state, "ok" | "rate_limited" | "unreachable")
}

/// What one tracker's pass did (for logs and tests).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrackerPass {
    pub tracker_id: i64,
    /// Items the provider answered (views, by-id and by-key fetches), before
    /// the pass's dedupe.
    pub listed: usize,
    pub seen: usize,
    pub changed: usize,
    pub unavailable: usize,
    pub bound_sessions: usize,
    pub disabled_views: Vec<String>,
    /// Views whose listing failed with an error that is not the tracker's
    /// state (a deleted filter's 400, an answer over the size cap), each as
    /// a sentence. The pass still ends ok, and says so on the row (w16-3).
    pub failed_views: Vec<String>,
    pub error: Option<String>,
    pub skipped: bool,
    /// Items a batch's own `Store::upsert_tracker_item_or_skip` rolled back
    /// and tolerated (2026-09-26), accumulated across every batch in this
    /// pass — views, the linked-item refresh, and the unbound-key fetch
    /// alike. Not `Serialize` (this struct never crosses the wire — see
    /// `SyncMetrics` for what a caller outside this module reads); purely
    /// for the pass-level log line and tests. A single failed batch never
    /// fails the pass by itself (see `store_items`'s doc comment); whether
    /// the pass as a whole still must — nothing anywhere in it could be
    /// stored — is decided once, at the end of `run_provider`, from this
    /// field together with `seen`.
    pub failed: usize,
    /// The most recent [`ItemUpsertOutcome::Skipped`] message this pass has
    /// seen, across every batch. Transient plumbing for `run_provider`'s
    /// end-of-pass check (the `TrackerError::Invalid` it raises when the
    /// pass stored nothing at all), not a running log — a later item
    /// overwrites it, and it says nothing about which item or view failed.
    pub last_item_error: Option<String>,
}

/// One tracker's last sync pass (work graph M11.4), as `work_admin {
/// action: status }` reports it to the master. In memory only.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncMetrics {
    pub tracker_id: i64,
    /// When the last pass that ran started (unix seconds); `None`: no pass
    /// has run for this tracker since the process started.
    #[serde(default)]
    pub last_pass_at: Option<i64>,
    #[serde(default)]
    pub duration_ms: u64,
    /// Items the provider listed or fetched, before the pass's dedupe.
    #[serde(default)]
    pub items_listed: u64,
    /// Items whose stored row changed (or became unavailable).
    #[serde(default)]
    pub items_changed: u64,
    /// Event frames the store emitted under the pass's locks (`work:item`,
    /// `work:tracker`, and the `session:updated` a bind causes).
    #[serde(default)]
    pub frames_emitted: u64,
    /// Why the pass failed: redacted, defused, one line, at most
    /// [`METRIC_ERROR_MAX_CHARS`] characters. `None` for a pass that ended ok.
    #[serde(default)]
    pub last_error: Option<String>,
    /// Passes in a row that ended in an error; `0` after a pass that ended
    /// ok (work graph M12.4, read by `fleet_health`'s tracker roll-up). In
    /// memory like the rest, so a restart starts it again from `0`.
    #[serde(default)]
    pub consecutive_failures: u32,
    /// Items the last pass could not store and skipped (work graph M13.1,
    /// from `TrackerPass.failed`): each is retried next pass, and the pass
    /// itself may still have ended ok. `0` after a pass with none.
    #[serde(default)]
    pub items_failed: u64,
    /// Passes in a row with `items_failed > 0`; `0` after a pass that
    /// skipped nothing (a pass that ended in an error before storing
    /// anything counts as skipping nothing). The same item stuck for
    /// [`TRACKER_FAILING_AFTER`](crate::service::health::TRACKER_FAILING_AFTER)
    /// passes reads `failing` in `fleet_health` (decision D25).
    #[serde(default)]
    pub consecutive_partial: u32,
    /// Why the last skipped item failed, sanitised like `last_error`; `None`
    /// when the last pass skipped nothing. It names no item — the pass's
    /// `warn` log line names the view.
    #[serde(default)]
    pub last_item_error: Option<String>,
    /// Passes that ran since the process started (work graph M13.2's
    /// `work_admin { usage }`); a skipped tracker's pass does not count.
    #[serde(default)]
    pub passes_total: u64,
    /// Of those, the passes that ended in an error.
    #[serde(default)]
    pub passes_failed_total: u64,
    /// Items skipped over all those passes.
    #[serde(default)]
    pub items_failed_total: u64,
}

/// Longest `SyncMetrics.last_error`.
pub const METRIC_ERROR_MAX_CHARS: usize = 300;

/// Per-tracker metrics, shared between a sync and whoever reads them.
pub type MetricsTable = Arc<Mutex<HashMap<i64, SyncMetrics>>>;

static PROCESS_METRICS: OnceLock<MetricsTable> = OnceLock::new();

/// The process's table: the one [`spawn_tracker_sync`]'s tick writes and
/// [`metrics_for`] reads.
pub fn process_metrics() -> MetricsTable {
    Arc::clone(PROCESS_METRICS.get_or_init(Default::default))
}

/// The process's metrics for `tracker_ids`, in that order; a tracker no pass
/// has run for yet gets a row with `last_pass_at: None`.
pub fn metrics_for(tracker_ids: &[i64]) -> Vec<SyncMetrics> {
    read_metrics(&process_metrics(), tracker_ids)
}

fn read_metrics(table: &MetricsTable, tracker_ids: &[i64]) -> Vec<SyncMetrics> {
    let m = table.lock().unwrap_or_else(|p| p.into_inner());
    tracker_ids
        .iter()
        .map(|id| {
            m.get(id).cloned().unwrap_or(SyncMetrics {
                tracker_id: *id,
                ..Default::default()
            })
        })
        .collect()
}

/// A pass's error as a metric: redacted, `[claude-fleet` defused, control
/// characters flattened, capped.
pub(crate) fn metric_error(e: &str) -> String {
    let red = crate::logging::redact(e);
    crate::mcp::guard::defuse(&red)
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(METRIC_ERROR_MAX_CHARS)
        .collect()
}

/// The store guard, counting the frames emitted while it is held into the
/// pass's counter when it drops.
struct Counted<'a> {
    guard: crate::ipc_error::LockGuard<'a, Store>,
    start: u64,
    sink: &'a AtomicU64,
}

impl std::ops::Deref for Counted<'_> {
    type Target = Store;
    fn deref(&self) -> &Store {
        &self.guard
    }
}

impl Drop for Counted<'_> {
    fn drop(&mut self) {
        let n = self.guard.frames_emitted().saturating_sub(self.start);
        self.sink.fetch_add(n, Ordering::Relaxed);
    }
}

/// The sync's in-memory state: single-flight, back-off, the last whole
/// listing per view, keys a tracker said it does not know, and the last
/// pass's metrics per tracker.
pub struct TrackerSync {
    net: TrackerNet,
    running: AtomicBool,
    not_before: Mutex<HashMap<i64, i64>>,
    last_full: Mutex<HashMap<(i64, String), i64>>,
    unknown_keys: Mutex<HashMap<(i64, String), i64>>,
    metrics: MetricsTable,
    /// Frames the running tracker pass has emitted so far.
    frames: AtomicU64,
    clock: Box<dyn Fn() -> i64 + Send + Sync>,
}

fn now() -> i64 {
    crate::service::catalog::now_secs()
}

/// Up to a quarter of `secs` (at least 0..5 s) of jitter, so a fleet of
/// hubs rate-limited together does not come back together.
fn jitter(secs: u64) -> u64 {
    let span = (secs / 4).max(5);
    use rand::RngExt as _;
    rand::rng().random_range(0..=span)
}

impl TrackerSync {
    pub fn new(net: TrackerNet) -> Self {
        TrackerSync {
            net,
            running: AtomicBool::new(false),
            not_before: Mutex::new(HashMap::new()),
            last_full: Mutex::new(HashMap::new()),
            unknown_keys: Mutex::new(HashMap::new()),
            metrics: MetricsTable::default(),
            frames: AtomicU64::new(0),
            clock: Box::new(now),
        }
    }

    /// Record metrics into `table` (the process's, for the tick) instead of
    /// a table of this sync's own.
    pub fn with_metrics(mut self, table: MetricsTable) -> Self {
        self.metrics = table;
        self
    }

    /// The last pass's metrics for `tracker_ids` (see [`metrics_for`]).
    pub fn metrics(&self, tracker_ids: &[i64]) -> Vec<SyncMetrics> {
        read_metrics(&self.metrics, tracker_ids)
    }

    /// The store, with the frames emitted under this guard counted into the
    /// running pass.
    fn lock<'a>(&'a self, store: &'a Mutex<Store>) -> Result<Counted<'a>, IpcError> {
        let guard = lock(store)?;
        Ok(Counted {
            start: guard.frames_emitted(),
            guard,
            sink: &self.frames,
        })
    }

    #[cfg(test)]
    fn with_clock(mut self, clock: impl Fn() -> i64 + Send + Sync + 'static) -> Self {
        self.clock = Box::new(clock);
        self
    }

    /// One pass over every runnable tracker. `None` when a pass is already
    /// running (single-flight).
    pub async fn run_pass(&self, store: &Mutex<Store>) -> Option<Vec<TrackerPass>> {
        // Pause all (redesign 8.1): no tracker read, no write back.
        if lock(store).is_ok_and(|s| crate::service::loops::paused(&s)) {
            return None;
        }
        if self.running.swap(true, Ordering::AcqRel) {
            return None;
        }
        struct Reset<'a>(&'a AtomicBool);
        impl Drop for Reset<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _reset = Reset(&self.running);
        let trackers = match lock(store).and_then(|s| s.list_trackers()) {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!("tracker sync: cannot list trackers: {e}");
                return Some(Vec::new());
            }
        };
        let mut out = Vec::new();
        for t in trackers {
            out.push(self.sync_tracker(&t, store).await);
        }
        Some(out)
    }

    /// Drain every tracker's due writes now, outside a read pass (a comment
    /// just queued, [`super::write_back::nudge`]). Single-flight with
    /// [`Self::run_pass`]: skipped while a pass runs, which drains anyway.
    /// The same trackers as a pass (runnable, not waiting out a rate
    /// limit), the same credential and provider. Returns the writes sent.
    pub async fn drain_writes(&self, store: &Mutex<Store>) -> usize {
        if lock(store).is_ok_and(|s| crate::service::loops::paused(&s)) {
            return 0;
        }
        if self.running.swap(true, Ordering::AcqRel) {
            return 0;
        }
        struct Reset<'a>(&'a AtomicBool);
        impl Drop for Reset<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _reset = Reset(&self.running);
        let now = (self.clock)();
        let Ok(trackers) = lock(store).and_then(|s| s.list_trackers()) else {
            return 0;
        };
        let mut sent = 0;
        for t in trackers {
            let ready = lock(store).and_then(|s| {
                let waiting = s.tracker_not_before(t.id)?.is_some_and(|nb| nb > now);
                let due = !s.due_tracker_writes(t.id, now, 1)?.is_empty();
                Ok((!waiting && due).then(|| s.resolve_tracker_credential(t.id)))
            });
            let cred = match ready {
                Ok(Some(Ok(cred))) => cred,
                _ => continue,
            };
            if !runnable(&t.state) || (cred.is_none() && needs_credential(&t)) {
                continue;
            }
            let Ok(provider) = provider_for(&t, cred, &self.net) else {
                continue;
            };
            if provider.caps().write {
                sent += super::write_back::drain(&t, provider.as_ref(), store, now)
                    .await
                    .sent;
            }
        }
        sent
    }

    /// One tracker's pass; failures are recorded on the tracker, never
    /// returned: one bad tracker must not stop the others.
    pub async fn sync_tracker(&self, t: &TrackerRow, store: &Mutex<Store>) -> TrackerPass {
        let mut pass = TrackerPass {
            tracker_id: t.id,
            ..Default::default()
        };
        let now = (self.clock)();
        // The deadline lives on the row (`set_tracker_not_before`): that copy
        // is what a `lookup` honours, what survives a restart, and what a
        // successful `test_tracker` clears — so the row alone decides. The
        // copy kept here is the fallback for a row that cannot be read.
        let waiting = match lock(store).and_then(|s| s.tracker_not_before(t.id)) {
            Ok(on_row) => on_row.is_some_and(|nb| nb > now),
            Err(_) => self
                .not_before
                .lock()
                .ok()
                .and_then(|m| m.get(&t.id).copied())
                .is_some_and(|nb| nb > now),
        };
        if !runnable(&t.state) || waiting {
            pass.skipped = true;
            return pass;
        }
        let started = Instant::now();
        self.frames.store(0, Ordering::Relaxed);
        let result = self.run_tracker(t, store, now, &mut pass).await;
        let mut outcome: Option<String> = None;
        match result {
            Ok(()) => {
                if let Ok(mut m) = self.not_before.lock() {
                    m.remove(&t.id);
                }
                if let Ok(s) = self.lock(store) {
                    let _ = s.set_tracker_not_before(t.id, None);
                    // A view that could not be read is not the tracker's
                    // state, but it must not be silent: the view is frozen
                    // until someone fixes or removes it.
                    let changed = s
                        .set_tracker_state(
                            t.id,
                            "ok",
                            pass.failed_views.first().map(String::as_str),
                        )
                        .unwrap_or(false);
                    let first = s.set_tracker_synced(t.id, now).unwrap_or(false);
                    if changed || first {
                        let _ = s.emit_tracker(t.id);
                    }
                }
            }
            Err(e) => {
                pass.error = Some(e.explain());
                let deadline = match &e {
                    TrackerError::RateLimited { retry_after_secs } => {
                        let wait = retry_after_secs
                            .unwrap_or(DEFAULT_RETRY_SECS)
                            .min(MAX_RETRY_SECS);
                        Some(now.saturating_add(wait.saturating_add(jitter(wait)) as i64))
                    }
                    _ => None,
                };
                if let Some(d) = deadline {
                    if let Ok(mut m) = self.not_before.lock() {
                        m.insert(t.id, d);
                    }
                }
                tracing::warn!(tracker_id = t.id, result = ?e.state(), "tracker sync failed");
                if let Ok(s) = self.lock(store) {
                    if let Some(d) = deadline {
                        let _ = s.set_tracker_not_before(t.id, Some(d));
                    }
                    let _ = super::admin::record_failure(&s, t.id, &e);
                    // The error as stored: already masked of the tracker's
                    // own credential literals, not only by pattern.
                    outcome = s
                        .get_tracker(t.id)
                        .ok()
                        .flatten()
                        .and_then(|r| r.last_error);
                }
                outcome.get_or_insert_with(|| e.explain());
            }
        }
        let prev = self
            .metrics
            .lock()
            .ok()
            .and_then(|m| m.get(&t.id).cloned())
            .unwrap_or_default();
        let consecutive_failures = match outcome {
            None => 0,
            Some(_) => prev.consecutive_failures.saturating_add(1),
        };
        // Work graph M13.1: a pass that skipped items, ok or not.
        let consecutive_partial = if pass.failed == 0 {
            0
        } else {
            prev.consecutive_partial.saturating_add(1)
        };
        let m = SyncMetrics {
            tracker_id: t.id,
            consecutive_failures,
            items_failed: pass.failed as u64,
            consecutive_partial,
            last_item_error: (pass.failed > 0)
                .then(|| pass.last_item_error.as_deref().map(metric_error))
                .flatten(),
            passes_total: prev.passes_total.saturating_add(1),
            passes_failed_total: prev
                .passes_failed_total
                .saturating_add(u64::from(outcome.is_some())),
            items_failed_total: prev.items_failed_total.saturating_add(pass.failed as u64),
            last_pass_at: Some(now),
            duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            items_listed: pass.listed as u64,
            items_changed: (pass.changed + pass.unavailable) as u64,
            frames_emitted: self.frames.load(Ordering::Relaxed),
            last_error: outcome.as_deref().map(metric_error),
        };
        if let Ok(mut table) = self.metrics.lock() {
            table.insert(t.id, m);
        }
        if pass.failed > 0 {
            tracing::warn!(
                tracker_id = t.id,
                failed = pass.failed,
                "tracker sync: {} item(s) failed and were skipped this pass, retried next time",
                pass.failed
            );
        }
        pass
    }

    async fn run_tracker(
        &self,
        t: &TrackerRow,
        store: &Mutex<Store>,
        now: i64,
        pass: &mut TrackerPass,
    ) -> Result<(), TrackerError> {
        let (cred, views) = {
            let s = self
                .lock(store)
                .map_err(|e| TrackerError::Invalid(e.message))?;
            (
                s.resolve_tracker_credential(t.id)
                    .map_err(|e| TrackerError::Invalid(e.message))?,
                s.list_tracker_views(t.id)
                    .map_err(|e| TrackerError::Invalid(e.message))?,
            )
        };
        if cred.is_none() && needs_credential(t) {
            return Err(TrackerError::Unconfigured);
        }
        let provider = provider_for(t, cred, &self.net)?;
        let read = self
            .run_provider(t, provider.as_ref(), views, store, now, pass)
            .await;
        // Write-back (M13.4e): after a pass that worked, with the same
        // provider and credential. Its failures are per write, never the
        // pass's.
        if read.is_ok() && provider.caps().write {
            let r = super::write_back::drain(t, provider.as_ref(), store, now).await;
            if r != super::write_back::DrainReport::default() {
                tracing::debug!(tracker = t.id, ?r, "[write-back] drained");
            }
        }
        read
    }

    /// The pass proper, over the provider `run_tracker` built (tests hand
    /// in their own).
    ///
    /// Every batch (each view's listing, the linked-item refresh, the
    /// unbound-key fetch) tolerates its own per-item failures silently —
    /// see `store_items`'s doc comment — so a poison item in one view never
    /// stops the rest of the pass: later views, the linked-item refresh,
    /// the unbound-key fetch and the bind all still run. Only once, at the
    /// very end, does the pass decide whether it must fail *visibly*
    /// anyway: if nothing anywhere in it could be stored (`pass.seen == 0`)
    /// while at least one item did fail (`pass.failed > 0`), this returns
    /// `Err` — a systemic error every item hit, not one poison item among
    /// good ones — carrying `pass.last_item_error`, so the caller
    /// (`sync_tracker`) records it on the tracker row and does not advance
    /// `set_tracker_synced`, exactly as before per-item tolerance existed.
    async fn run_provider(
        &self,
        t: &TrackerRow,
        provider: &dyn TrackerProvider,
        views: Vec<crate::store::TrackerViewRow>,
        store: &Mutex<Store>,
        now: i64,
        pass: &mut TrackerPass,
    ) -> Result<(), TrackerError> {
        let incremental = provider.caps().incremental;
        // (id, updated) seen this pass: the overlap's repeats are dropped.
        let mut seen: HashSet<(String, Option<i64>)> = HashSet::new();

        // 1. views.
        for v in views.into_iter().filter(|v| v.enabled) {
            let last_full = self
                .last_full
                .lock()
                .ok()
                .and_then(|m| m.get(&(t.id, v.view_id.clone())).copied());
            let full =
                v.watermark.is_none() || last_full.is_none_or(|at| now - at >= FULL_EVERY_SECS);
            let def = ViewDef {
                id: v.view_id.clone(),
                label: v.label.clone(),
                query: v.query.clone(),
            };
            let listed = read_view(
                provider,
                &def,
                incremental,
                full,
                v.watermark,
                v.sync_mark.as_deref(),
            )
            .await;
            let (items, full, whole, mark) = match listed {
                Ok(r) => (r.items, r.full, r.whole, r.mark),
                Err(TrackerError::Forbidden(_)) => {
                    // C28 / plan: a 403 on one view disables that view only.
                    if let Ok(s) = self.lock(store) {
                        if s.set_tracker_view_enabled(t.id, &v.view_id, false)
                            .unwrap_or(false)
                        {
                            let _ = s.emit_tracker(t.id);
                        }
                    }
                    pass.disabled_views.push(v.view_id.clone());
                    continue;
                }
                Err(e) if e.state().is_some() => return Err(e),
                Err(e) => {
                    tracing::warn!(tracker_id = t.id, view = %v.view_id, "view listing failed: {}", e.explain());
                    pass.failed_views.push(format!(
                        "view {} could not be read: {}",
                        v.label,
                        e.explain()
                    ));
                    continue;
                }
            };
            pass.listed += items.len();
            let newest = items.iter().filter_map(|i| i.updated).max();
            let ids: Vec<String> = items.iter().map(|i| i.external_id.clone()).collect();
            let failed = self.store_items(t.id, items, store, &mut seen, pass)?;
            if failed > 0 {
                // Which view to look in (M13.1): the store's own line names
                // the item, this one the listing it came from.
                tracing::warn!(tracker_id = t.id, view = %v.view_id, failed, "[work] tracker sync: view skipped item(s); its watermark waits");
            }
            // The token and the watermark move only once EVERY item they
            // stand for is safely stored: a batch with a per-item failure
            // leaves them where they are, so the next pass re-reads the
            // poison item too (the good ones re-upsert as harmless no-ops),
            // and this pass does not count as this view's whole listing
            // either — a later pass must still try a full one.
            if let Ok(s) = self.lock(store) {
                if failed == 0 {
                    if let Some(m) = mark.filter(|m| Some(m.as_str()) != v.sync_mark.as_deref()) {
                        let _ = s.set_tracker_view_mark(t.id, &v.view_id, Some(&m));
                    }
                    if let Some(w) = newest {
                        let _ = s.set_tracker_view_watermark(t.id, &v.view_id, w);
                    }
                }
                // Favourite filters and containers (Asana projects) keep
                // their membership: nothing local can evaluate them. This
                // only touches items already committed (a poison item that
                // never made it into `work_items` has no row to mark), so a
                // batch failure elsewhere in the listing does not stop the
                // good items' membership from being recorded now.
                if v.view_id.starts_with("filter:") || v.view_id.starts_with("project:") {
                    // Membership is replaced only by a listing that reached
                    // its end; a cut one adds what it read and removes none.
                    let _ = s.set_view_members(t.id, &v.view_id, &ids, whole);
                }
            }
            if full && failed == 0 {
                if let Ok(mut m) = self.last_full.lock() {
                    m.insert((t.id, v.view_id.clone()), now);
                }
            }
        }

        // 2. linked items, by id; and the open items cached as mine that no
        // listing has returned for two whole-listing periods (w16-1): they
        // left every view (reassigned, completed elsewhere), and only a
        // read by id can say so.
        let linked = {
            let s = self
                .lock(store)
                .map_err(|e| TrackerError::Invalid(e.message))?;
            let mut ids = s
                .linked_tracker_item_ids(t.id, LINKED_MAX)
                .map_err(|e| TrackerError::Invalid(e.message))?;
            if let Some(me) = t.config.account_id.as_deref() {
                let stale = s
                    .stale_assigned_item_ids(
                        t.id,
                        me,
                        crate::store::now_unix() - 2 * FULL_EVERY_SECS,
                        STALE_MINE_MAX,
                    )
                    .map_err(|e| TrackerError::Invalid(e.message))?;
                for id in stale {
                    if !ids.contains(&id) {
                        ids.push(id);
                    }
                }
            }
            ids
        };
        if !linked.is_empty() {
            let refs: Vec<ItemRef> = linked.into_iter().map(ItemRef::Id).collect();
            let fetched = provider.fetch(&refs).await?;
            pass.listed += fetched
                .iter()
                .filter(|f| matches!(f, Fetched::Found(_)))
                .count();
            self.store_fetched(t.id, fetched, store, &mut seen, pass)?;
        }

        // 3. bare keys typed before the tracker was connected, by key.
        let unbound: Vec<String> = {
            let s = self
                .lock(store)
                .map_err(|e| TrackerError::Invalid(e.message))?;
            let keys = s
                .unbound_ref_keys(t.id, UNBOUND_MAX * 2)
                .map_err(|e| TrackerError::Invalid(e.message))?;
            let unknown = self.unknown_keys.lock().ok();
            keys.into_iter()
                .filter(|k| {
                    unknown
                        .as_ref()
                        .and_then(|m| m.get(&(t.id, k.clone())))
                        .is_none_or(|until| *until <= now)
                })
                .take(UNBOUND_MAX)
                .collect()
        };
        if !unbound.is_empty() {
            let refs: Vec<ItemRef> = unbound.iter().map(|k| ItemRef::parse(k)).collect();
            let fetched = provider.fetch(&refs).await?;
            pass.listed += fetched
                .iter()
                .filter(|f| matches!(f, Fetched::Found(_)))
                .count();
            let mut found = Vec::new();
            for f in fetched {
                match f {
                    Fetched::Found(s) => found.push(Fetched::Found(s)),
                    Fetched::Unavailable { reference, .. } => {
                        // Not an item fleet has: nothing to mark, only
                        // remember not to ask again soon.
                        if let Ok(mut m) = self.unknown_keys.lock() {
                            m.insert((t.id, reference), now + NEGATIVE_TTL_SECS);
                        }
                    }
                }
            }
            self.store_fetched(t.id, found, store, &mut seen, pass)?;
        }

        // 5. bind.
        let s = self
            .lock(store)
            .map_err(|e| TrackerError::Invalid(e.message))?;
        let bound = s
            .bind_tracker_refs(t.id)
            .map_err(|e| TrackerError::Invalid(e.message))?;
        pass.bound_sessions = bound.len();
        // A key that became known late re-resolves its sessions (work graph
        // M4.3); only the sessions this bind touched.
        for sid in bound {
            if let Err(e) = crate::service::work::detect::resolve_session(&s, sid) {
                tracing::debug!(error = %e.message, "[work] resolve after bind failed");
            }
            // A person's bare-key link that now names an item: its PR may
            // already be open (M13.4e).
            if let Err(e) = super::write_back::on_session_pr(&s, sid) {
                tracing::debug!(error = %e.message, "[write-back] not queued after bind");
            }
        }
        // The pass-wide visibility rule (see this method's doc comment):
        // every batch above already tolerated its own per-item failures, so
        // this is the one place that still fails the pass when NOTHING in
        // it — no view, no linked item, no unbound key — could be stored.
        if pass.seen == 0 && pass.failed > 0 {
            return Err(TrackerError::Invalid(
                pass.last_item_error
                    .clone()
                    .unwrap_or_else(|| "every item this pass tried to store failed".to_string()),
            ));
        }
        Ok(())
    }

    fn store_fetched(
        &self,
        tracker_id: i64,
        fetched: Vec<Fetched>,
        store: &Mutex<Store>,
        seen: &mut HashSet<(String, Option<i64>)>,
        pass: &mut TrackerPass,
    ) -> Result<usize, TrackerError> {
        let mut found = Vec::new();
        for f in fetched {
            match f {
                Fetched::Found(s) => found.push(*s),
                Fetched::Unavailable { reference, reason } => {
                    let s = self
                        .lock(store)
                        .map_err(|e| TrackerError::Invalid(e.message))?;
                    if s.mark_tracker_item_unavailable(tracker_id, &reference, &reason)
                        .map_err(|e| TrackerError::Invalid(e.message))?
                    {
                        pass.unavailable += 1;
                    }
                }
            }
        }
        self.store_items(tracker_id, found, store, seen, pass)
    }

    /// One batch's items, one transaction: every upsert commits together
    /// (an unchanged item's `fetched_at` touch is deferred to a single
    /// batched `UPDATE … WHERE id IN (…)` after the loop instead of one
    /// `UPDATE` each) — but a per-item SQL failure (a constraint, a hostile
    /// trigger) no longer aborts the whole batch: `Store::upsert_tracker_item_or_skip`
    /// runs the upsert and its status-change journal row in their own
    /// nested `SAVEPOINT`, rolling back only that item on a per-item
    /// failure, [`ItemUpsertOutcome::Skipped`]. Such an item is not counted
    /// in `pass.seen` / `pass.changed` (it is counted in `pass.failed`, and
    /// its error kept in `pass.last_item_error`), and is dropped from `seen`
    /// again so a later occurrence in the same pass (a linked-item refresh
    /// after a view listing, say) may retry it.
    ///
    /// **Never returns `Err` for a per-item failure, however many items in
    /// this batch fail** — not even every one of them: a batch is scoped to
    /// one view's listing (or one linked/unbound-key fetch), and an
    /// incremental listing often answers with exactly one changed item, so
    /// treating "this one batch's only item failed" as a whole-tracker
    /// failure would abort the rest of the pass (later views, the
    /// linked-item refresh, the unbound-key fetch, the bind) on the very
    /// poison item this task exists to route around, stalling the pass on
    /// it every time — the same stall as before per-item tolerance existed.
    /// Whether *the pass as a whole* still needs to fail visibly (nothing
    /// anywhere in it could be stored) is decided once, at the end of
    /// `run_provider`, from the pass-wide `pass.seen` / `pass.failed`
    /// totals every batch call contributes to — see its doc comment.
    ///
    /// The only `Err` this returns is a lost outer transaction
    /// (`Store::ensure_in_tx`, inside `upsert_tracker_item_or_skip`): the
    /// whole batch aborts exactly as before per-item tolerance existed,
    /// nothing of it persists.
    ///
    /// Returns how many items in THIS batch failed, for the caller (the
    /// view loop in `run_provider`) to gate the view's watermark / sync
    /// mark / whole-listing bookkeeping on: those only move once every item
    /// they stand for is safely stored.
    fn store_items(
        &self,
        tracker_id: i64,
        items: Vec<WorkItemSnapshot>,
        store: &Mutex<Store>,
        seen: &mut HashSet<(String, Option<i64>)>,
        pass: &mut TrackerPass,
    ) -> Result<usize, TrackerError> {
        let s = self
            .lock(store)
            .map_err(|e| TrackerError::Invalid(e.message))?;
        let mut failed = 0usize;
        s.atomically(|s| {
            let mut unchanged_ids = Vec::new();
            for item in items {
                let key = (item.external_id.clone(), item.updated);
                if !seen.insert(key.clone()) {
                    continue;
                }
                match s.upsert_tracker_item_or_skip(tracker_id, &to_write(item))? {
                    ItemUpsertOutcome::Stored(out) => {
                        pass.seen += 1;
                        if out.changed {
                            pass.changed += 1;
                        } else {
                            unchanged_ids.push(out.id);
                        }
                    }
                    ItemUpsertOutcome::Skipped(msg) => {
                        // `upsert_tracker_item_or_skip` already warned with
                        // the tracker id, external id and the error.
                        failed += 1;
                        pass.last_item_error = Some(msg);
                        seen.remove(&key);
                    }
                }
            }
            s.touch_tracker_items_fetched_at(&unchanged_ids)
        })
        .map_err(|e| TrackerError::Invalid(e.message))?;
        pass.failed += failed;
        Ok(failed)
    }
}

/// One view's items for this pass: `(items, listed whole, new sync mark)`.
///
/// * A watermark provider lists whole, or from `watermark - OVERLAP_SECS`.
/// * A sync-token provider lists whole when `full` (and asks for a first
///   token when it has none); otherwise it reads the changes since its
///   token, and an expired token (Asana: 412 after about a day) turns into
///   one whole listing plus the fresh token the tracker handed back.
async fn read_view(
    p: &dyn TrackerProvider,
    def: &ViewDef,
    incremental: Incremental,
    full: bool,
    watermark: Option<i64>,
    mark: Option<&str>,
) -> Result<ViewRead, TrackerError> {
    let read = |(items, complete): (Vec<WorkItemSnapshot>, bool), full, mark| ViewRead {
        items,
        full,
        whole: full && complete,
        mark,
    };
    match incremental {
        Incremental::SyncToken if !full && mark.is_some() => {
            let ch = p.changes(def, mark).await?;
            if !ch.expired {
                return Ok(read((ch.items, true), false, ch.mark));
            }
            let listed = list_all_complete(p, def, None).await?;
            Ok(read(listed, true, ch.mark))
        }
        Incremental::SyncToken => {
            let listed = list_all_complete(p, def, None).await?;
            let fresh = if mark.is_none() {
                // The token names "now": taken after the listing, a change
                // in between is read twice (deduped), never missed.
                p.changes(def, None).await.ok().and_then(|c| c.mark)
            } else {
                None
            };
            Ok(read(listed, true, fresh))
        }
        Incremental::None => Ok(read(list_all_complete(p, def, None).await?, true, None)),
        Incremental::Watermark => {
            let since = if full {
                None
            } else {
                watermark.map(|w| w - OVERLAP_SECS)
            };
            Ok(read(list_all_complete(p, def, since).await?, full, None))
        }
    }
}

/// What [`read_view`] read.
struct ViewRead {
    items: Vec<WorkItemSnapshot>,
    /// The view was listed from its start (not only what changed).
    full: bool,
    /// ... and to its end: the items are the view's whole membership. A
    /// listing cut at the page cap is `full` and not `whole` (w16-4).
    whole: bool,
    mark: Option<String>,
}

/// Longest title a tracker item keeps (a person's own titles are held to
/// `WORK_TITLE_MAX_CHARS`; a tracker's get a little more).
pub const TITLE_MAX_CHARS: usize = 300;
/// Longest status name, kind, resolution, iteration, assignee, container
/// or alias.
pub const FIELD_MAX_CHARS: usize = 100;
/// Longest key.
pub const KEY_MAX_CHARS: usize = 64;
/// Longest external id (and parent id) and URL.
pub const ID_MAX_CHARS: usize = 200;
pub const URL_MAX_CHARS: usize = 2048;
/// Most aliases, containers or assignees kept.
pub const LIST_MAX: usize = 16;

fn cap(s: String, max: usize) -> String {
    if s.chars().count() <= max {
        s
    } else {
        s.chars().take(max).collect()
    }
}

fn cap_list(v: Vec<String>, max: usize) -> Vec<String> {
    v.into_iter().take(LIST_MAX).map(|s| cap(s, max)).collect()
}

/// A key is dropped, never cut: a truncated key is a well-formed, reachable
/// key that can be another item's (a GitHub `owner/repo#123` cut to
/// `…#12`), while one over `KEY_MAX_CHARS` was unreachable by key anyway
/// (`WORK_REF_MAX_CHARS`).
fn key_or_drop(k: String) -> Option<String> {
    (k.chars().count() <= KEY_MAX_CHARS).then_some(k)
}

/// A provider snapshot → the store's write shape. The one place every
/// snapshot passes (the sync's and `fetch_one`'s) before it is stored, so
/// every field is bounded here: the tracker — or a host forging its
/// answer — controls these strings, and each one rides in every linked
/// session's row, row event and `GET /events` frame.
pub fn to_write(s: WorkItemSnapshot) -> TrackerItemWrite {
    // The estimate and its unit travel together: no positive number or a
    // unit fleet does not know drops both.
    let estimate = s.estimate.and_then(|e| {
        crate::store::ESTIMATE_UNITS
            .into_iter()
            .find(|u| s.estimate_unit.as_deref() == Some(*u))
            .map(|u| (e, u))
    });
    TrackerItemWrite {
        external_id: cap(s.external_id, ID_MAX_CHARS),
        key: s.key.and_then(key_or_drop),
        aliases: s
            .aliases
            .into_iter()
            .filter_map(key_or_drop)
            .take(LIST_MAX)
            .collect(),
        title: cap(s.title, TITLE_MAX_CHARS),
        url: s.url.map(|u| cap(u, URL_MAX_CHARS)),
        kind: s.kind.map(|k| cap(k, FIELD_MAX_CHARS)),
        hierarchy_level: s.hierarchy_level,
        status_name: cap(s.status.name, FIELD_MAX_CHARS),
        status_category: s.status.category,
        resolution: s.status.resolution.map(|r| cap(r, FIELD_MAX_CHARS)),
        parent_external_id: s.parent_external_id.map(|p| cap(p, ID_MAX_CHARS)),
        containers: cap_list(s.containers, FIELD_MAX_CHARS),
        assignees: cap_list(s.assignees, FIELD_MAX_CHARS),
        assignee_id: s.assignee_id.map(|a| cap(a, ID_MAX_CHARS)),
        iteration: s.iteration.map(|i| cap(i, FIELD_MAX_CHARS)),
        iteration_active: s.iteration_active,
        versions: cap_list(s.versions, FIELD_MAX_CHARS),
        due_at: s
            .due_at
            .filter(|d| crate::store::parse_due_date(d).is_some()),
        priority: s
            .priority
            .filter(|p| crate::store::PRIORITIES.contains(&p.as_str())),
        labels: crate::store::tidy_labels(s.labels)
            .into_iter()
            .map(|l| cap(l, FIELD_MAX_CHARS))
            .collect(),
        estimate: estimate.map(|(e, _)| e),
        estimate_unit: estimate.map(|(_, u)| u.to_string()),
        updated_ext: s.updated,
        description: s.description,
        description_chars: s.description_chars,
    }
}

/// Fetch one item live (a `lookup` that missed the cache) and cache it.
/// `Ok(None)` when the tracker does not know it.
pub async fn fetch_one(
    t: &TrackerRow,
    reference: ItemRef,
    store: &Mutex<Store>,
    net: &TrackerNet,
) -> Result<Option<i64>, TrackerError> {
    let cred = {
        let s = lock(store).map_err(|e| TrackerError::Invalid(e.message))?;
        s.resolve_tracker_credential(t.id)
            .map_err(|e| TrackerError::Invalid(e.message))?
    };
    if cred.is_none() && needs_credential(t) {
        return Err(TrackerError::Unconfigured);
    }
    let provider: Box<dyn TrackerProvider> = provider_for(t, cred, net)?;
    let got = provider.fetch(std::slice::from_ref(&reference)).await?;
    let s = lock(store).map_err(|e| TrackerError::Invalid(e.message))?;
    for f in got {
        if let Fetched::Found(item) = f {
            let out = s
                .upsert_tracker_item(t.id, &to_write(*item))
                .map_err(|e| TrackerError::Invalid(e.message))?;
            let _ = s.bind_tracker_refs(t.id);
            return Ok(Some(out.id));
        }
    }
    Ok(None)
}

/// `work.sync_interval_secs`, parsed; `None` when `0` (off).
pub fn interval(store: &Mutex<Store>) -> Option<Duration> {
    let raw = lock(store).ok().and_then(|s| {
        s.get_setting(crate::service::settings::WORK_SYNC_INTERVAL_SECS)
            .ok()
            .flatten()
    });
    interval_of(raw.as_deref())
}

/// [`interval`] read on a store the caller holds.
pub fn interval_in(s: &Store) -> Option<Duration> {
    let raw = s
        .get_setting(crate::service::settings::WORK_SYNC_INTERVAL_SECS)
        .ok()
        .flatten();
    interval_of(raw.as_deref())
}

fn interval_of(raw: Option<&str>) -> Option<Duration> {
    let secs =
        crate::service::settings::resolve(crate::service::settings::WORK_SYNC_INTERVAL_SECS, raw)
            .parse::<u64>()
            .unwrap_or(DEFAULT_INTERVAL_SECS);
    (secs > 0).then(|| Duration::from_secs(secs.max(60)))
}

/// Spawn the tick. `None` (nothing spawned) when the interval is `0`. The
/// token is observed between passes only, like the reconcile tick's.
/// Whether this process runs the tracker sync: [`SYNC_UNKNOWN`] until
/// [`spawn_tracker_sync`] decided (a process that never runs it, a test),
/// then [`SYNC_RUNNING`] or [`SYNC_OFF`]. The setting is read once, at
/// start (`Restart::App`), so a write's check reads this, not the live
/// setting (review 23b w02-8).
static SYNC_STATE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(SYNC_UNKNOWN);
pub(crate) const SYNC_UNKNOWN: u8 = 0;
pub(crate) const SYNC_RUNNING: u8 = 1;
pub(crate) const SYNC_OFF: u8 = 2;

/// [`SYNC_STATE`] now.
pub(crate) fn sync_state() -> u8 {
    SYNC_STATE.load(std::sync::atomic::Ordering::Relaxed)
}

fn set_sync_state(state: u8) {
    SYNC_STATE.store(state, std::sync::atomic::Ordering::Relaxed);
}

pub fn spawn_tracker_sync(
    store: Arc<Mutex<Store>>,
    net: TrackerNet,
    token: CancellationToken,
) -> Option<tokio::task::JoinHandle<()>> {
    let Some(period) = interval(&store) else {
        tracing::info!("tracker sync disabled (work.sync_interval_secs=0)");
        set_sync_state(SYNC_OFF);
        return None;
    };
    set_sync_state(SYNC_RUNNING);
    tracing::info!("tracker sync every {}s", period.as_secs());
    let sync = Arc::new(TrackerSync::new(net).with_metrics(process_metrics()));
    // J3 (docs/decisions.md): after a clean pass, an Asana tracker's
    // sections may be put to the decision model — gated (off by default),
    // at most daily, in a task of its own; it never touches the pass.
    let status_map = crate::service::decide::status_map::StatusMapTrigger::new(
        crate::service::decide::DecideCtx::jev(Arc::clone(&store)),
    );
    Some(crate::rt::spawn(async move {
        let mut ticker = tokio::time::interval(period);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                _ = token.cancelled() => break,
                _ = ticker.tick() => {}
                // A write was just queued (a comment to post): drain the
                // outbox now, not at the next pass.
                _ = super::write_back::nudged() => {
                    // A panic is logged; the next pass drains the rest.
                    let drained = crate::service::loops::caught(
                        "[write-back] draining the outbox",
                        sync.drain_writes(&store),
                    );
                    if let Ok(n @ 1..) = drained.await {
                        tracing::debug!(sent = n, "[write-back] drained on nudge");
                    }
                    continue;
                }
            }
            if !crate::service::loops::gate("trackers", &store, Some(period)) {
                continue;
            }
            // A pass that panics (a tracker's reply this code did not expect)
            // is caught and reported, and the loop goes on: uncaught, it ended
            // the task and tracker sync stopped for good while the hub stayed
            // up, the reconcile tick's old failure (`run_cancellable_tick`).
            let outcome = crate::service::loops::caught("the sync pass", async {
                if let Some(passes) = sync.run_pass(&store).await {
                    let _ = status_map.after_pass(&passes);
                }
            })
            .await;
            crate::service::loops::report("trackers", outcome, Some(period));
        }
        set_sync_state(SYNC_OFF);
    }))
}

#[cfg(test)]
#[path = "tests_sync.rs"]
mod tests;

#[cfg(test)]
mod tests_ring_pressure;
