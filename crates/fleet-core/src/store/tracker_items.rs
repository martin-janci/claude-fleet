//! Tracker items in `work_items` (work graph M3.3): what a sync writes.
//!
//! * **Identity is `(tracker_id, external_id)`** (C24). The key is an
//!   attribute; a key that changes adds the old one to `aliases`, so a moved
//!   issue keeps every link and every retro-bind.
//! * **Missing is not gone** (C25): [`Store::mark_tracker_item_unavailable`]
//!   stamps `unavailable_at` and a reason; nothing is deleted because of a
//!   tracker's answer, and a later sighting clears the stamp.
//! * **Events only on a real change.** [`Store::upsert_tracker_item`]
//!   compares the normalised row it would write with the one stored and
//!   reports whether anything a reader sees moved; a pass that finds the
//!   same tickets writes only `fetched_at` and emits nothing (the replay
//!   ring's 512 slots are for changes).
//! * **Retro-binding** ([`Store::bind_tracker_refs`]): a bare `ref_key` link
//!   whose prefix belongs to exactly one tracker, and which that tracker now
//!   has an item for (by key or alias), gets `item_id`; `ref_key` stays for
//!   history. A prefix two trackers claim is never bound (C28 / §0.3).
//!   A person's Work view placement on the bare `ref:<key>` task moves to
//!   the `item:<id>` it became, and placements whose task is gone are
//!   swept ([`Store::sweep_orphan_placements`]).

use super::work::{map_item, ITEM_COLUMNS, ITEM_COLUMN_COUNT};
use super::{now_unix, Store, WorkItemRow};
use crate::events::EventBus as _;
use crate::ipc_error::{codes, IpcError};
use rusqlite::OptionalExtension;
use std::collections::BTreeSet;

/// Most ids one `UPDATE … WHERE id IN (…)` carries in
/// [`Store::touch_tracker_items_fetched_at`], well under SQLite's default
/// `SQLITE_LIMIT_VARIABLE_NUMBER` (32766 on the bundled build).
const FETCHED_AT_TOUCH_CHUNK: usize = 500;

/// One tracker item as a provider normalised it, ready to store.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrackerItemWrite {
    pub external_id: String,
    pub key: Option<String>,
    pub aliases: Vec<String>,
    pub title: String,
    pub url: Option<String>,
    pub kind: Option<String>,
    pub hierarchy_level: Option<i64>,
    pub status_name: String,
    /// todo | in_progress | done.
    pub status_category: String,
    pub resolution: Option<String>,
    pub parent_external_id: Option<String>,
    pub containers: Vec<String>,
    pub assignees: Vec<String>,
    pub assignee_id: Option<String>,
    pub iteration: Option<String>,
    pub iteration_active: bool,
    /// Release-like containers the item is planned into (Jira
    /// `fixVersions`, a GitHub milestone, a Linear project milestone).
    pub versions: Vec<String>,
    /// `YYYY-MM-DD` (migration 154).
    pub due_at: Option<String>,
    /// `urgent | high | medium | low`, normalised by the adapter
    /// (migration 171).
    pub priority: Option<String>,
    /// The tracker's labels, tidied ([`super::tidy_labels`]).
    pub labels: Vec<String>,
    /// The estimate, in `estimate_unit` (`points | hours`); the unit is set
    /// exactly when the estimate is.
    pub estimate: Option<super::Estimate>,
    pub estimate_unit: Option<String>,
    pub updated_ext: Option<i64>,
    pub description: Option<String>,
    pub description_chars: Option<i64>,
}

/// What an upsert did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpsertOutcome {
    pub id: i64,
    /// Anything a reader sees changed (a new item counts).
    pub changed: bool,
    /// `(from, to)` status names, when the status moved on an existing item.
    pub status_change: Option<(String, String)>,
}

/// What [`Store::upsert_tracker_item_or_skip`] did for one item of a sync
/// batch.
#[derive(Debug)]
pub(crate) enum ItemUpsertOutcome {
    /// The item's upsert (and status-change journal row, if any) committed.
    Stored(UpsertOutcome),
    /// A per-item failure was tolerated: its `SAVEPOINT` rolled back and
    /// nothing of it persists. Carries the failed statement's error
    /// message, for a caller that must tell a genuine per-item failure
    /// (some items still stored) from every item in a non-empty batch
    /// failing (a systemic error), which it must not silently swallow.
    Skipped(String),
}

/// `meta` JSON: the parts of a tracker item only fleet's own reads use.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ItemMeta {
    /// The first 2k characters of the description (third-party text).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The description's length at the tracker, before the 2k cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description_chars: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignee_id: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub iteration_active: bool,
    /// The tracker's versions this item is planned into (design 2026-09-28
    /// §4): what bucket adoption matches a release's ref against.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub versions: Vec<String>,
    /// Favourite-filter views this item was last seen in (`filter:<id>`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub views: Vec<String>,
}

impl ItemMeta {
    pub fn parse(raw: Option<&str>) -> ItemMeta {
        raw.and_then(|m| serde_json::from_str(m).ok())
            .unwrap_or_default()
    }
}

fn json_list(v: &[String]) -> Option<String> {
    if v.is_empty() {
        None
    } else {
        serde_json::to_string(v).ok()
    }
}

/// The columns a reader sees, in comparison form.
#[derive(Debug, PartialEq, Eq)]
struct Visible {
    key: Option<String>,
    aliases: Option<String>,
    title: String,
    url: Option<String>,
    kind: Option<String>,
    hierarchy_level: Option<i64>,
    status_name: Option<String>,
    status_category: String,
    resolution: Option<String>,
    parent_id: Option<i64>,
    containers: Option<String>,
    assignees: Option<String>,
    iteration: Option<String>,
    updated_ext: Option<i64>,
    unavailable: bool,
    meta: Option<String>,
    due_at: Option<String>,
    priority: Option<String>,
    labels: Option<String>,
    estimate: Option<super::Estimate>,
    estimate_unit: Option<String>,
}

impl Visible {
    /// What a session row's `work_suggested` summary reads of the item
    /// (`SESSION_COLUMNS` in `rows.rs`): key, title, status and url. The
    /// tracker (for `org_id`) never changes on an update.
    fn suggested_view(
        &self,
    ) -> (
        &Option<String>,
        &str,
        &Option<String>,
        &str,
        &Option<String>,
    ) {
        (
            &self.key,
            &self.title,
            &self.status_name,
            &self.status_category,
            &self.url,
        )
    }

    /// Which parts of a session row a change from `self` to `after` moves.
    fn session_change(&self, after: &Visible) -> SessionChange {
        let suggested = self.suggested_view() != after.suggested_view();
        SessionChange {
            // `work` reads the same plus whether the item is unavailable.
            primary: suggested || self.unavailable != after.unavailable,
            suggested,
            // `work_rejected` lists keys only.
            rejected: self.key != after.key,
        }
    }
}

/// The parts of a session row a tracker item change moves (see
/// `SESSION_COLUMNS` in `rows.rs`): `work` (the primary link), `work_suggested`
/// (the top suggestion) and `work_rejected` (keys).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct SessionChange {
    pub(super) primary: bool,
    pub(super) suggested: bool,
    pub(super) rejected: bool,
}

impl SessionChange {
    pub(super) const ALL: SessionChange = SessionChange {
        primary: true,
        suggested: true,
        rejected: true,
    };

    fn any(self) -> bool {
        self.primary || self.suggested || self.rejected
    }
}

/// The trackers that may answer `key` (M6): a GitHub `owner/repo#n` (or an
/// enterprise `host/owner/repo#n`, M11.4) the GitHub trackers of that
/// instance whose scope covers the repository; an `asana:<gid>` every
/// Asana tracker (the gid is global, the tracker that has it answers); a
/// ticket key the trackers that own its prefix (Jira projects, Linear
/// teams).
pub fn tracker_claims(trackers: &[super::TrackerRow], key: &str) -> Vec<i64> {
    let key = key.trim();
    if let Some((repo, _)) = super::work::github_ref(key) {
        let repo = repo.to_ascii_lowercase();
        return trackers
            .iter()
            .filter(|t| t.provider == "github" && github_covers(t, &repo))
            .map(|t| t.id)
            .collect();
    }
    if key.starts_with("asana:") {
        return trackers
            .iter()
            .filter(|t| t.provider == "asana")
            .map(|t| t.id)
            .collect();
    }
    let Some((prefix, _)) = key.split_once('-') else {
        return Vec::new();
    };
    trackers
        .iter()
        .filter(|t| {
            t.config
                .key_prefixes
                .iter()
                .any(|p| p.eq_ignore_ascii_case(prefix))
        })
        .map(|t| t.id)
        .collect()
}

/// A GitHub tracker's scope covers `repo` (`owner/repo` on github.com, or
/// `host/owner/repo` on an enterprise instance, lower case): the same
/// instance as the tracker's site (M11.4), then its `settings.repos` when
/// set, else the site's owner, else everything on that instance.
pub fn github_covers(t: &super::TrackerRow, repo: &str) -> bool {
    let Some((site_host, site_owner)) = super::trackers::github_site(&t.site_url) else {
        return false;
    };
    let Some((host, repo)) = super::work::split_github_repo(repo) else {
        return false;
    };
    let same_instance = match (site_host.as_deref(), host) {
        (None, None) => true,
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        _ => false,
    };
    if !same_instance {
        return false;
    }
    if !t.settings.repos.is_empty() {
        return t
            .settings
            .repos
            .iter()
            .any(|r| r.eq_ignore_ascii_case(repo));
    }
    match site_owner {
        Some(owner) => repo
            .split_once('/')
            .is_some_and(|(o, _)| o.eq_ignore_ascii_case(&owner)),
        None => true,
    }
}

/// `tracker_id` may answer `key`: it claims it, and — for a ticket key,
/// whose prefix is the only evidence — no other tracker does (C28 / §0.3: a
/// prefix two trackers claim is never bound). A GitHub or Asana reference
/// names its tracker by more than a prefix, so every claimant may ask.
fn may_answer(trackers: &[super::TrackerRow], tracker_id: i64, key: &str) -> bool {
    let claims = tracker_claims(trackers, key);
    let by_prefix = super::work::github_ref(key).is_none() && !key.starts_with("asana:");
    claims.contains(&tracker_id) && (!by_prefix || claims.len() == 1)
}

impl Store {
    fn tracker_item_id(&self, tracker_id: i64, external_id: &str) -> Result<Option<i64>, IpcError> {
        Ok(self
            .conn
            .query_row(
                "SELECT id FROM work_items WHERE tracker_id = ?1 AND external_id = ?2",
                rusqlite::params![tracker_id, external_id],
                |r| r.get(0),
            )
            .optional()?)
    }

    fn visible(&self, id: i64) -> Result<(Visible, ItemMeta), IpcError> {
        Ok(self.conn.query_row(
            "SELECT key, aliases, title, url, kind, hierarchy_level, status_name, status_category, \
                    resolution, parent_id, containers, assignees, iteration, updated_ext, \
                    unavailable_at IS NOT NULL, meta, due_at, priority, labels, estimate, \
                    estimate_unit \
             FROM work_items WHERE id = ?1",
            rusqlite::params![id],
            |r| {
                let meta: Option<String> = r.get(15)?;
                Ok((
                    Visible {
                        key: r.get(0)?,
                        aliases: r.get(1)?,
                        title: r.get(2)?,
                        url: r.get(3)?,
                        kind: r.get(4)?,
                        hierarchy_level: r.get(5)?,
                        status_name: r.get(6)?,
                        status_category: r.get(7)?,
                        resolution: r.get(8)?,
                        parent_id: r.get(9)?,
                        containers: r.get(10)?,
                        assignees: r.get(11)?,
                        iteration: r.get(12)?,
                        updated_ext: r.get(13)?,
                        unavailable: r.get(14)?,
                        meta: meta.clone(),
                        due_at: r.get(16)?,
                        priority: r.get(17)?,
                        labels: r.get(18)?,
                        estimate: r
                            .get::<_, Option<f64>>(19)?
                            .and_then(super::Estimate::new),
                        estimate_unit: r.get(20)?,
                    },
                    ItemMeta::parse(meta.as_deref()),
                ))
            },
        )?)
    }

