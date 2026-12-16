//! Pull requests (redesign step 6.4): Work › Pull requests and the control
//! API's `prs { action: list }`. Reconcile records every PR a session's
//! branch has had (`store::pull_requests`); this answers them, newest change
//! first, to whoever may see the session that opened each one.

use crate::ipc_error::{codes, lock, IpcError};
use crate::service::view_scope::ViewScope;
use crate::store::{PullRequestRow, Store};
use serde::{Deserialize, Serialize};
use std::sync::Mutex;

/// Most rows one list answers.
pub const PRS_MAX_LIMIT: u32 = 500;
const PRS_DEFAULT_LIMIT: u32 = 200;

/// `prs { action, state?, project_id?, limit? }`.
#[derive(Debug, Clone, Serialize, Deserialize, rmcp::schemars::JsonSchema)]
#[schemars(crate = "rmcp::schemars", rename = "PrsParams")]
pub struct PrsArgs {
    /// list.
    #[serde(default = "default_action")]
    pub action: String,
    /// open | merged | closed | all (default all).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// Only this project's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<i64>,
    /// ≤ 500 (default 200).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

fn default_action() -> String {
    "list".into()
}

impl Default for PrsArgs {
    fn default() -> Self {
        PrsArgs {
            action: default_action(),
            state: None,
            project_id: None,
            limit: None,
        }
    }
}

/// What `prs { action: list }` answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrList {
    pub items: Vec<PullRequestRow>,
    /// Every visible row the filters match, before `limit`.
    pub total: u32,
}

fn states(state: Option<&str>) -> Result<&'static [&'static str], IpcError> {
    Ok(match state.map(str::trim).unwrap_or("all") {
        "" | "all" => &[],
        "open" => &["OPEN"],
        "merged" => &["MERGED"],
        "closed" => &["CLOSED"],
        other => {
            return Err(IpcError::new(
                codes::E_INVALID,
                format!("state {other:?}: open, merged, closed or all"),
            ))
        }
    })
}

/// May `scope` see this PR? Through the session that opened it, by the same
/// rule as the session row; a PR whose session is gone is seen only by the
/// hub's own unnarrowed reader or the one person of a one-person hub.
pub(crate) fn visible(s: &Store, scope: &ViewScope, pr: &PullRequestRow) -> Result<bool, IpcError> {
    Ok(visible_with_diffstat(s, scope, pr)?.is_some())
}

/// What the list adds to a stored PR row from its opening session: the
/// diffstat (lines added, removed) and the mission that started it.
#[derive(Default)]
struct Extras {
    additions: Option<u32>,
    deletions: Option<u32>,
    mission: Option<(i64, String)>,
}

/// [`visible`], answering what the opening session adds when it is: the
/// diffstat, read from its probe while that session's PR is still this one
/// (gap plan G3.10), and its mission when a mission started it and `scope`
/// may see that mission (G7.8). `None` = not visible.
fn visible_with_diffstat(
    s: &Store,
    scope: &ViewScope,
    pr: &PullRequestRow,
) -> Result<Option<Extras>, IpcError> {
    let row = match pr.session_id {
        Some(id) => s.get_session_by_id(id)?,
        None => None,
    };
    Ok(match row {
        Some(row) if scope.sees_session_row(&row).is_visible() => {
            let ev = row
                .pr_evidence
                .as_ref()
                .filter(|_| row.pr_url.as_deref() == Some(pr.url.as_str()));
            let mission = match (row.origin.as_deref(), row.origin_ref.as_deref()) {
                (Some("mission"), Some(r)) => match r.parse::<i64>().ok() {
                    Some(id) => match s.get_mission(id)? {
                        Some(m) if crate::service::work::missions::sees_mission(s, scope, &m)? => {
                            Some((m.id, m.name))
                        }
                        _ => None,
                    },
                    None => None,
                },
                _ => None,
            };
            Some(Extras {
                additions: ev.and_then(|e| e.additions),
                deletions: ev.and_then(|e| e.deletions),
                mission,
            })
        }
        Some(_) => None,
        // The opener's row is gone (the normal end of a session): the PR
        // stays its opener's person's (w17-3), besides the hub's own reader
        // and the one person of a one-person hub.
        None => (scope.is_unrestricted()
            || scope.is_sole_person()
            || matches!(
                (s.pr_opener_person(pr.id)?, scope.person),
                (Some(o), Some(p)) if o == p
            ))
        .then(Extras::default),
    })
}