    /// Insert or update one tracker item by `(tracker_id, external_id)`.
    /// Emits `work:item` (and `session:updated` for the live sessions whose
    /// primary work it is) only when something a reader sees changed. An
    /// unchanged item's `fetched_at` is touched right here.
    pub fn upsert_tracker_item(
        &self,
        tracker_id: i64,
        w: &TrackerItemWrite,
    ) -> Result<UpsertOutcome, IpcError> {
        self.upsert_tracker_item_impl(tracker_id, w, true)
    }

    /// Same as [`Store::upsert_tracker_item`] but for a caller batching many
    /// items in one transaction (the tracker sync tick's `store_items`): an
    /// unchanged item's `fetched_at` touch is NOT written here. The caller
    /// collects `id`s of the unchanged outcomes and applies one
    /// [`Store::touch_tracker_items_fetched_at`] after the loop instead of
    /// one `UPDATE` per item.
    pub fn upsert_tracker_item_batched(
        &self,
        tracker_id: i64,
        w: &TrackerItemWrite,
    ) -> Result<UpsertOutcome, IpcError> {
        self.upsert_tracker_item_impl(tracker_id, w, false)
    }

    /// Batch-touch `fetched_at` for tracker items that were re-fetched but
    /// did not change (paired with [`Store::upsert_tracker_item_batched`]):
    /// one `UPDATE … WHERE id IN (…)` per chunk of at most
    /// [`FETCHED_AT_TOUCH_CHUNK`] ids, instead of one `UPDATE` per item.
    /// `ids` may repeat or be empty; a repeat is harmless (still one row).
    pub fn touch_tracker_items_fetched_at(&self, ids: &[i64]) -> Result<(), IpcError> {
        if ids.is_empty() {
            return Ok(());
        }
        let now = now_unix();
        for chunk in ids.chunks(FETCHED_AT_TOUCH_CHUNK) {
            let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
            let sql = format!("UPDATE work_items SET fetched_at = ? WHERE id IN ({placeholders})");
            let mut params: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(chunk.len() + 1);
            params.push(&now);
            for id in chunk {
                params.push(id);
            }
            self.conn.execute(&sql, params.as_slice())?;
        }
        Ok(())
    }

    /// One item of a tracker sync batch: [`Store::upsert_tracker_item_batched`]
    /// and, when the status moved, its [`Store::journal_status_change`] row,
    /// together inside one `SAVEPOINT` ([`Store::in_savepoint`]) nested in
    /// the batch's own `Store::atomically`. A per-item SQL failure (a
    /// constraint, a hostile trigger, in either the upsert or the journal
    /// write after it) rolls back only this item — the upsert and the
    /// journal row together, so a journal failure no longer leaves an
    /// orphaned upsert — and reports [`ItemUpsertOutcome::Skipped`] for the
    /// caller to count as failed and let a later pass retry; any `work:item`
    /// / `session:updated` frame this item already queued while the batch's
    /// events are held ([`StoreBus::checkpoint`] / [`StoreBus::discard_since`])
    /// is discarded with it, so a rolled-back item never announces anything.
    /// A lost outer transaction ([`Store::ensure_in_tx`]) still propagates
    /// as `Err`: that is the batch-wide case the caller must abort on, not a
    /// per-item one.
    ///
    /// The journal key is the tracker's own key as it will be stored
    /// (`w.key`, already through `key_or_drop`/the length cap in
    /// `sync::to_write`), not necessarily the provider's raw key — an
    /// over-long raw key that `to_write` drops journals as a bare "item"
    /// instead, matching what the stored row actually shows.
    ///
    /// Must run inside [`Store::atomically`] (debug-asserted): this
    /// method's rollback path assumes the bus is already holding events on
    /// behalf of an enclosing `atomically`, so it has something to
    /// [`StoreBus::discard_since`]. Called standalone (autocommit), a
    /// savepoint failure's already-emitted event would have been delivered
    /// immediately — nothing held to take back — so a rolled-back item
    /// would still announce the write it just undid.
    pub(crate) fn upsert_tracker_item_or_skip(
        &self,
        tracker_id: i64,
        w: &TrackerItemWrite,
    ) -> Result<ItemUpsertOutcome, IpcError> {
        debug_assert!(
            self.bus.is_holding(),
            "upsert_tracker_item_or_skip must run inside Store::atomically"
        );
        let mark = self.bus.checkpoint();
        match self.in_savepoint("sync_item", |_| -> Result<UpsertOutcome, IpcError> {
            let out = self.upsert_tracker_item_batched(tracker_id, w)?;
            if let Some((from, to)) = &out.status_change {
                self.journal_status_change(out.id, w.key.as_deref(), from, to)?;
            }
            Ok(out)
        }) {
            Ok(out) => Ok(ItemUpsertOutcome::Stored(out)),
            Err(e) => {
                self.bus.discard_since(mark);
                self.ensure_in_tx()?;
                tracing::warn!(
                    tracker_id,
                    external_id = %w.external_id,
                    error = %e,
                    "[work] tracker sync: item failed; rolled back, retried next pass"
                );
                Ok(ItemUpsertOutcome::Skipped(e.to_string()))
            }
        }
    }

    fn upsert_tracker_item_impl(
        &self,
        tracker_id: i64,
        w: &TrackerItemWrite,
        touch_unchanged: bool,
    ) -> Result<UpsertOutcome, IpcError> {
        if w.external_id.is_empty() {
            return Err(IpcError::new(
                codes::E_INVALID,
                "a tracker item needs an id",
            ));
        }
        let now = now_unix();
        let key = w.key.as_deref().map(super::work::canonical_key);
        let parent_id = match &w.parent_external_id {
            Some(p) => self.tracker_item_id(tracker_id, p)?,
            None => None,
        };
        let existing = self.tracker_item_id(tracker_id, &w.external_id)?;
        let before = existing.map(|id| self.visible(id)).transpose()?;

        // Aliases: the provider's, every one already known, and the old key
        // when the key moved (C24). Never the current key itself.
        let mut aliases: BTreeSet<String> = w
            .aliases
            .iter()
            .map(|a| super::work::canonical_key(a))
            .collect();
        if let Some((v, _)) = &before {
            if let Some(old) = &v.aliases {
                aliases.extend(serde_json::from_str::<Vec<String>>(old).unwrap_or_default());
            }
            if let Some(old_key) = &v.key {
                aliases.insert(old_key.clone());
            }
        }
        if let Some(k) = &key {
            aliases.remove(k);
        }
        let aliases: Vec<String> = aliases.into_iter().collect();
        let mut meta = before.as_ref().map(|(_, m)| m.clone()).unwrap_or_default();
        // Kept before it is overwritten: the describe cache holds the WHOLE
        // description this excerpt was cut from, so a changed description
        // makes that cache stale (see the drop in the changed branch below).
        let description_before = meta.description.clone();
        let description_chars_before = meta.description_chars;
        let updated_ext_before = before.as_ref().and_then(|(v, _)| v.updated_ext);
        meta.description = w.description.clone();
        meta.description_chars = w.description_chars;
        meta.assignee_id = w.assignee_id.clone();
        meta.iteration_active = w.iteration_active;
        meta.versions = w.versions.clone();
        let meta_json = serde_json::to_string(&meta).ok();
        let after = Visible {
            key: key.clone(),
            aliases: json_list(&aliases),
            title: w.title.clone(),
            url: w.url.clone(),
            kind: w.kind.clone(),
            hierarchy_level: w.hierarchy_level,
            status_name: Some(w.status_name.clone()),
            status_category: w.status_category.clone(),
            resolution: w.resolution.clone(),
            // An unresolved parent (not cached yet) keeps the one known.
            parent_id: parent_id.or_else(|| {
                w.parent_external_id
                    .as_ref()
                    .and(before.as_ref().and_then(|(v, _)| v.parent_id))
            }),
            containers: json_list(&w.containers),
            assignees: json_list(&w.assignees),
            iteration: w.iteration.clone(),
            updated_ext: w.updated_ext,
            unavailable: false,
            meta: meta_json.clone(),
            due_at: w.due_at.clone(),
            priority: w.priority.clone(),
            labels: json_list(&w.labels),
            estimate: w.estimate,
            estimate_unit: w.estimate.and(w.estimate_unit.clone()),
        };

        let (id, changed, status_change, session_change) = match (existing, before) {
            (Some(id), Some((old, _))) => {
                // `meta` holds the description too, which a reader of a
                // lookup sees; it counts.
                let changed = old != after;
                let session_change = if changed {
                    old.session_change(&after)
                } else {
                    SessionChange::default()
                };
                let status_moved = old.status_category != after.status_category
                    || old.status_name != after.status_name;
                // w10-14 (b): the tracker moved the ticket's work (its
                // status, assignee or sprint) since it was archived: it is
                // live again, so it comes back to the lists.
                let (meta_was, meta_now) = (
                    ItemMeta::parse(old.meta.as_deref()),
                    ItemMeta::parse(after.meta.as_deref()),
                );
                // A sprint counts only when the ticket gains one (put into
                // a sprint, or into another): a sprint or cycle that merely
                // closes changes every ticket in it, done ones nobody
                // touched included, and brought all of them back (review
                // w29-3).
                let sprint_gained = (after.iteration.is_some() && old.iteration != after.iteration)
                    || (meta_now.iteration_active && !meta_was.iteration_active);
                let work_moved = status_moved
                    || old.assignees != after.assignees
                    || sprint_gained
                    || meta_was.assignee_id != meta_now.assignee_id;
                if changed {
                    self.conn.execute(
                        "UPDATE work_items SET key = ?1, aliases = ?2, title = ?3, url = ?4, \
                           kind = ?5, hierarchy_level = ?6, status_name = ?7, status_category = ?8, \
                           resolution = ?9, parent_id = ?10, containers = ?11, assignees = ?12, \
                           iteration = ?13, updated_ext = ?14, meta = ?15, fetched_at = ?16, \
                           updated_at = ?16, unavailable_at = NULL, unavailable_reason = NULL, \
                           status_changed_at = CASE WHEN ?17 THEN ?16 ELSE status_changed_at END, \
                           due_at = ?19, priority = ?20, labels = ?21, estimate = ?22, \
                           estimate_unit = ?23, \
                           archived_at = CASE WHEN ?24 THEN NULL ELSE archived_at END \
                         WHERE id = ?18",
                        rusqlite::params![
                            after.key,
                            after.aliases,
                            after.title,
                            after.url,
                            after.kind,
                            after.hierarchy_level,
                            after.status_name,
                            after.status_category,
                            after.resolution,
                            after.parent_id,
                            after.containers,
                            after.assignees,
                            after.iteration,
                            after.updated_ext,
                            after.meta,
                            now,
                            status_moved,
                            id,
                            after.due_at,
                            after.priority,
                            after.labels,
                            after.estimate.map(|e| e.0),
                            after.estimate_unit,
                            work_moved
                        ],
                    )?;
                } else if touch_unchanged {
                    self.conn.execute(
                        "UPDATE work_items SET fetched_at = ?1 WHERE id = ?2",
                        rusqlite::params![now, id],
                    )?;
                }
                // A changed description makes the describe cache's copy of
                // the WHOLE description stale: `lookup` would report a fresh
                // "shown 2000 of 9000" while `work { action: describe }`
                // served the text from before the edit, for as long as the
                // TTL allows. Dropped here, inside the change the upsert has
                // already detected, so the next `describe` fetches once.
                // The excerpt alone is not enough: an edit past its 2,000
                // characters leaves it as it was, so the true length counts
                // too, and — for a same-length edit there (a typo fixed in
                // the tail) — the tracker's own "updated" stamp moving. An
                // edit elsewhere in the ticket costs one re-fetch; serving a
                // stale requirement would cost more.
                let description_moved = description_before.as_deref() != w.description.as_deref()
                    || description_chars_before != w.description_chars
                    || (updated_ext_before.is_some() && updated_ext_before != w.updated_ext);
                if changed && description_moved {
                    self.conn.execute(
                        "DELETE FROM work_item_descriptions WHERE item_id = ?1",
                        rusqlite::params![id],
                    )?;
                }
                // Work graph M7: a transition OUT of done is a reopen (an
                // event, recorded once); done again settles it.
                let reopened = changed
                    && old.status_category == "done"
                    && matches!(after.status_category.as_str(), "todo" | "in_progress");
                if changed && after.status_category == "done" {
                    self.conn.execute(
                        "UPDATE work_items SET reopened_at = NULL WHERE id = ?1",
                        rusqlite::params![id],
                    )?;
                }
                if reopened {
                    self.record_reopened(
                        id,
                        after.key.as_deref(),
                        old.status_name.as_deref().unwrap_or("done"),
                        after
                            .status_name
                            .as_deref()
                            .unwrap_or(&after.status_category),
                    )?;
                }
                let status_change = (changed && status_moved).then(|| {
                    (
                        old.status_name.unwrap_or_default(),
                        after.status_name.clone().unwrap_or_default(),
                    )
                });
                (id, changed, status_change, session_change)
            }
            _ => {
                self.conn.execute(
                    "INSERT INTO work_items (source, tracker_id, external_id, key, aliases, title, \
                       url, kind, hierarchy_level, status_name, status_category, resolution, \
                       parent_id, containers, assignees, iteration, updated_ext, meta, fetched_at, \
                       status_changed_at, created_at, updated_at, due_at, priority, labels, \
                       estimate, estimate_unit) \
                     VALUES ((SELECT provider FROM trackers WHERE id = ?1), ?1, ?2, ?3, ?4, ?5, ?6, \
                       ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?18, ?18, ?18, ?19, \
                       ?20, ?21, ?22, ?23)",
                    rusqlite::params![
                        tracker_id,
                        w.external_id,
                        after.key,
                        after.aliases,
                        after.title,
                        after.url,
                        after.kind,
                        after.hierarchy_level,
                        after.status_name,
                        after.status_category,
                        after.resolution,
                        after.parent_id,
                        after.containers,
                        after.assignees,
                        after.iteration,
                        after.updated_ext,
                        after.meta,
                        now,
                        after.due_at,
                        after.priority,
                        after.labels,
                        after.estimate.map(|e| e.0),
                        after.estimate_unit
                    ],
                )?;
                (
                    self.conn.last_insert_rowid(),
                    true,
                    None,
                    SessionChange::ALL,
                )
            }
        };
        // A GitHub or Asana item draws its ticket key (`FLT-12`) once; an
        // item cached before migration 169 draws it on its next sync.
        let drew_key = self.ensure_tracker_ticket_key(id, tracker_id, after.key.as_deref())?;
        if drew_key && !changed {
            self.emit_work_item(id, SessionChange::ALL)?;
        }
        if changed {
            // Sprints and releases linked to what the item now reports
            // (design 2026-09-28 §5). Only on a change: the sprint and the
            // versions are part of what `changed` compares.
            self.adopt_tracker_item(tracker_id, id, after.iteration.as_deref(), &meta.versions)?;
            self.emit_work_item(id, session_change)?;
        }
        // A mission's member moved on the tracker: its loop looks now, not
        // at its next timer (orchestration O8). Best-effort: the item is
        // stored either way.
        if status_change.is_some() {
            if let Err(e) = self.wake_item_mission(id) {
                tracing::debug!(item_id = id, error = %e.message, "[work] mission wake failed");
            }
        }
        Ok(UpsertOutcome {
            id,
            changed,
            status_change,
        })
    }

    /// Emit `work:item`, then `session:updated` for every live session
    /// whose row shows this item where `change` says it moved: as its
    /// primary work (`work`: key, title, status, url, availability), as its
    /// top suggestion (`work_suggested`: the same minus availability), or
    /// as a rejected key (`work_rejected`).
    ///
    /// Nothing for the sessions when only what no session row shows moved
    /// (description, assignee, `updated`: a comment bumps it): that frame
    /// would repeat the row with only `row_version` changed, and it was most
    /// of the session frames a sync sent (work graph M10.6, measured in
    /// `docs/superpowers/reviews/2026-09-25-replay-ring-pressure.md`).
    pub(super) fn emit_work_item(&self, id: i64, change: SessionChange) -> Result<(), IpcError> {
        if let Some(row) = self.get_work_item(id)? {
            self.bus
                .emit(&crate::events::RowChange::WorkItemUpdated(row));
        }
        if !change.any() {
            return Ok(());
        }
        // Every live session with any live link to the item, and whether
        // one of those links is a rejection.
        let candidates: Vec<(i64, bool)> = {
            let mut stmt = self.conn.prepare(
                "SELECT p.session_id, MAX(l.state = 'rejected') FROM work_links l \
                 JOIN participants p ON p.id = l.participant_id AND p.retired_at IS NULL \
                 WHERE l.item_id = ?1 AND l.ended_at IS NULL AND p.session_id IS NOT NULL \
                 GROUP BY p.session_id ORDER BY p.session_id",
            )?;
            let rows = stmt.query_map(rusqlite::params![id], |r| Ok((r.get(0)?, r.get(1)?)))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        for (sid, rejected) in candidates {
            let Some(row) = self.get_session_by_id(sid)? else {
                continue;
            };
            let on =
                |w: &Option<super::WorkSummary>| w.as_ref().and_then(|w| w.item_id) == Some(id);
            let shows = (change.primary && on(&row.work))
                || (change.suggested && on(&row.work_suggested))
                || (change.rejected && rejected);
            if !shows {
                continue;
            }
            self.conn.execute(
                "UPDATE sessions SET row_version = row_version + 1 WHERE id = ?1",
                rusqlite::params![sid],
            )?;
            self.emit_session(sid)?;
        }
        Ok(())
    }

    /// Mark one tracker item unavailable (deleted, or no longer visible —
    /// the tracker cannot say which). `true` when it was not already.
    pub fn mark_tracker_item_unavailable(
        &self,
        tracker_id: i64,
        external_id: &str,
        reason: &str,
    ) -> Result<bool, IpcError> {
        // Only the stamp shows on a session row (its primary work), not the
        // reason; a suggestion does not show it at all.
        let was_available: bool = self
            .conn
            .query_row(
                "SELECT unavailable_at IS NULL FROM work_items \
                 WHERE tracker_id = ?1 AND external_id = ?2",
                rusqlite::params![tracker_id, external_id],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(false);
        let n = self.conn.execute(
            "UPDATE work_items SET unavailable_at = ?1, unavailable_reason = ?2, updated_at = ?1 \
             WHERE tracker_id = ?3 AND external_id = ?4 \
               AND (unavailable_at IS NULL OR unavailable_reason IS NOT ?2)",
            rusqlite::params![now_unix(), reason, tracker_id, external_id],
        )?;
        if n > 0 {
            if let Some(id) = self.tracker_item_id(tracker_id, external_id)? {
                let change = SessionChange {
                    primary: was_available,
                    ..SessionChange::default()
                };
                self.emit_work_item(id, change)?;
            }
        }
        Ok(n > 0)
    }

    /// External ids of this tracker's items that any link references (live
    /// or ended), newest link first, at most `limit`: the by-id refresh set.
    pub fn linked_tracker_item_ids(
        &self,
        tracker_id: i64,
        limit: i64,
    ) -> Result<Vec<String>, IpcError> {
        let mut stmt = self.conn.prepare(
            "SELECT i.external_id FROM work_items i \
             JOIN work_links l ON l.item_id = i.id \
             WHERE i.tracker_id = ?1 AND i.external_id IS NOT NULL \
             GROUP BY i.id \
             ORDER BY MAX(l.ended_at IS NULL) DESC, MAX(COALESCE(l.decided_at, l.created_at)) DESC \
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(rusqlite::params![tracker_id, limit], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// External ids of this tracker's open items assigned to `account_id`
    /// that no listing or fetch has seen since `before` (unix seconds),
    /// longest unseen first, at most `limit` (review w16-1).
    ///
    /// Every provider's "mine" view is a query for what is assigned to me
    /// and open, so an item reassigned, unassigned or completed elsewhere
    /// simply stops being listed: with no session link nothing ever read it
    /// again, and its cached assignee kept it in "My work" for good. An item
    /// a whole listing still returns has a fresh `fetched_at` and is not in
    /// this set; the ones that are get one read by id, which stamps them.
    pub fn stale_assigned_item_ids(
        &self,
        tracker_id: i64,
        account_id: &str,
        before: i64,
        limit: i64,
    ) -> Result<Vec<String>, IpcError> {
        let mut stmt = self.conn.prepare(
            "SELECT external_id FROM work_items \
             WHERE tracker_id = ?1 AND external_id IS NOT NULL \
               AND unavailable_at IS NULL \
               AND COALESCE(status_category, '') != 'done' \
               AND json_valid(meta) AND json_extract(meta, '$.assignee_id') = ?2 \
               AND COALESCE(fetched_at, 0) < ?3 \
             ORDER BY COALESCE(fetched_at, 0), id LIMIT ?4",
        )?;
        let rows = stmt.query_map(
            rusqlite::params![tracker_id, account_id, before, limit],
            |r| r.get(0),
        )?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Bare `ref_key`s (links with no item) this tracker may answer and
    /// that no item of it carries yet: the keys a sync fetches so they can be
    /// bound. Newest link first, at most `limit`. See [`tracker_claims`] for
    /// which tracker may answer which reference.
    pub fn unbound_ref_keys(&self, tracker_id: i64, limit: usize) -> Result<Vec<String>, IpcError> {
        let trackers = self.list_trackers()?;
        let mut stmt = self.conn.prepare(
            "SELECT ref_key FROM work_links WHERE item_id IS NULL AND ref_key IS NOT NULL \
             GROUP BY ref_key ORDER BY MAX(COALESCE(decided_at, created_at)) DESC",
        )?;
        let keys: Vec<String> = stmt
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut out = Vec::new();
        for k in keys {
            // Work graph M5: a tracker fetches a key only for a session its
            // org may bind to — never on behalf of another org's session,
            // which would make one company's credentials answer (and so
            // reveal) keys another company's sessions merely mentioned.
            if may_answer(&trackers, tracker_id, &k) && self.ref_bindable_by(tracker_id, &k)? {
                out.push(k);
                if out.len() >= limit {
                    break;
                }
            }
        }
        Ok(out)
    }

    /// May `tracker_id`'s items bind the bare link `link`? Not when the
    /// link's session is in one org and the tracker in another.
    fn link_bindable_to(&self, link: i64, tracker_id: i64) -> Result<bool, IpcError> {
        let Some(l) = self.get_work_link(link)? else {
            return Ok(false);
        };
        let tracker_org: Option<i64> = self
            .conn
            .query_row(
                "SELECT org_id FROM trackers WHERE id = ?1",
                rusqlite::params![tracker_id],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        let link_org = self.link_org(&l)?;
        Ok(!matches!((tracker_org, link_org), (Some(t), Some(o)) if t != o))
    }

    /// Some bare link to `key` may bind to `tracker_id`'s items.
    fn ref_bindable_by(&self, tracker_id: i64, key: &str) -> Result<bool, IpcError> {
        let ids: Vec<i64> = {
            let mut stmt = self
                .conn
                .prepare("SELECT id FROM work_links WHERE item_id IS NULL AND ref_key = ?1")?;
            let rows = stmt.query_map(rusqlite::params![key], |r| r.get(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        for id in ids {
            if self.link_bindable_to(id, tracker_id)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Bind every bare `ref_key` link this tracker can answer (see the
    /// module docs). Returns the live sessions whose row changed; each gets
    /// `session:updated`.
    ///
    /// A bare link whose session is in another org than the tracker stays
    /// bare (work graph M5): binding it would make a cross-org link nobody
    /// asked for.
    pub fn bind_tracker_refs(&self, tracker_id: i64) -> Result<Vec<i64>, IpcError> {
        let trackers = self.list_trackers()?;
        let candidates: Vec<(i64, String)> = {
            let mut stmt = self.conn.prepare(
                "SELECT id, ref_key FROM work_links WHERE item_id IS NULL AND ref_key IS NOT NULL",
            )?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut touched = Vec::new();
        // (raw `ref_key`, item) for every link bound: the Work view's task
        // id for a bare link is `ref:<raw ref_key>`, so a person's placement
        // on it follows the bind below.
        let mut bound: Vec<(String, i64)> = Vec::new();
        let tx = self.conn.unchecked_transaction()?;
        for (link, raw_key) in candidates {
            if !may_answer(&trackers, tracker_id, &raw_key)
                || !self.link_bindable_to(link, tracker_id)?
            {
                continue;
            }
            let key = super::work::canonical_key(&raw_key);
            let item: Option<i64> = self
                .conn
                .query_row(
                    "SELECT id FROM work_items WHERE tracker_id = ?1 AND (key = ?2 OR EXISTS \
                       (SELECT 1 FROM json_each(COALESCE(aliases, '[]')) WHERE value = ?2)) \
                     ORDER BY (key = ?2) DESC, id LIMIT 1",
                    rusqlite::params![tracker_id, key],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(item) = item else { continue };
            self.conn.execute(
                "UPDATE work_links SET item_id = ?1 WHERE id = ?2",
                rusqlite::params![item, link],
            )?;
            if !bound.contains(&(raw_key.clone(), item)) {
                bound.push((raw_key, item));
            }
            let sid: Option<i64> = self
                .conn
                .query_row(
                    "SELECT p.session_id FROM work_links l JOIN participants p \
                       ON p.id = l.participant_id AND p.retired_at IS NULL \
                     WHERE l.id = ?1 AND l.ended_at IS NULL",
                    rusqlite::params![link],
                    |r| r.get(0),
                )
                .optional()?
                .flatten();
            if let Some(sid) = sid {
                self.conn.execute(
                    "UPDATE sessions SET row_version = row_version + 1 WHERE id = ?1",
                    rusqlite::params![sid],
                )?;
                if !touched.contains(&sid) {
                    touched.push(sid);
                }
            }
        }
        let moved = self.rekey_bound_placements(&bound)?;
        self.sweep_orphan_placements()?;
        tx.commit()?;
        for sid in &touched {
            self.emit_session(*sid)?;
        }
        for task_id in moved {
            self.emit_work_changed(crate::events::WorkChanged {
                what: "placement".into(),
                task_id: Some(task_id),
                rule_id: None,
                view_id: None,
            });
        }
        Ok(touched)
    }

    /// Move a person's placement on `ref:<raw key>` to `item:<id>` once
    /// the bind above has turned that bare task into the item (work graph
    /// M14): otherwise the task's manual group silently disappears. Left
    /// where it is while a bare link to the same raw key remains (one of
    /// another org stays bare, M5, and still makes the `ref:` task), and
    /// when the item has its own placement (the item's wins; the `ref:`
    /// row is then an orphan for [`Store::sweep_orphan_placements`]).
    /// Runs inside the caller's transaction; returns the task ids now
    /// placed, for `work:changed`.
    fn rekey_bound_placements(&self, bound: &[(String, i64)]) -> Result<Vec<String>, IpcError> {
        let mut moved = Vec::new();
        for (raw_key, item) in bound {
            let still_bare: bool = self.conn.query_row(
                "SELECT EXISTS (SELECT 1 FROM work_links WHERE item_id IS NULL AND ref_key = ?1)",
                rusqlite::params![raw_key],
                |r| r.get(0),
            )?;
            if still_bare {
                continue;
            }
            let item_task = format!("item:{item}");
            let n = self.conn.execute(
                "UPDATE work_placements SET task_id = ?1, version = version + 1, updated_at = ?3 \
                 WHERE task_id = ?2 \
                   AND NOT EXISTS (SELECT 1 FROM work_placements WHERE task_id = ?1)",
                rusqlite::params![item_task, format!("ref:{raw_key}"), now_unix()],
            )?;
            if n > 0 && !moved.contains(&item_task) {
                moved.push(item_task);
            }
        }
        Ok(moved)
    }

    /// The one tracker item `key` names (its key or an alias) when exactly
    /// one tracker has it; `None` when none does or two do (never guess).
    /// A removed tracker's rows (kept for the links that point at them) do
    /// not count: they would shadow the same site re-added.
    pub fn tracker_item_for_key(&self, key: &str) -> Result<Option<WorkItemRow>, IpcError> {
        let rows = self.tracker_items_for_key(key)?;
        let trackers: BTreeSet<Option<i64>> = rows.iter().map(|r| r.tracker_id).collect();
        Ok(if trackers.len() == 1 {
            rows.into_iter().next()
        } else {
            None
        })
    }

    /// Every tracker item `key` names (its key or an alias), across every
    /// tracker that still exists: an exact key before an alias, then oldest
    /// first. [`Store::tracker_item_for_key`] is the first row when all of
    /// them are one tracker's; a scoped reader walks this list instead, for
    /// the one IT may see (two sites, one per org, can share a key).
    pub fn tracker_items_for_key(&self, key: &str) -> Result<Vec<WorkItemRow>, IpcError> {
        let key = super::normalize_work_ref(key)?;
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {ITEM_COLUMNS} FROM work_items \
             WHERE tracker_id IN (SELECT id FROM trackers) AND \
               (key = ?1 OR display_key = ?1 \
                OR EXISTS (SELECT 1 FROM json_each(COALESCE(aliases, '[]')) WHERE value = ?1)) \
             ORDER BY (key = ?1) DESC, (display_key = ?1) DESC, id"
        ))?;
        let rows = stmt
            .query_map(rusqlite::params![key], map_item)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        // A ticket key under a prefix a rename replaced (`OLD-7` → `NEW-7`).
        if rows.is_empty() {
            if let Some(current) = self.current_ticket_key(&key)? {
                return self.tracker_items_for_key(&current);
            }
        }
        Ok(rows)
    }

    /// The item `key` names (its key or an alias) in ONE tracker's cache:
    /// what a lookup by URL asks, since the URL says which tracker.
    pub fn tracker_item_for_key_in(
        &self,
        tracker_id: i64,
        key: &str,
    ) -> Result<Option<WorkItemRow>, IpcError> {
        let key = super::normalize_work_ref(key)?;
        Ok(self
            .conn
            .query_row(
                &format!(
                    "SELECT {ITEM_COLUMNS} FROM work_items WHERE tracker_id = ?1 AND \
                       (key = ?2 OR EXISTS (SELECT 1 FROM json_each(COALESCE(aliases, '[]')) \
                                            WHERE value = ?2)) \
                     ORDER BY (key = ?2) DESC, id LIMIT 1"
                ),
                rusqlite::params![tracker_id, key],
                map_item,
            )
            .optional()?)
    }

    /// Record which items a favourite-filter view returned. A full listing
    /// (`full`) makes the membership exactly `external_ids`; an incremental
    /// one only adds.
    pub fn set_view_members(
        &self,
        tracker_id: i64,
        view_id: &str,
        external_ids: &[String],
        full: bool,
    ) -> Result<(), IpcError> {
        let rows: Vec<(i64, String, Option<String>)> = {
            let mut stmt = self.conn.prepare(
                "SELECT id, external_id, meta FROM work_items \
                 WHERE tracker_id = ?1 AND external_id IS NOT NULL",
            )?;
            let rows = stmt.query_map(rusqlite::params![tracker_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let tx = self.conn.unchecked_transaction()?;
        for (id, ext, raw) in rows {
            let mut meta = ItemMeta::parse(raw.as_deref());
            let member = external_ids.contains(&ext);
            let has = meta.views.iter().any(|v| v == view_id);
            let next = match (member, has, full) {
                (true, false, _) => {
                    meta.views.push(view_id.to_string());
                    true
                }
                (false, true, true) => {
                    meta.views.retain(|v| v != view_id);
                    true
                }
                _ => false,
            };
            if next {
                self.conn.execute(
                    "UPDATE work_items SET meta = ?1 WHERE id = ?2",
                    rusqlite::params![serde_json::to_string(&meta).ok(), id],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Every item of `tracker_id`, or of every tracker that still exists
    /// (a removed tracker's rows stay only for the links that point at
    /// them), with its meta, newest `updated` first.
    pub fn tracker_items(
        &self,
        tracker_id: Option<i64>,
    ) -> Result<Vec<(WorkItemRow, ItemMeta)>, IpcError> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {ITEM_COLUMNS}, meta FROM work_items \
             WHERE tracker_id IN (SELECT id FROM trackers) AND (?1 IS NULL OR tracker_id = ?1) \
             ORDER BY COALESCE(updated_ext, 0) DESC, id DESC"
        ))?;
        let rows = stmt.query_map(rusqlite::params![tracker_id], |r| {
            let meta: Option<String> = r.get(ITEM_COLUMN_COUNT)?;
            Ok((map_item(r)?, ItemMeta::parse(meta.as_deref())))
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// The items of `tracker_id` this hub wrote after `after` and before
    /// `until`, still answering, oldest first, at most `limit`, with their
    /// meta: what a fleet agent's poll pages through on a tracker that is not
    /// Jira (`service::fleet_agents::runner`).
    ///
    /// Keyed on the local write (`updated_at`, which a sync moves only on a
    /// real change), not the tracker's own `updated_ext`: an item a late sync
    /// brings in is still read, and an unchanged item is not read again.
    /// `after` is `(updated_at, id)` of the last row the caller read; a full
    /// page leaves the rest for the next call from its last row. `until` is
    /// exclusive, so a row written in the caller's own second waits for a
    /// call that sees that second whole.
    pub fn tracker_items_written_since(
        &self,
        tracker_id: i64,
        after: (i64, i64),
        until: i64,
        limit: usize,
    ) -> Result<Vec<(WorkItemRow, ItemMeta)>, IpcError> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {ITEM_COLUMNS}, meta FROM work_items \
             WHERE tracker_id = ?1 AND unavailable_at IS NULL \
               AND (updated_at > ?2 OR (updated_at = ?2 AND id > ?3)) AND updated_at < ?4 \
             ORDER BY updated_at, id LIMIT ?5"
        ))?;
        let rows = stmt.query_map(
            rusqlite::params![tracker_id, after.0, after.1, until, limit as i64],
            |r| {
                let meta: Option<String> = r.get(ITEM_COLUMN_COUNT)?;
                Ok((map_item(r)?, ItemMeta::parse(meta.as_deref())))
            },
        )?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Items the sessions on `host` work on: a live link whose session runs
    /// there, an ended link that ran there, or an open run
    /// (`work_link { run }`, a `tasks` row naming the item) whose worker is
    /// there. The per-host token's fence (M3 plan, decision 6).
    ///
    /// The run arm is what lets a mission's worker read the step it was
    /// started on: its task names the item whatever became of its link (a
    /// recreated session, a link a person ended). The mission arm lets it
    /// read the rest of its mission too: the tasks beside it, the one it
    /// waits for.
    pub fn work_item_ids_on_host(&self, host: &str) -> Result<Vec<i64>, IpcError> {
        // Two statements, not a UNION: as one arm of a compound the link
        // read loses its walk of `idx_work_links_item` and scans the table
        // (`service/work/scale_tests.rs`).
        let mut ids = BTreeSet::new();
        for sql in [
            "SELECT DISTINCT l.item_id FROM work_links l \
             LEFT JOIN participants p ON p.id = l.participant_id AND p.retired_at IS NULL \
             LEFT JOIN sessions s ON s.id = p.session_id \
             WHERE l.item_id IS NOT NULL AND l.state = 'confirmed' AND \
               ((l.ended_at IS NULL AND s.host_alias = ?1) OR \
                (l.ended_at IS NOT NULL AND l.snap_host = ?1))",
            "SELECT t.work_item_id FROM tasks t \
             JOIN sessions s ON s.id = t.worker_session_id \
             WHERE t.work_item_id IS NOT NULL AND t.state IN ('queued', 'running') \
               AND s.host_alias = ?1",
            // The mission arm ([`Store::mission_run_on_host`]): every item of
            // a mission one of whose runs is open here.
            "SELECT mate.id FROM tasks t \
             JOIN sessions s ON s.id = t.worker_session_id \
             JOIN work_items wi ON wi.id = t.work_item_id \
             JOIN work_items mate ON mate.orchestration_project_id = wi.orchestration_project_id \
             WHERE wi.orchestration_project_id IS NOT NULL \
               AND t.state IN ('queued', 'running') AND s.host_alias = ?1",
        ] {
            let mut stmt = self.conn.prepare(sql)?;
            let rows = stmt.query_map(rusqlite::params![host], |r| r.get::<_, i64>(0))?;
            for id in rows {
                ids.insert(id?);
            }
        }
        Ok(ids.into_iter().collect())
    }

    /// Is item `item_id` one of [`Store::work_item_ids_on_host`]'s? The same
    /// fence for one item, without listing every item of the host.
    pub fn work_item_on_host(&self, host: &str, item_id: i64) -> Result<bool, IpcError> {
        Ok(self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM work_links l \
             LEFT JOIN participants p ON p.id = l.participant_id AND p.retired_at IS NULL \
             LEFT JOIN sessions s ON s.id = p.session_id \
             WHERE l.item_id = ?2 AND l.state = 'confirmed' AND \
               ((l.ended_at IS NULL AND s.host_alias = ?1) OR \
                (l.ended_at IS NOT NULL AND l.snap_host = ?1)))",
            rusqlite::params![host, item_id],
            |r| r.get(0),
        )? || self.open_run_on_host(host, item_id)?)
    }

    /// Whether a session on `host` has an open run (queued or running) on
    /// item `item_id`, or on another item of `item_id`'s mission: the run
    /// arm of [`Store::work_item_on_host`], alone.
    pub fn open_run_on_host(&self, host: &str, item_id: i64) -> Result<bool, IpcError> {
        Ok(self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM tasks t \
             JOIN sessions s ON s.id = t.worker_session_id \
             WHERE t.work_item_id = ?2 AND t.state IN ('queued', 'running') \
               AND s.host_alias = ?1)",
            rusqlite::params![host, item_id],
            |r| r.get(0),
        )? || self.mission_run_on_host(host, item_id)?)
    }

    /// Whether a session on `host` has an open run on any item of the
    /// mission `item_id` is in. A mission's worker reads its sibling tasks,
    /// the epic above it and what it waits for, not only its own ticket;
    /// the callers still check the org, so this never reaches past it.
    pub fn mission_run_on_host(&self, host: &str, item_id: i64) -> Result<bool, IpcError> {
        Ok(self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM work_items wi \
             JOIN work_items mate ON mate.orchestration_project_id = wi.orchestration_project_id \
             JOIN tasks t ON t.work_item_id = mate.id \
             JOIN sessions s ON s.id = t.worker_session_id \
             WHERE wi.id = ?2 AND wi.orchestration_project_id IS NOT NULL \
               AND t.state IN ('queued', 'running') AND s.host_alias = ?1)",
            rusqlite::params![host, item_id],
            |r| r.get(0),
        )?)
    }

    /// Where work on `prefix`-keys last ran: `(project_id, host)` of the
    /// newest confirmed link, live or ended. An exact prefix compare, not
    /// `LIKE`: a Jira key may hold `_`, which `LIKE` reads as a wildcard
    /// (`MY_PROJ` would match `MYXPROJ-3`'s links).
    ///
    /// For a ticket of an org (`item_org`) only that org's history counts:
    /// two orgs' trackers may share a prefix (`ENG-`), and the other org's
    /// last place started this one's ticket in its repository, or had the
    /// start refused as cross-org instead of asking for a project (review
    /// w43-2). A link's org is its item's; a link with no item counts when
    /// the org its session ended in is this one or unknown.
    pub fn last_place_for_prefix(
        &self,
        prefix: &str,
        item_org: Option<i64>,
    ) -> Result<Option<(i64, String)>, IpcError> {
        if prefix.is_empty() {
            return Ok(None);
        }
        // Newest first; with an org, the first few that are another org's
        // are passed over (bounded: a miss asks for a project).
        const SCAN: i64 = 200;
        let mut stmt = self.conn.prepare(
            "SELECT COALESCE(s.project_id, l.snap_project_id), COALESCE(s.host_alias, l.snap_host), \
                    i.id, l.snap_org_id \
             FROM work_links l \
             LEFT JOIN work_items i ON i.id = l.item_id \
             LEFT JOIN participants p ON p.id = l.participant_id AND p.retired_at IS NULL \
             LEFT JOIN sessions s ON s.id = p.session_id AND l.ended_at IS NULL \
             WHERE l.state = 'confirmed' \
               AND substr(UPPER(COALESCE(i.key, l.ref_key)), 1, length(?1) + 1) = ?1 || '-' \
               AND COALESCE(s.project_id, l.snap_project_id) IS NOT NULL \
               AND COALESCE(s.host_alias, l.snap_host) IS NOT NULL \
             ORDER BY COALESCE(l.ended_at, l.decided_at, l.created_at) DESC, l.id DESC \
             LIMIT ?2",
        )?;
        let limit = if item_org.is_some() { SCAN } else { 1 };
        let rows = stmt
            .query_map(rusqlite::params![prefix.to_ascii_uppercase(), limit], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                    r.get::<_, Option<i64>>(3)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        for (project, host, item, snap_org) in rows {
            let Some(org) = item_org else {
                return Ok(Some((project, host)));
            };
            let same = match item {
                Some(id) => self.item_org(id)? == Some(org),
                None => snap_org.is_none_or(|o| o == org),
            };
            if same {
                return Ok(Some((project, host)));
            }
        }
        Ok(None)
    }

    /// The project whose repository is `repo` (`owner/repo`, any case):
    /// where a GitHub issue's work starts by default.
    pub fn project_for_repo(&self, repo: &str) -> Result<Option<i64>, IpcError> {
        let Some((owner, name)) = repo.split_once('/') else {
            return Ok(None);
        };
        Ok(self
            .conn
            .query_row(
                "SELECT id FROM projects WHERE LOWER(owner) = LOWER(?1) AND LOWER(repo) = LOWER(?2) \
                 ORDER BY id LIMIT 1",
                rusqlite::params![owner, name],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// The host that most recently ran a session of `project_id`.
    pub fn last_host_for_project(&self, project_id: i64) -> Result<Option<String>, IpcError> {
        Ok(self
            .conn
            .query_row(
                "SELECT host_alias FROM sessions WHERE project_id = ?1 AND host_alias <> 'local' \
                 ORDER BY COALESCE(last_turn_at, started_at, 0) DESC, id DESC LIMIT 1",
                rusqlite::params![project_id],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Every host a session of `project_id` ever ran on, by alias: where
    /// its checkout is known to be (placement's repo filter).
    pub fn hosts_with_project(&self, project_id: i64) -> Result<Vec<String>, IpcError> {
        let mut st = self.conn.prepare_cached(
            "SELECT DISTINCT host_alias FROM sessions WHERE project_id = ?1 ORDER BY host_alias",
        )?;
        let rows = st.query_map(rusqlite::params![project_id], |r| r.get(0))?;
        Ok(rows.collect::<Result<Vec<String>, _>>()?)
    }

    /// An item's `meta`, for the reads that use its description or view
    /// membership.
    pub fn work_item_meta(&self, id: i64) -> Result<ItemMeta, IpcError> {
        let raw: Option<String> = self
            .conn
            .query_row(
                "SELECT meta FROM work_items WHERE id = ?1",
                rusqlite::params![id],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        Ok(ItemMeta::parse(raw.as_deref()))
    }

    /// Journal a status move of `item_id` on the current conversation of
    /// every live session working on it (the journal is keyed by
    /// conversation, so the move shows in that work's history).
    pub fn journal_status_change(
        &self,
        item_id: i64,
        key: Option<&str>,
        from: &str,
        to: &str,
    ) -> Result<usize, IpcError> {
        let targets: Vec<(String, i64)> = {
            let mut stmt = self.conn.prepare(
                "SELECT DISTINCT s.claude_session_id, p.id FROM work_links l \
                 JOIN participants p ON p.id = l.participant_id AND p.retired_at IS NULL \
                 JOIN sessions s ON s.id = p.session_id \
                 WHERE l.item_id = ?1 AND l.ended_at IS NULL AND l.state = 'confirmed' \
                   AND s.claude_session_id IS NOT NULL",
            )?;
            let rows =
                stmt.query_map(rusqlite::params![item_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let body = format!("{}: {from} → {to}", key.unwrap_or("item"));
        let meta = serde_json::json!({ "item_id": item_id, "from": from, "to": to }).to_string();
        let mut n = 0;
        for (claude, participant) in targets {
            if self
                .append_journal(
                    Some(&claude),
                    Some(participant),
                    "status_change",
                    "fleet",
                    Some(&body),
                    Some(&meta),
                )?
                .is_some()
            {
                n += 1;
            }
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::RecordingEventBus;
    use crate::store::WorkTarget;
    use std::sync::Arc;

    fn write(ext: &str, key: &str, status: (&str, &str)) -> TrackerItemWrite {
        TrackerItemWrite {
            external_id: ext.into(),
            key: Some(key.into()),
            title: format!("{key} title"),
            status_name: status.0.into(),
            status_category: status.1.into(),
            updated_ext: Some(100),
            ..Default::default()
        }
    }

    fn with_tracker(prefixes: &[&str]) -> (Store, i64, Arc<RecordingEventBus>) {
        let bus = Arc::new(RecordingEventBus::new());
        let s = Store::open_with_bus_in_memory(bus.clone()).unwrap();
        let t = s
            .add_tracker("jira", "Acme", "https://acme.atlassian.net")
            .unwrap();
        s.set_tracker_probe(
            t.id,
            None,
            &crate::store::TrackerConfig {
                key_prefixes: prefixes.iter().map(|p| p.to_string()).collect(),
                ..Default::default()
            },
        )
        .unwrap();
        bus.take();
        (s, t.id, bus)
    }

    /// w16-1: an open item cached as mine that nothing has listed for a
    /// while is in the by-id refresh set; a fresh one, a done one and
    /// somebody else's are not.
    #[test]
    fn open_items_assigned_to_me_that_no_listing_returns_are_refreshed_by_id() {
        let (s, t, _) = with_tracker(&["ABC"]);
        let mine = |ext: &str, who: &str, status: (&str, &str)| {
            let w = TrackerItemWrite {
                assignee_id: Some(who.into()),
                ..write(ext, &format!("ABC-{ext}"), status)
            };
            s.upsert_tracker_item(t, &w).unwrap().id
        };
        let gone = mine("1", "me", ("To Do", "todo"));
        let fresh = mine("2", "me", ("To Do", "todo"));
        let done = mine("3", "me", ("Done", "done"));
        let theirs = mine("4", "ana", ("To Do", "todo"));
        for id in [gone, done, theirs] {
            s.conn
                .execute("UPDATE work_items SET fetched_at = 100 WHERE id = ?1", [id])
                .unwrap();
        }
        s.conn
            .execute(
                "UPDATE work_items SET fetched_at = 5000 WHERE id = ?1",
                [fresh],
            )
            .unwrap();
        assert_eq!(
            s.stale_assigned_item_ids(t, "me", 1000, 10).unwrap(),
            vec!["1".to_string()]
        );
    }

    #[test]
    fn items_written_since_page_oldest_first_by_local_write_and_answer() {
        let (s, t, _) = with_tracker(&["ABC"]);
        // The tracker's own `updated_ext` runs the other way round from the
        // local write: a late sync brings in an item the tracker changed
        // long ago, and it is still read in its turn.
        for (ext, written, tracker_at) in
            [("1", 50, 900), ("2", 200, 10), ("3", 200, 5), ("4", 400, 1)]
        {
            let w = TrackerItemWrite {
                updated_ext: Some(tracker_at),
                description: Some(format!("about {ext}")),
                ..write(ext, &format!("ABC-{ext}"), ("To Do", "todo"))
            };
            let id = s.upsert_tracker_item(t, &w).unwrap().id;
            s.conn
                .execute(
                    "UPDATE work_items SET updated_at = ?1 WHERE id = ?2",
                    rusqlite::params![written, id],
                )
                .unwrap();
        }
        let page = |after, until, limit| -> Vec<(String, (i64, i64))> {
            s.tracker_items_written_since(t, after, until, limit)
                .unwrap()
                .into_iter()
                .map(|(r, _)| (r.key.unwrap(), (r.updated_at, r.id)))
                .collect()
        };
        let keys = |rows: &[(String, (i64, i64))]| -> Vec<String> {
            rows.iter().map(|(k, _)| k.clone()).collect()
        };
        assert_eq!(
            keys(&page((0, 0), 1000, 10)),
            ["ABC-1", "ABC-2", "ABC-3", "ABC-4"]
        );
        // A full page; the next one starts from its last row, ties by id.
        let first = page((0, 0), 1000, 2);
        assert_eq!(keys(&first), ["ABC-1", "ABC-2"]);
        let next = page(first[1].1, 1000, 2);
        assert_eq!(keys(&next), ["ABC-3", "ABC-4"]);
        assert!(page(next[1].1, 1000, 2).is_empty());
        // `until` is exclusive.
        assert_eq!(keys(&page((50, i64::MAX), 400, 10)), ["ABC-2", "ABC-3"]);
        let (_, meta) = &s.tracker_items_written_since(t, (399, 0), 1000, 1).unwrap()[0];
        assert_eq!(meta.description.as_deref(), Some("about 4"));
        assert!(s
            .tracker_items_written_since(t + 1, (0, 0), 1000, 10)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn a_trackers_priority_labels_and_estimate_are_stored_and_a_change_is_visible() {
        let (s, t, bus) = with_tracker(&["ABC"]);
        let with = |priority: &str, labels: &[&str], estimate: f64, unit: &str| TrackerItemWrite {
            priority: Some(priority.into()),
            labels: labels.iter().map(|l| l.to_string()).collect(),
            estimate: crate::store::Estimate::new(estimate),
            estimate_unit: Some(unit.into()),
            ..write("1", "ABC-1", ("To Do", "todo"))
        };
        let first = s
            .upsert_tracker_item(t, &with("high", &["infra", "q4"], 5.0, "points"))
            .unwrap();
        let row = s.get_work_item(first.id).unwrap().unwrap();
        assert_eq!(row.priority.as_deref(), Some("high"));
        assert_eq!(row.labels, vec!["infra", "q4"]);
        assert_eq!(
            (row.estimate.map(|e| e.0), row.estimate_unit.as_deref()),
            (Some(5.0), Some("points"))
        );
        // The Work view's reader sees them too.
        let v = s.work_view_item(first.id).unwrap().unwrap();
        assert_eq!(v.item, row);
        bus.take();
        // The same again is no change.
        let same = s
            .upsert_tracker_item(t, &with("high", &["infra", "q4"], 5.0, "points"))
            .unwrap();
        assert!(!same.changed);
        // Each one moving is a change a reader sees, emitted.
        for (p, l, e, u) in [
            ("urgent", &["infra", "q4"][..], 5.0, "points"),
            ("urgent", &["infra"][..], 5.0, "points"),
            ("urgent", &["infra"][..], 8.0, "points"),
            ("urgent", &["infra"][..], 8.0, "hours"),
        ] {
            let moved = s.upsert_tracker_item(t, &with(p, l, e, u)).unwrap();
            assert!(moved.changed, "{p} {l:?} {e} {u}");
            assert!(!bus.take().is_empty(), "{p} {l:?} {e} {u}");
        }
        // None of them at all clears them.
        let cleared = s
            .upsert_tracker_item(t, &write("1", "ABC-1", ("To Do", "todo")))
            .unwrap();
        assert!(cleared.changed);
        let row = s.get_work_item(first.id).unwrap().unwrap();
        assert_eq!(
            (
                row.priority,
                row.labels.len(),
                row.estimate,
                row.estimate_unit
            ),
            (None, 0, None, None)
        );
    }

    #[test]
    fn a_trackers_due_date_is_stored_moved_and_cleared_as_a_change() {
        let (s, t, bus) = with_tracker(&["ABC"]);
        let first = s
            .upsert_tracker_item(
                t,
                &TrackerItemWrite {
                    due_at: Some("2026-10-16".into()),
                    ..write("1", "ABC-1", ("To Do", "todo"))
                },
            )
            .unwrap();
        let row = s.get_work_item(first.id).unwrap().unwrap();
        assert_eq!(row.due_at.as_deref(), Some("2026-10-16"));
        bus.take();
        // The tracker moved the date: a change a reader sees, emitted.
        let moved = s
            .upsert_tracker_item(
                t,
                &TrackerItemWrite {
                    due_at: Some("2026-10-23".into()),
                    ..write("1", "ABC-1", ("To Do", "todo"))
                },
            )
            .unwrap();
        assert!(moved.changed);
        assert!(!bus.take().is_empty(), "a moved due date emits the item");
        assert_eq!(
            s.get_work_item(first.id)
                .unwrap()
                .unwrap()
                .due_at
                .as_deref(),
            Some("2026-10-23")
        );
        // The same date again is no change; no date at all clears it.
        let same = s
            .upsert_tracker_item(
                t,
                &TrackerItemWrite {
                    due_at: Some("2026-10-23".into()),
                    ..write("1", "ABC-1", ("To Do", "todo"))
                },
            )
            .unwrap();
        assert!(!same.changed);
        let cleared = s
            .upsert_tracker_item(t, &write("1", "ABC-1", ("To Do", "todo")))
            .unwrap();
        assert!(cleared.changed);
        assert_eq!(s.get_work_item(first.id).unwrap().unwrap().due_at, None);
    }

    /// Review w43-2: two orgs' trackers may share a key prefix; one org's
    /// ticket does not take the other's last place.
    #[test]
    fn the_last_place_for_a_prefix_stays_inside_the_tickets_org() {
        let s = Store::open_in_memory().unwrap();
        let a = s.upsert_project("acme", "api", "/src/acme/api").unwrap();
        let b = s
            .upsert_project("client", "web", "/src/client/web")
            .unwrap();
        let link = |key: &str, at: i64, pid: i64, host: &str, org: Option<i64>| {
            s.conn
                .execute(
                    "INSERT INTO work_links (ref_key, state, source, created_at, ended_at, \
                                             snap_project_id, snap_host, snap_org_id) \
                     VALUES (?1, 'confirmed', 'manual', 1, ?2, ?3, ?4, ?5)",
                    rusqlite::params![key, at, pid, host, org],
                )
                .unwrap();
        };
        link("ENG-1", 10, b, "client-vm", Some(2));
        link("ENG-2", 20, a, "mac", Some(1));
        let place = |org| s.last_place_for_prefix("ENG", org).unwrap();
        assert_eq!(place(None), Some((a, "mac".to_string())));
        assert_eq!(place(Some(1)), Some((a, "mac".to_string())));
        assert_eq!(place(Some(2)), Some((b, "client-vm".to_string())));
        assert_eq!(place(Some(3)), None, "a miss asks for a project");
        // A link whose org is not known still counts for any org.
        link("ENG-3", 30, a, "mac", None);
        assert_eq!(place(Some(3)), Some((a, "mac".to_string())));
    }

    #[test]
    fn the_last_place_for_a_prefix_matches_it_exactly() {
        let s = Store::open_in_memory().unwrap();
        let pid = s.upsert_project("acme", "api", "/src/acme/api").unwrap();
        s.conn
            .execute(
                "INSERT INTO work_links (ref_key, state, source, created_at, ended_at, \
                                         snap_project_id, snap_host) \
                 VALUES ('AXB-7', 'confirmed', 'manual', 1, 2, ?1, 'h')",
                rusqlite::params![pid],
            )
            .unwrap();
        assert_eq!(s.last_place_for_prefix("A_B", None).unwrap(), None);
        assert_eq!(s.last_place_for_prefix("A%", None).unwrap(), None);
        assert_eq!(s.last_place_for_prefix("AX", None).unwrap(), None);
        assert_eq!(
            s.last_place_for_prefix("axb", None).unwrap(),
            Some((pid, "h".to_string()))
        );
    }

    #[test]
    fn an_unchanged_item_writes_no_event_and_a_change_writes_one() {
        let (s, t, bus) = with_tracker(&["ABC"]);
        let first = s
            .upsert_tracker_item(t, &write("1", "ABC-1", ("To Do", "todo")))
            .unwrap();
        assert!(first.changed);
        assert_eq!(bus.names(), vec!["work:item"]);
        bus.take();
        let again = s
            .upsert_tracker_item(t, &write("1", "ABC-1", ("To Do", "todo")))
            .unwrap();
        assert_eq!((again.id, again.changed), (first.id, false));
        assert!(bus.names().is_empty(), "no event on an unchanged pass");
        let moved = s
            .upsert_tracker_item(t, &write("1", "ABC-1", ("In Progress", "in_progress")))
            .unwrap();
        assert!(moved.changed);
        assert_eq!(
            moved.status_change,
            Some(("To Do".into(), "In Progress".into()))
        );
        let row = s.get_work_item(first.id).unwrap().unwrap();
        assert_eq!(row.status_category, "in_progress");
        assert!(row.status_changed_at.is_some());
        assert_eq!(row.source, "jira");
    }

    #[test]
    fn an_items_meta_keeps_the_descriptions_true_length() {
        let (s, t, _bus) = with_tracker(&["ABC"]);
        let id = s
            .upsert_tracker_item(
                t,
                &TrackerItemWrite {
                    external_id: "10001".into(),
                    key: Some("ABC-1".into()),
                    title: "one".into(),
                    status_name: "To Do".into(),
                    status_category: "todo".into(),
                    description: Some("x".repeat(2000)),
                    description_chars: Some(6812),
                    ..Default::default()
                },
            )
            .unwrap()
            .id;
        let meta = s.work_item_meta(id).unwrap();
        assert_eq!(meta.description_chars, Some(6812));
        assert_eq!(meta.description.map(|d| d.chars().count()), Some(2000));
    }

    // ── Task 5: tracker sync batches unchanged items' `fetched_at` ──

    #[test]
    fn unchanged_items_batched_fetched_at_is_one_statement_and_leaves_rows_otherwise_identical() {
        let (s, t, bus) = with_tracker(&["ABC"]);
        let mut ids = Vec::new();
        for i in 1..=3 {
            let out = s
                .upsert_tracker_item(
                    t,
                    &write(&i.to_string(), &format!("ABC-{i}"), ("To Do", "todo")),
                )
                .unwrap();
            ids.push(out.id);
        }
        bus.take();
        let before: Vec<_> = ids
            .iter()
            .map(|id| s.get_work_item(*id).unwrap().unwrap())
            .collect();
        let changes_before = s.conn_for_test().total_changes();

        // The batched upsert variant, used by tracker sync's `store_items`,
        // defers the fetched_at write for an unchanged item: this loop must
        // touch the database not at all (checked with `total_changes()`
        // rather than comparing `fetched_at` values, since the real clock's
        // one-second resolution could hide a same-second write).
        let mut unchanged = Vec::new();
        for i in 1..=3 {
            let out = s
                .upsert_tracker_item_batched(
                    t,
                    &write(&i.to_string(), &format!("ABC-{i}"), ("To Do", "todo")),
                )
                .unwrap();
            assert!(!out.changed, "same item, no visible change");
            unchanged.push(out.id);
        }
        assert!(
            bus.names().is_empty(),
            "no event for an unchanged batched pass"
        );
        assert_eq!(
            s.conn_for_test().total_changes(),
            changes_before,
            "the batched upsert alone must not write fetched_at yet"
        );
        for (id, row) in ids.iter().zip(&before) {
            let still = s.get_work_item(*id).unwrap().unwrap();
            assert_eq!(
                &still, row,
                "the batched upsert alone must not touch fetched_at yet"
            );
        }

        // One batched `UPDATE … WHERE id IN (…)` covers all three rows:
        // `Connection::changes()` reports the row count of the most
        // recently COMPLETED statement, so a real per-item loop (three
        // separate single-row UPDATEs) would report 1 here, not 3.
        s.touch_tracker_items_fetched_at(&unchanged).unwrap();
        assert_eq!(
            s.conn_for_test().changes(),
            3,
            "one statement touched all three rows"
        );
        for (id, before_row) in ids.iter().zip(&before) {
            let after_row = s.get_work_item(*id).unwrap().unwrap();
            assert!(after_row.fetched_at.is_some());
            let mut before_norm = before_row.clone();
            before_norm.fetched_at = after_row.fetched_at;
            assert_eq!(after_row, before_norm, "identical except fetched_at");
        }
    }

    #[test]
    fn a_moved_key_becomes_an_alias_and_identity_stays() {
        let (s, t, _) = with_tracker(&["ABC", "NEW"]);
        let a = s
            .upsert_tracker_item(t, &write("5", "ABC-5", ("To Do", "todo")))
            .unwrap();
        let b = s
            .upsert_tracker_item(t, &write("5", "NEW-9", ("To Do", "todo")))
            .unwrap();
        assert_eq!(a.id, b.id);
        let row = s.get_work_item(a.id).unwrap().unwrap();
        assert_eq!(row.key.as_deref(), Some("NEW-9"));
        assert_eq!(row.aliases, vec!["ABC-5"]);
        assert_eq!(s.tracker_item_for_key("abc-5").unwrap().unwrap().id, a.id);
    }

    #[test]
    fn unavailable_is_recorded_once_and_cleared_by_a_sighting() {
        let (s, t, bus) = with_tracker(&["ABC"]);
        let a = s
            .upsert_tracker_item(t, &write("1", "ABC-1", ("To Do", "todo")))
            .unwrap();
        bus.take();
        assert!(s
            .mark_tracker_item_unavailable(t, "1", "not_found_or_no_permission")
            .unwrap());
        assert!(!s
            .mark_tracker_item_unavailable(t, "1", "not_found_or_no_permission")
            .unwrap());
        assert_eq!(bus.names(), vec!["work:item"]);
        let row = s.get_work_item(a.id).unwrap().unwrap();
        assert_eq!(
            row.unavailable_reason.as_deref(),
            Some("not_found_or_no_permission")
        );
        let back = s
            .upsert_tracker_item(t, &write("1", "ABC-1", ("To Do", "todo")))
            .unwrap();
        assert!(back.changed, "coming back is a change");
        assert!(s
            .get_work_item(a.id)
            .unwrap()
            .unwrap()
            .unavailable_at
            .is_none());
    }

    fn session(s: &Store, name: &str) -> i64 {
        s.upsert_host("h").unwrap();
        s.upsert_session(name, "h", None, None, 1, 1, "running", None)
            .unwrap()
    }

    #[test]
    fn keys_typed_before_the_tracker_bind_on_their_own_and_the_row_follows() {
        let (s, t, bus) = with_tracker(&["ABC"]);
        let sid = session(&s, "dev");
        s.link_session_work(sid, WorkTarget::Key("abc-7"), "manual")
            .unwrap();
        // An ended link to the same key (past work) binds too.
        let other = session(&s, "old");
        s.link_session_work(other, WorkTarget::Key("ABC-7"), "manual")
            .unwrap();
        s.conn
            .execute(
                "UPDATE participants SET retired_at = 5 WHERE session_id = ?1",
                [other],
            )
            .unwrap();
        assert_eq!(s.unbound_ref_keys(t, 10).unwrap(), vec!["ABC-7"]);
        let item = s
            .upsert_tracker_item(t, &write("70", "ABC-7", ("Doing", "in_progress")))
            .unwrap();
        bus.take();
        let touched = s.bind_tracker_refs(t).unwrap();
        assert_eq!(touched, vec![sid], "only the live session's row changes");
        assert_eq!(bus.names(), vec!["session:updated"]);
        let row = s.get_session_by_id(sid).unwrap().unwrap();
        let w = row.work.unwrap();
        assert_eq!(w.item_id, Some(item.id));
        assert_eq!(w.title, "ABC-7 title");
        assert_eq!(w.status_category.as_deref(), Some("in_progress"));
        assert!(s.unbound_ref_keys(t, 10).unwrap().is_empty());
        let n: i64 = s
            .conn
            .query_row(
                "SELECT COUNT(*) FROM work_links WHERE item_id = ?1 AND ref_key = 'ABC-7'",
                [item.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 2, "both links bound, ref_key kept for history");
        // A later status change reaches the session row.
        bus.take();
        s.upsert_tracker_item(t, &write("70", "ABC-7", ("Done", "done")))
            .unwrap();
        assert_eq!(bus.names(), vec!["work:item", "session:updated"]);
        // What the session row does not show (description, assignee, a
        // comment's `updated`) moves the item only: no session frame, no
        // `row_version` bump (M10.6).
        let version = s.get_session_by_id(sid).unwrap().unwrap().row_version;
        bus.take();
        let mut quiet = write("70", "ABC-7", ("Done", "done"));
        quiet.description = Some("New acceptance criteria".into());
        quiet.assignees = vec!["Dev B".into()];
        quiet.updated_ext = Some(200);
        assert!(s.upsert_tracker_item(t, &quiet).unwrap().changed);
        assert_eq!(bus.names(), vec!["work:item"]);
        let row = s.get_session_by_id(sid).unwrap().unwrap();
        assert_eq!(row.row_version, version);
        // Unavailable shows on the row once; a new reason does not.
        bus.take();
        assert!(s.mark_tracker_item_unavailable(t, "70", "gone").unwrap());
        assert_eq!(bus.names(), vec!["work:item", "session:updated"]);
        assert!(
            s.get_session_by_id(sid)
                .unwrap()
                .unwrap()
                .work
                .unwrap()
                .unavailable
        );
        bus.take();
        assert!(s.mark_tracker_item_unavailable(t, "70", "other").unwrap());
        assert_eq!(bus.names(), vec!["work:item"]);
        // Seen again: available, and the row follows.
        bus.take();
        s.upsert_tracker_item(t, &quiet).unwrap();
        assert_eq!(bus.names(), vec!["work:item", "session:updated"]);
        assert!(
            !s.get_session_by_id(sid)
                .unwrap()
                .unwrap()
                .work
                .unwrap()
                .unavailable
        );
    }

    #[test]
    fn a_suggested_or_rejected_item_reaches_the_rows_that_show_it() {
        let (s, t, bus) = with_tracker(&["ABC"]);
        let item = s
            .upsert_tracker_item(t, &write("80", "ABC-8", ("To Do", "todo")))
            .unwrap()
            .id;
        // `sug`: ABC-8 is its top suggestion. `rej`: it rejected ABC-8.
        // `other`: its primary work is another item.
        let sug = session(&s, "sug");
        let link = s
            .link_session_work(sug, WorkTarget::Item(item), "manual")
            .unwrap();
        s.conn
            .execute(
                "UPDATE work_links SET state = 'suggested', is_primary = 0 WHERE id = ?1",
                [link.id],
            )
            .unwrap();
        let rej = session(&s, "rej");
        s.reject_session_work(rej, WorkTarget::Item(item)).unwrap();
        let other = session(&s, "other");
        s.upsert_tracker_item(t, &write("90", "ABC-9", ("To Do", "todo")))
            .unwrap();
        s.link_session_work(other, WorkTarget::Key("ABC-9"), "manual")
            .unwrap();
        let suggested = |s: &Store| {
            s.get_session_by_id(sug)
                .unwrap()
                .unwrap()
                .work_suggested
                .unwrap()
        };
        assert_eq!(suggested(&s).item_id, Some(item));

        // A title and status move reaches the suggestion; a rejection shows
        // only the key, so it stays quiet.
        bus.take();
        let mut next = write("80", "ABC-8", ("In Progress", "in_progress"));
        next.title = "Renamed".into();
        s.upsert_tracker_item(t, &next).unwrap();
        assert_eq!(
            bus.take(),
            vec![
                format!("work:item:{item}"),
                format!("session:updated:{sug}")
            ]
        );
        let w = suggested(&s);
        assert_eq!(
            (w.title.as_str(), w.status_category.as_deref()),
            ("Renamed", Some("in_progress"))
        );

        // What no row shows: nothing but the item.
        let version = s.get_session_by_id(sug).unwrap().unwrap().row_version;
        let mut quiet = next.clone();
        quiet.description = Some("More".into());
        quiet.updated_ext = Some(300);
        s.upsert_tracker_item(t, &quiet).unwrap();
        assert_eq!(bus.names(), vec!["work:item"]);
        assert_eq!(
            s.get_session_by_id(sug).unwrap().unwrap().row_version,
            version
        );

        // Unavailable is not on a suggestion.
        bus.take();
        assert!(s.mark_tracker_item_unavailable(t, "80", "gone").unwrap());
        assert_eq!(bus.names(), vec!["work:item"]);

        // A moved key reaches both the suggestion and the rejection.
        bus.take();
        let mut moved = quiet.clone();
        moved.key = Some("ABC-80".into());
        s.upsert_tracker_item(t, &moved).unwrap();
        assert_eq!(
            bus.take(),
            vec![
                format!("work:item:{item}"),
                format!("session:updated:{sug}"),
                format!("session:updated:{rej}"),
            ]
        );
        assert_eq!(suggested(&s).key.as_deref(), Some("ABC-80"));
        assert_eq!(
            s.get_session_by_id(rej).unwrap().unwrap().work_rejected,
            vec!["ABC-80".to_string()]
        );
    }

    #[test]
    fn a_prefix_two_trackers_claim_is_never_bound() {
        let (s, t, _) = with_tracker(&["ABC"]);
        let t2 = s
            .add_tracker("jira", "Other", "https://other.atlassian.net")
            .unwrap()
            .id;
        s.set_tracker_probe(
            t2,
            None,
            &crate::store::TrackerConfig {
                key_prefixes: vec!["ABC".into()],
                ..Default::default()
            },
        )
        .unwrap();
        let sid = session(&s, "dev");
        s.link_session_work(sid, WorkTarget::Key("ABC-1"), "manual")
            .unwrap();
        s.upsert_tracker_item(t, &write("1", "ABC-1", ("To Do", "todo")))
            .unwrap();
        assert!(s.unbound_ref_keys(t, 10).unwrap().is_empty());
        assert!(s.bind_tracker_refs(t).unwrap().is_empty());
        assert_eq!(
            s.get_session_by_id(sid)
                .unwrap()
                .unwrap()
                .work
                .unwrap()
                .item_id,
            None
        );
        // Two trackers with the same key: lookup never guesses.
        s.upsert_tracker_item(t2, &write("99", "ABC-1", ("To Do", "todo")))
            .unwrap();
        assert!(s.tracker_item_for_key("ABC-1").unwrap().is_none());
    }

    /// A removed tracker's rows stay for the links that point at them, but
    /// neither shadow the same site re-added (its fresh id) in a key lookup
    /// — the cache's or `work_item_by_key`'s, which the card, resume,
    /// handover and the org gate read — nor show up beside the new rows in
    /// the listing, nor make a key "known" to detection on their own.
    #[test]
    fn a_removed_trackers_rows_do_not_shadow_the_re_added_tracker() {
        let (s, t, _) = with_tracker(&["ABC"]);
        let old = s
            .upsert_tracker_item(t, &write("1", "ABC-1", ("To Do", "todo")))
            .unwrap()
            .id;
        s.upsert_tracker_item(t, &write("2", "ABC-2", ("To Do", "todo")))
            .unwrap();
        let sid = session(&s, "dev");
        s.link_session_work(sid, WorkTarget::Item(old), "manual")
            .unwrap();
        assert!(s.work_key_known("ABC-2").unwrap());
        assert!(s.remove_tracker(t).unwrap());
        assert!(
            s.tracker_item_for_key("ABC-1").unwrap().is_none(),
            "an orphan is not the cache"
        );
        assert!(s.tracker_items(None).unwrap().is_empty());
        // The orphan still reads by key while nothing else carries it (the
        // link above needs it), but an unlinked one no longer makes its key
        // known.
        assert_eq!(s.work_item_by_key("ABC-1").unwrap().unwrap().id, old);
        assert!(!s.work_key_known("ABC-2").unwrap());
        // The link still reads its item.
        assert_eq!(
            s.get_session_by_id(sid)
                .unwrap()
                .unwrap()
                .work
                .unwrap()
                .item_id,
            Some(old)
        );
        let t2 = s
            .add_tracker("jira", "Acme again", "https://acme.atlassian.net")
            .unwrap()
            .id;
        assert_ne!(t2, t);
        let fresh = s
            .upsert_tracker_item(t2, &write("1", "ABC-1", ("Doing", "in_progress")))
            .unwrap()
            .id;
        assert_ne!(fresh, old);
        assert_eq!(s.tracker_item_for_key("ABC-1").unwrap().unwrap().id, fresh);
        assert_eq!(
            s.work_item_by_key("ABC-1").unwrap().unwrap().id,
            fresh,
            "the orphan (lower id) does not shadow the re-added tracker's row"
        );
        let listed: Vec<i64> = s
            .tracker_items(None)
            .unwrap()
            .into_iter()
            .map(|(i, _)| i.id)
            .collect();
        assert_eq!(listed, vec![fresh]);
        s.upsert_tracker_item(t2, &write("2", "ABC-2", ("To Do", "todo")))
            .unwrap();
        assert!(s.work_key_known("ABC-2").unwrap());
    }

    #[test]
    fn view_membership_is_exact_on_a_full_listing_and_additive_otherwise() {
        let (s, t, _) = with_tracker(&["ABC"]);
        let a = s
            .upsert_tracker_item(t, &write("1", "ABC-1", ("To Do", "todo")))
            .unwrap();
        let b = s
            .upsert_tracker_item(t, &write("2", "ABC-2", ("To Do", "todo")))
            .unwrap();
        s.set_view_members(t, "filter:9", &["1".into()], true)
            .unwrap();
        s.set_view_members(t, "filter:9", &["2".into()], false)
            .unwrap();
        assert_eq!(s.work_item_meta(a.id).unwrap().views, vec!["filter:9"]);
        assert_eq!(s.work_item_meta(b.id).unwrap().views, vec!["filter:9"]);
        s.set_view_members(t, "filter:9", &["2".into()], true)
            .unwrap();
        assert!(s.work_item_meta(a.id).unwrap().views.is_empty());
    }

    #[test]
    fn a_status_move_is_journaled_on_the_live_conversation() {
        let (s, t, _) = with_tracker(&["ABC"]);
        let sid = session(&s, "dev");
        s.conn
            .execute(
                "UPDATE sessions SET claude_session_id = 'c-1' WHERE id = ?1",
                [sid],
            )
            .unwrap();
        let item = s
            .upsert_tracker_item(t, &write("1", "ABC-1", ("To Do", "todo")))
            .unwrap();
        s.link_session_work(sid, WorkTarget::Item(item.id), "manual")
            .unwrap();
        assert_eq!(
            s.journal_status_change(item.id, Some("ABC-1"), "To Do", "Done")
                .unwrap(),
            1
        );
        let body: String = s
            .conn
            .query_row(
                "SELECT body FROM work_journal WHERE kind = 'status_change'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(body, "ABC-1: To Do → Done");
    }

    // ── tracker per-item tolerance (2026-09-26): a poison item's savepoint
    //    must not leak a write, or an event for it, past its own rollback ──

    #[test]
    fn upsert_or_skip_rolls_back_only_the_poisoned_item_and_emits_nothing_for_it() {
        let (s, t, bus) = with_tracker(&["ABC"]);
        s.conn_for_test()
            .execute_batch(
                "CREATE TEMP TRIGGER poison_insert BEFORE INSERT ON work_items \
                 WHEN NEW.external_id = 'poison' \
                 BEGIN SELECT RAISE(ABORT, 'poison'); END;",
            )
            .unwrap();
        // `upsert_tracker_item_or_skip` must run inside `Store::atomically`
        // (debug-asserted): its rollback path discards events the bus is
        // holding on the outer scope's behalf.
        let (poisoned, good) = s
            .atomically(|s| {
                let poisoned = s
                    .upsert_tracker_item_or_skip(t, &write("poison", "ABC-9", ("To Do", "todo")))
                    .unwrap();
                // The connection is left clean: a good item right after
                // the poisoned one, in the same transaction, still works.
                let good = s
                    .upsert_tracker_item_or_skip(t, &write("1", "ABC-1", ("To Do", "todo")))
                    .unwrap();
                Ok((poisoned, good))
            })
            .unwrap();
        assert!(
            matches!(poisoned, ItemUpsertOutcome::Skipped(ref m) if m.contains("poison")),
            "a per-item SQL failure is tolerated, not Err: {poisoned:?}"
        );
        assert!(matches!(good, ItemUpsertOutcome::Stored(_)), "{good:?}");
        assert_eq!(
            bus.names(),
            vec!["work:item"],
            "no event for the poison item, one for the good item: {:?}",
            bus.names()
        );
        assert!(
            s.tracker_item_for_key("ABC-9").unwrap().is_none(),
            "the poisoned item's row must not exist"
        );
    }

    /// The upsert and its status-change journal row share one savepoint: a
    /// failure in the journal write, which comes AFTER the upsert already
    /// wrote (and queued a `work:item` event while inside `atomically`'s
    /// held scope), rolls the upsert back too — and discards the
    /// already-queued event with it. Before this task, the journal write
    /// was best-effort and a failure there left the upsert committed; the
    /// brief now asks for the two to live or die together.
    #[test]
    fn upsert_or_skip_rolls_back_the_upsert_when_the_journal_write_after_it_fails() {
        let (s, t, bus) = with_tracker(&["ABC"]);
        let sid = session(&s, "dev");
        s.conn
            .execute(
                "UPDATE sessions SET claude_session_id = 'c-1' WHERE id = ?1",
                [sid],
            )
            .unwrap();
        let item = s
            .upsert_tracker_item(t, &write("1", "ABC-1", ("To Do", "todo")))
            .unwrap();
        s.link_session_work(sid, WorkTarget::Item(item.id), "manual")
            .unwrap();
        bus.take();
        s.conn_for_test()
            .execute_batch(
                "CREATE TEMP TRIGGER poison_journal BEFORE INSERT ON work_journal \
                 BEGIN SELECT RAISE(ABORT, 'poison journal'); END;",
            )
            .unwrap();
        // Run nested inside `atomically`, as the real batch does: the
        // upsert's `work:item` (and `session:updated`) emit is held there,
        // not delivered immediately, which is exactly what must be undone.
        let out = s
            .atomically(|s| {
                Ok(
                    s.upsert_tracker_item_or_skip(t, &write("1", "ABC-1", ("Done", "done")))
                        .unwrap(),
                )
            })
            .unwrap();
        assert!(
            matches!(out, ItemUpsertOutcome::Skipped(_)),
            "the item's savepoint must roll back when its journal write fails: {out:?}"
        );
        assert!(
            bus.names().is_empty(),
            "the upsert's own already-queued event must not survive the \
             item's rollback: {:?}",
            bus.names()
        );
        let row = s.get_work_item(item.id).unwrap().unwrap();
        assert_eq!(
            row.status_category, "todo",
            "the upsert itself rolls back together with the journal write"
        );
    }

    /// A lost OUTER transaction (SQLite rolled the whole thing back, not
    /// just the item's savepoint) is not a per-item failure: it must
    /// propagate as `Err`, matching `Store::ensure_in_tx`'s contract.
    #[test]
    fn upsert_or_skip_propagates_a_lost_outer_transaction() {
        let (s, t, _bus) = with_tracker(&["ABC"]);
        s.conn_for_test()
            .execute_batch(
                "CREATE TEMP TRIGGER lose_tx BEFORE INSERT ON work_items \
                 WHEN NEW.external_id = 'boom' \
                 BEGIN SELECT RAISE(ROLLBACK, 'lost'); END;",
            )
            .unwrap();
        let err = s
            .atomically(|s| {
                s.upsert_tracker_item_or_skip(t, &write("boom", "ABC-9", ("To Do", "todo")))
            })
            .unwrap_err();
        assert!(
            err.message.contains("rolled back"),
            "names the lost transaction: {err:?}"
        );
        assert!(
            s.conn_for_test().is_autocommit(),
            "no transaction left open"
        );
    }
}