pub fn list(store: &Mutex<Store>, scope: &ViewScope, args: &PrsArgs) -> Result<PrList, IpcError> {
    if args.action != "list" {
        return Err(IpcError::new(
            codes::E_INVALID,
            format!("prs: unknown action {:?} (list)", args.action),
        ));
    }
    let wanted = states(args.state.as_deref())?;
    let limit = args
        .limit
        .unwrap_or(PRS_DEFAULT_LIMIT)
        .clamp(1, PRS_MAX_LIMIT) as usize;
    let s = lock(store)?;
    let mut items = Vec::new();
    for pr in s.list_pull_requests(wanted)? {
        if args.project_id.is_some_and(|p| pr.project_id != Some(p)) {
            continue;
        }
        if let Some(x) = visible_with_diffstat(&s, scope, &pr)? {
            let (mission_id, mission_name) = x.mission.unzip();
            items.push(PullRequestRow {
                additions: x.additions,
                deletions: x.deletions,
                mission_id,
                mission_name,
                ..pr
            });
        }
    }
    let total = u32::try_from(items.len()).unwrap_or(u32::MAX);
    items.truncate(limit);
    Ok(PrList { items, total })
}

/// How often the orphan refresh runs, at most (review w06-17).
const ORPHAN_REFRESH_EVERY_SECS: i64 = 600;
/// A PR row unchanged this long, with no live session on it, is re-read.
const ORPHAN_STALE_SECS: i64 = 1800;
/// Most PRs one refresh reads: each is a `gh` call on a host.
const ORPHANS_PER_PASS: usize = 5;
const ORPHAN_VIEW_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
/// The fields the refresh reads: the probe's own parser takes them.
const ORPHAN_FIELDS: &str = "url,state,isDraft,mergeStateStatus,headRefOid,reviewDecision,\
                             statusCheckRollup,mergedAt,title,headRefName";

static ORPHANS_RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static ORPHANS_LAST: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

/// When each orphaned PR was last read, so an unchanged row (whose
/// `updated_at` stays old) is not re-read every pass.
fn orphans_checked() -> &'static Mutex<std::collections::HashMap<String, i64>> {
    static CHECKED: std::sync::OnceLock<Mutex<std::collections::HashMap<String, i64>>> =
        std::sync::OnceLock::new();
    CHECKED.get_or_init(Default::default)
}

/// Most open orphans one pass looks at.
const ORPHAN_CANDIDATES: u32 = 500;

/// PURE: the orphans this pass reads, and `checked` brought up to date. The
/// ones read longest ago first (never read: first of all, the stalest row
/// leading), none read inside [`ORPHAN_STALE_SECS`], at most
/// [`ORPHANS_PER_PASS`].
///
/// `checked` is the order, not only a skip (review w07-3): an unchanged
/// row keeps its old `updated_at`, so it stays at the head of the
/// candidates. Forgetting its read after [`ORPHAN_STALE_SECS`] made the
/// same fifteen stalest rows take every pass, and the sixteenth was never
/// read. An entry goes only when its PR is no longer a candidate.
fn pick_orphans(
    candidates: Vec<(String, String)>,
    checked: &mut std::collections::HashMap<String, i64>,
    now: i64,
) -> Vec<(String, String)> {
    checked.retain(|url, _| candidates.iter().any(|(u, _)| u == url));
    let mut due: Vec<(i64, usize, (String, String))> = candidates
        .into_iter()
        .enumerate()
        .filter_map(|(i, c)| {
            let at = checked.get(&c.0).copied();
            at.is_none_or(|at| now - at >= ORPHAN_STALE_SECS)
                .then(|| (at.unwrap_or(i64::MIN), i, c))
        })
        .collect();
    due.sort_by_key(|(at, i, _)| (*at, *i));
    let picks: Vec<(String, String)> = due
        .into_iter()
        .take(ORPHANS_PER_PASS)
        .map(|(_, _, c)| c)
        .collect();
    for (url, _) in &picks {
        checked.insert(url.clone(), now);
    }
    picks
}

/// The reconcile tick's hook: at most every [`ORPHAN_REFRESH_EVERY_SECS`],
/// detached and single-flight, [`refresh_orphans`].
pub fn maybe_refresh_orphans(
    store: &std::sync::Arc<Mutex<Store>>,
    ssh: &std::sync::Arc<crate::ssh::SshClient>,
) {
    use std::sync::atomic::Ordering;
    let now = crate::store::now_unix();
    if now - ORPHANS_LAST.load(Ordering::Acquire) < ORPHAN_REFRESH_EVERY_SECS {
        return;
    }
    if ORPHANS_RUNNING.swap(true, Ordering::AcqRel) {
        return;
    }
    ORPHANS_LAST.store(now, Ordering::Release);
    let store = std::sync::Arc::clone(store);
    let ssh = std::sync::Arc::clone(ssh);
    crate::rt::spawn(async move {
        let _flight = crate::rt::ClearOnDrop::of_static(&ORPHANS_RUNNING);
        let n = refresh_orphans(&store, &*ssh, now).await;
        if n > 0 {
            tracing::info!("[prs] {n} orphaned pull request(s) refreshed");
        }
    });
}

/// Review w06-17: a PR row is refreshed by reconcile only while a live
/// session sits on its branch, so a session killed before the merge left
/// Work › Pull requests on "Open · CI running" for good and `pr_merged`
/// never fired. Re-read up to [`ORPHANS_PER_PASS`] open PRs nothing has
/// refreshed for [`ORPHAN_STALE_SECS`] with `gh pr view <url>` on the host
/// that last saw each, and write what changed. Answers how many changed. A
/// host that is down or a `gh` that fails costs one try per stale period.
pub async fn refresh_orphans(
    store: &Mutex<Store>,
    ssh: &dyn crate::ssh::SshExec,
    now: i64,
) -> usize {
    let candidates = match lock(store).map_err(|e| e.to_string()).and_then(|s| {
        s.orphan_open_pull_requests(now - ORPHAN_STALE_SECS, ORPHAN_CANDIDATES)
            .map_err(|e| e.to_string())
    }) {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!("[prs] orphaned pull requests: {e}");
            return 0;
        }
    };
    let picks = pick_orphans(
        candidates,
        &mut orphans_checked().lock().unwrap_or_else(|p| p.into_inner()),
        now,
    );
    let mut changed = 0;
    for (url, host) in picks {
        if crate::service::pr_shepherd::merge::validate_pr_url(&url).is_err() {
            continue;
        }
        let script = format!(
            "gh pr view {} --json {ORPHAN_FIELDS}",
            crate::shell::quote(&url)
        );
        let out = match crate::ssh::run_shell(ssh, &host, &script, ORPHAN_VIEW_TIMEOUT).await {
            Ok(o) if o.status.success() => o,
            Ok(o) => {
                tracing::debug!(
                    "[prs] gh pr view {url} on {host}: {}",
                    String::from_utf8_lossy(&o.stderr).trim()
                );
                continue;
            }
            Err(e) => {
                tracing::debug!("[prs] gh pr view {url} on {host}: {e}");
                continue;
            }
        };
        let info =
            crate::service::outcome::pr_info_from_json(&String::from_utf8_lossy(&out.stdout));
        let (Some(seen), Some(ev)) = (info.pr_url.as_deref(), info.evidence.as_ref()) else {
            continue;
        };
        if seen != url {
            continue;
        }
        let wrote = lock(store).map_err(|e| e.to_string()).and_then(|s| {
            s.refresh_pull_request(&url, info.ci_status.as_deref(), ev, now)
                .map_err(|e| e.to_string())
        });
        match wrote {
            Ok(true) => changed += 1,
            Ok(false) => {}
            Err(e) => tracing::warn!("[prs] refresh {url}: {e}"),
        }
    }
    // An orphan's row has no live session whose row event would tell an
    // open Pull requests page (review w30-6): one cheap `work:changed`
    // (`what: "prs"`, ids only) says the PR list moved.
    if changed > 0 {
        if let Ok(s) = lock(store) {
            s.emit_work_changed(crate::events::WorkChanged {
                what: "prs".into(),
                task_id: None,
                rule_id: None,
                view_id: None,
            });
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::outcome::PrEvidence;
    use crate::store::PrSeenBy;

    /// Review w07-3: twenty open PRs whose sessions are gone and that never
    /// change. Every one is read, not the fifteen stalest for ever.
    #[test]
    fn every_unchanged_orphan_gets_its_turn() {
        let candidates: Vec<(String, String)> = (1..=20)
            .map(|n| (format!("https://github.com/o/r/pull/{n}"), "h".to_string()))
            .collect();
        let mut checked = std::collections::HashMap::new();
        let mut reads: std::collections::HashMap<String, usize> = Default::default();
        for pass in 0..8 {
            let now = 10_000 + pass * ORPHAN_REFRESH_EVERY_SECS;
            let picks = pick_orphans(candidates.clone(), &mut checked, now);
            assert!(picks.len() <= ORPHANS_PER_PASS);
            for (url, _) in picks {
                *reads.entry(url).or_default() += 1;
            }
        }
        for (url, _) in &candidates {
            assert!(reads.get(url).is_some_and(|n| *n >= 1), "{url}: {reads:?}");
        }
        // The stalest rows come round again only after the rest were read.
        assert_eq!(reads["https://github.com/o/r/pull/1"], 2);
        // A PR that left the candidates (merged, or refreshed by a session)
        // is forgotten.
        pick_orphans(candidates[..3].to_vec(), &mut checked, 99_000);
        assert_eq!(checked.len(), 3);
    }

    fn seed(s: &Store, n: i64, state: &str, session_id: i64, project_id: Option<i64>, at: i64) {
        let ev = PrEvidence {
            state: Some(state.into()),
            ..PrEvidence::default()
        };
        Store::upsert_pull_request_in_tx(
            s.conn_ref(),
            &format!("https://github.com/o/r/pull/{n}"),
            None,
            Some(&ev),
            PrSeenBy {
                session_id,
                session_name: "s",
                host_alias: "trn",
                project_id,
            },
            at,
        )
        .unwrap();
    }

    /// Review w06-17: an open PR no live session shows is re-read with
    /// `gh pr view` on the host that saw it, once per stale period.
    #[tokio::test]
    async fn an_orphaned_open_pr_is_refreshed_from_github() {
        use crate::ssh_fake::{FakeSsh, Match, Reply};
        let st = Mutex::new(Store::open_in_memory().unwrap());
        seed(&st.lock().unwrap(), 9001, "OPEN", 10, None, 100);
        seed(&st.lock().unwrap(), 9002, "OPEN", 11, None, 99_000);
        let fake = FakeSsh::new();
        fake.on_host(
            "trn",
            Match::script_contains("gh pr view"),
            Reply::ok(
                r#"{"url":"https://github.com/o/r/pull/9001","state":"MERGED",
                    "mergedAt":"2026-12-01T10:00:00Z","headRefOid":"abc1234",
                    "isDraft":false,"statusCheckRollup":[]}"#,
            ),
        );
        let now = 100_000;
        assert_eq!(refresh_orphans(&st, &fake, now).await, 1);
        let row = st
            .lock()
            .unwrap()
            .pull_request_by_url("https://github.com/o/r/pull/9001")
            .unwrap()
            .unwrap();
        assert_eq!(row.state, "MERGED");
        assert!(row.merged_at.is_some());
        // The fresh row (9002) was not read; nothing is read twice.
        assert_eq!(fake.calls().len(), 1);
        assert_eq!(refresh_orphans(&st, &fake, now + 60).await, 0);
        assert_eq!(fake.calls().len(), 1);
    }

    fn args(state: Option<&str>) -> PrsArgs {
        PrsArgs {
            state: state.map(str::to_string),
            ..PrsArgs::default()
        }
    }

    #[test]
    fn the_list_filters_by_state_and_project_and_counts_before_the_limit() {
        let st = Mutex::new(Store::open_in_memory().unwrap());
        {
            let s = st.lock().unwrap();
            seed(&s, 1, "OPEN", 10, Some(1), 100);
            seed(&s, 2, "MERGED", 11, Some(1), 200);
            seed(&s, 3, "CLOSED", 12, Some(2), 300);
            seed(&s, 4, "OPEN", 13, Some(2), 400);
        }
        let all = ViewScope::internal();
        let n = |l: &PrList| {
            l.items
                .iter()
                .map(|p| p.number.unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(n(&list(&st, &all, &args(None)).unwrap()), vec![4, 3, 2, 1]);
        assert_eq!(
            n(&list(&st, &all, &args(Some("open"))).unwrap()),
            vec![4, 1]
        );
        assert_eq!(n(&list(&st, &all, &args(Some("merged"))).unwrap()), vec![2]);
        let p1 = PrsArgs {
            project_id: Some(1),
            ..args(Some("all"))
        };
        assert_eq!(n(&list(&st, &all, &p1).unwrap()), vec![2, 1]);
        let one = PrsArgs {
            limit: Some(1),
            ..args(None)
        };
        let page = list(&st, &all, &one).unwrap();
        assert_eq!((n(&page), page.total), (vec![4], 4));
        assert!(list(&st, &all, &args(Some("draft"))).is_err());
        let bad = PrsArgs {
            action: "merge".into(),
            ..PrsArgs::default()
        };
        assert!(list(&st, &all, &bad).is_err(), "list is the only action");
    }

    fn device_of(st: &Mutex<Store>, person: i64) -> ViewScope {
        use crate::mcp::auth::{Caller, ClientRef, TokenMode};
        let caller = Caller {
            host_alias: None,
            client: Some(ClientRef {
                id: 0,
                name: format!("device-of-{person}"),
                trusted: true,
                org_id: None,
                person_id: Some(person),
            }),
            mode: TokenMode::Full,
            pane: None,
            is_personal_owner: false,
            is_fleet_admin: false,
            api: None,
        };
        caller.view_scope(&st.lock().unwrap()).unwrap()
    }

    /// w17-3: a PR whose opening session's row is deleted stays its
    /// opener's person's, and nobody else's.
    #[test]
    fn a_pr_outlives_its_session_for_the_openers_person() {
        let st = Mutex::new(Store::open_in_memory().unwrap());
        {
            let s = st.lock().unwrap();
            s.insert_host("trn", None).unwrap();
            let a = s
                .upsert_session("a", "trn", None, None, 1, 1, "running", None)
                .unwrap();
            s.conn_ref()
                .execute("UPDATE sessions SET owner_person_id = 7 WHERE id = ?1", [a])
                .unwrap();
            seed(&s, 1, "MERGED", a, None, 100);
            s.delete_session(a).unwrap();
        }
        let n = |v: &ViewScope| list(&st, v, &args(None)).unwrap().items.len();
        assert_eq!(n(&device_of(&st, 7)), 1, "the opener's person keeps it");
        assert_eq!(n(&device_of(&st, 8)), 0, "another person does not");
        assert_eq!(n(&ViewScope::internal()), 1);
    }

    /// Gap plan G3.10: a row carries its diffstat from the opening
    /// session's probe, and only while that session is still on this PR.
    #[test]
    fn the_diffstat_comes_from_the_opening_sessions_probe_of_that_pr() {
        let st = Mutex::new(Store::open_in_memory().unwrap());
        {
            let s = st.lock().unwrap();
            s.insert_host("trn", None).unwrap();
            let a = s
                .upsert_session("a", "trn", None, None, 1, 1, "running", None)
                .unwrap();
            let b = s
                .upsert_session("b", "trn", None, None, 1, 1, "running", None)
                .unwrap();
            let ev = r#"{"additions":18,"deletions":6}"#;
            for (id, n) in [(a, 1), (b, 9)] {
                s.conn_ref()
                    .execute(
                        "UPDATE sessions SET pr_url = ?1, pr_evidence = ?2 WHERE id = ?3",
                        rusqlite::params![format!("https://github.com/o/r/pull/{n}"), ev, id],
                    )
                    .unwrap();
            }
            seed(&s, 1, "OPEN", a, None, 100);
            // b has moved on to PR 9: its probe says nothing about PR 2.
            seed(&s, 2, "MERGED", b, None, 200);
        }
        let l = list(&st, &ViewScope::internal(), &args(None)).unwrap();
        let stat = |n: i64| {
            let p = l.items.iter().find(|p| p.number == Some(n)).unwrap();
            (p.additions, p.deletions)
        };
        assert_eq!(stat(1), (Some(18), Some(6)));
        assert_eq!(stat(2), (None, None));
        let json = serde_json::to_value(&l.items[0]).unwrap();
        assert!(json.get("additions").is_none(), "unknown is left out");
    }

    /// Gap plan G7.8: a PR a mission's session opened says which mission,
    /// and one a person's session opened says nothing.
    #[test]
    fn a_pr_names_the_mission_whose_session_opened_it() {
        let st = Mutex::new(Store::open_in_memory().unwrap());
        {
            let s = st.lock().unwrap();
            s.insert_host("trn", None).unwrap();
            let m = s
                .create_mission(
                    &crate::store::NewMission {
                        org_id: None,
                        owner_person_id: None,
                        root_item_id: None,
                        name: "Hub federation v2",
                        goal: "pair two hubs",
                        non_goals: None,
                        done_when: &[],
                        mode: None,
                        level: None,
                    },
                    "test",
                )
                .unwrap();
            let a = s
                .upsert_session("a", "trn", None, None, 1, 1, "running", None)
                .unwrap();
            let b = s
                .upsert_session("b", "trn", None, None, 1, 1, "running", None)
                .unwrap();
            s.set_session_origin(a, &crate::store::SessionOrigin::mission(m.id))
                .unwrap();
            seed(&s, 1, "OPEN", a, None, 100);
            seed(&s, 2, "OPEN", b, None, 200);
        }
        let l = list(&st, &ViewScope::internal(), &args(None)).unwrap();
        let from = |n: i64| {
            let p = l.items.iter().find(|p| p.number == Some(n)).unwrap();
            p.mission_name.clone()
        };
        assert_eq!(from(1).as_deref(), Some("Hub federation v2"));
        assert_eq!(from(2), None);
        let json =
            serde_json::to_value(l.items.iter().find(|p| p.number == Some(2)).unwrap()).unwrap();
        assert!(json.get("mission_name").is_none(), "no mission is left out");
    }

    #[test]
    fn a_narrowed_scope_sees_no_pr_whose_session_it_cannot_see() {
        let st = Mutex::new(Store::open_in_memory().unwrap());
        seed(&st.lock().unwrap(), 1, "OPEN", 999, None, 100);
        let narrowed =
            crate::service::view_scope::org_only_view(&crate::service::orgs::OrgScope::Org {
                org: 42,
                sees_unassigned: false,
            });
        assert!(list(&st, &narrowed, &args(None)).unwrap().items.is_empty());
        assert_eq!(
            list(&st, &ViewScope::internal(), &args(None))
                .unwrap()
                .total,
            1
        );
    }
}
