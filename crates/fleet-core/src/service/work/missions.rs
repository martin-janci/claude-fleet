//! Missions on the MCP surface and the desktop (orchestration O1, design
//! 2026-10-07 §4.1, §9). "Mission" in the UI, `orchestration_projects` in
//! the store.
//!
//! * Reads join `work`: `missions` (the ones this caller may read) and
//!   `mission` (one, with its member items, its latest events and the
//!   derived loop phase).
//! * Writes join `work_link`: `mission_save` (create, or change with
//!   `expected_version`), `mission_state`, `mission_repo`, `mission_item`,
//!   `mission_delete`. A per-host token is refused at the tool layer: a
//!   session does not run missions, a person does.
//!
//! **Who may read a mission:** the org boundary first, for everyone
//! (`OrgScope::sees_org` of the mission's org); then its owner, the hub's
//! own reader, the one person of a single-person hub for an unowned
//! mission ([`ViewScope::may_own_person_row`]), and a live member of the
//! mission's org. A session with an open run on one of its members reads
//! it too (`reads_as_worker`), for as long as the run is open. **Who may
//! change it:** the people above, except that of the org's members only an
//! admin may; never a worker. Anyone else gets exactly the answer of an id
//! that does not exist (`orgs::not_found`).

use super::WorkLinkArgs;
use crate::ipc_error::{codes, lock, IpcError};
use crate::service::orgs;
use crate::service::view_scope::ViewScope;
use crate::store::{
    MissionEventRow, MissionPatch, MissionRow, NewMission, PullRequestRow, Store, WorkItemRow,
};
use serde::{Deserialize, Serialize};
use std::sync::Mutex;

/// Events a `mission` read carries; older ones are paged with
/// `before_event`.
pub const MISSION_EVENTS_PAGE: usize = 50;

/// `work_link { action: mission_save, mission }`: the fields a person
/// writes. On a create, `name` and `goal` are required and `org_id`
/// places the mission (0 or absent: none); on a change every field is
/// optional, an empty `non_goals` clears it, and `org_id` is refused (a
/// mission does not move between orgs in O1).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MissionInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub non_goals: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done_when: Option<Vec<String>>,
    /// finite | continuous
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// 0..=3
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org_id: Option<i64>,
    /// What it asks of its loop (O4), a `MissionPolicy` object with every
    /// key optional. On a create a key left out takes the default; on a
    /// change it keeps the mission's own value (kept as raw JSON so the two
    /// can be told apart: `MissionPolicy` fills every missing key).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<serde_json::Value>,
}

/// `policy` laid over `base` key by key (`base` None: the defaults), then
/// decoded. A key `policy` leaves out keeps `base`'s value.
pub(crate) fn policy_over(
    base: Option<&crate::store::MissionPolicy>,
    policy: &serde_json::Value,
) -> Result<crate::store::MissionPolicy, IpcError> {
    let serde_json::Value::Object(keys) = policy else {
        return Err(IpcError::new(
            codes::E_INVALID,
            "a mission's policy is an object of the fields to set",
        ));
    };
    let mut merged = match base {
        Some(b) => {
            serde_json::to_value(b).map_err(|e| IpcError::new(codes::E_SERIALIZE, e.to_string()))?
        }
        None => serde_json::Value::Object(serde_json::Map::new()),
    };
    if let serde_json::Value::Object(m) = &mut merged {
        for (k, v) in keys {
            m.insert(k.clone(), v.clone());
        }
    }
    serde_json::from_value(merged)
        .map_err(|e| IpcError::new(codes::E_INVALID, format!("mission policy: {e}")))
}

/// `work { action: mission, mission_id }`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissionDetail {
    pub mission: MissionRow,
    /// The member items this caller may see, root first.
    #[serde(default)]
    pub items: Vec<WorkItemRow>,
    /// Newest first, at most [`MISSION_EVENTS_PAGE`].
    #[serde(default)]
    pub events: Vec<MissionEventRow>,
    /// The loop's phase, derived and never stored (§4.5): `running` (a
    /// member has an open run), `blocked` (nothing is ready and something
    /// failed or waits outside) or `waiting`, for an active mission only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    /// The dependency graph over `items`: each one's derived state and
    /// wave (orchestration O2).
    #[serde(default)]
    pub graph: super::graph::MissionGraph,
    /// Whether this caller may change it: the UI's buttons, not a fence.
    #[serde(default)]
    pub may_change: bool,
    /// Its loop (orchestration O4–O6): the next steps, the confirm queue,
    /// the autonomy that applies and what its workers spent. `None` for a
    /// draft or a finished mission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<super::orchestrate::MissionPlan>,
    /// What a finished mission leaves (Orbit Fleet G3.7): its live sessions
    /// and its pull requests. Absent unless the mission is finished, and
    /// from an older hub.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finish: Option<MissionFinish>,
    /// The sessions running on its member items that this caller may see,
    /// in every state (a running mission's workers included): what the
    /// detail's Sessions list opens. Empty, and absent, from an older hub.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sessions: Vec<FinishSession>,
    /// Where its runs and its time went (lanes design L0), over the
    /// members this caller may see. Absent from an older hub.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stats: Option<stats::MissionStats>,
    /// Its lanes (lanes design L2), each with the members of `items` it
    /// holds. Empty, and absent, for a mission with none and from an older
    /// hub.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lanes: Vec<crate::store::MissionLaneRow>,
    /// What each member this caller may see says it changes (lanes design
    /// L5), by item id; only members that say. Absent from an older hub.
    #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub touches: std::collections::HashMap<i64, Vec<String>>,
    /// The planner's open wait, when its newest word (of its runs and
    /// waits, read apart from the rest of the log) is a usage-limit wait
    /// (review r9: `events` is one page of every kind, so a busy log hid
    /// it). Always sent, `null` when not waiting, so a client tells this
    /// hub from an older one that leaves it out. The outer `None` is that
    /// older hub's answer read back (hub client mode routes this struct
    /// typed): the key stays out again, so the client still reads `events`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    pub limit_wait: Option<Option<super::orchestrate::limit::LimitWait>>,
}

/// A key that is there, `null` included, is `Some`: only an absent key
/// (`#[serde(default)]`) reads as `None`.
fn present<'de, D, T>(d: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(d).map(Some)
}

/// A finished mission's leftovers, as far as the caller may see them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissionFinish {
    /// The sessions still running on its member items: what "Archive N
    /// sessions" ends. Each is ended through the session's own Clean up
    /// (`discard_kill_session`, or the agent's safe remove when its tree is
    /// dirty), so its person fence is the session's.
    #[serde(default)]
    pub sessions: Vec<FinishSession>,
    /// The pull requests its work opened, newest change first.
    #[serde(default)]
    pub prs: Vec<PullRequestRow>,
}

/// One live session on a mission's member item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FinishSession {
    pub session_id: i64,
    /// The member item it works on.
    pub item_id: i64,
    pub host_alias: String,
    pub tmux_name: String,
    pub kind: String,
    /// Its own worktree's size in kB, from the host probe's last
    /// measurement (G1.9): what archiving it frees. Absent until measured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_kb: Option<i64>,
}

fn not_found(id: i64) -> IpcError {
    orgs::not_found("mission", id)
}

/// The org role `scope`'s person holds in `org`, if both exist.
fn role_in(s: &Store, scope: &ViewScope, org: Option<i64>) -> Result<Option<String>, IpcError> {
    match (org, scope.person) {
        (Some(o), Some(p)) => s.org_role(o, p),
        _ => Ok(None),
    }
}

/// May `scope` read `m`?
pub fn sees_mission(s: &Store, scope: &ViewScope, m: &MissionRow) -> Result<bool, IpcError> {
    if scope.may_own_person_row(m.org_id, m.owner_person_id) {
        return Ok(true);
    }
    Ok(scope.org.sees_org(m.org_id) && role_in(s, scope, m.org_id)?.is_some())
}

/// May `scope` change `m`?
pub fn may_change_mission(s: &Store, scope: &ViewScope, m: &MissionRow) -> Result<bool, IpcError> {
    if scope.may_own_person_row(m.org_id, m.owner_person_id) {
        return Ok(true);
    }
    Ok(scope.org.sees_org(m.org_id)
        && role_in(s, scope, m.org_id)?.as_deref() == Some(crate::store::ROLE_ADMIN))
}

/// May `scope` read `m` as one of its workers? The session its pane proves
/// has an open run on a member item, inside the org boundary. A worker is a
/// per-host token and names no person, so [`sees_mission`] never passes for
/// it; without this the session a mission started cannot read the plan it
/// was started on. A read only, and only while the run is open: every other
/// caller of [`sees_mission`] (cards, pull requests, runs) keeps the person
/// rule, and [`may_change_mission`] is untouched.
fn reads_as_worker(s: &Store, scope: &ViewScope, m: &MissionRow) -> Result<bool, IpcError> {
    let Some(session) = scope.proven_session else {
        return Ok(false);
    };
    Ok(scope.org.sees_org(m.org_id) && s.is_open_worker_of_mission(session, m.id)?)
}

/// The mission, if `scope` may read it.
pub(super) fn visible(s: &Store, scope: &ViewScope, id: i64) -> Result<MissionRow, IpcError> {
    match s.get_mission(id)? {
        Some(m) if sees_mission(s, scope, &m)? || reads_as_worker(s, scope, &m)? => Ok(m),
        _ => Err(not_found(id)),
    }
}

/// The mission, if `scope` may change it. One it may read but not change
/// is `E_FORBIDDEN`; one it may not read is unknown.
pub(super) fn changeable(s: &Store, scope: &ViewScope, id: i64) -> Result<MissionRow, IpcError> {
    let m = visible(s, scope, id)?;
    if may_change_mission(s, scope, &m)? {
        Ok(m)
    } else {
        Err(IpcError::new(
            codes::E_FORBIDDEN,
            format!(
                "{} is its owner's; an admin of its organisation may change it too",
                m.name
            ),
        ))
    }
}

/// The work item, if `scope` may see it.
fn visible_item(s: &Store, scope: &ViewScope, id: i64) -> Result<WorkItemRow, IpcError> {
    match s.get_work_item(id)? {
        Some(i) if crate::service::trackers::tickets::item_visible(&scope.org, s, &i)? => Ok(i),
        _ => Err(orgs::not_found("work item", id)),
    }
}

/// Who an event says acted: the person, else the hub itself.
pub(super) fn actor(scope: &ViewScope) -> String {
    match scope.person {
        Some(p) => format!("person:{p}"),
        None => "fleet".into(),
    }
}

pub(super) fn mission_id(args: &WorkLinkArgs) -> Result<i64, IpcError> {
    args.mission_id.ok_or_else(|| {
        IpcError::new(
            codes::E_INVALID,
            format!("{} needs mission_id", args.action),
        )
    })
}

/// `work { action: missions }`.
pub fn missions(store: &Mutex<Store>, scope: &ViewScope) -> Result<Vec<MissionRow>, IpcError> {
    let s = lock(store)?;
    let now = crate::store::now_unix();
    let mut out = Vec::new();
    for mut m in s.list_missions()? {
        if sees_mission(&s, scope, &m)? || reads_as_worker(&s, scope, &m)? {
            super::orchestrate::fill_spend(&s, &mut m, now)?;
            out.push(m);
        }
    }
    Ok(out)
}

/// `work { action: missions, waiting: true }`: only the missions that wait
/// on a person, which is all the phone's always-on watcher reads (review
/// w19-2: it fetched every mission ever made, with spend, each minute).
/// Only an active mission can wait, so the others are never read; the
/// caller passes the read pool.
pub fn waiting_missions(
    store: &Mutex<Store>,
    scope: &ViewScope,
) -> Result<Vec<MissionRow>, IpcError> {
    let s = lock(store)?;
    let now = crate::store::now_unix();
    let mut out = Vec::new();
    // A paused mission waits too while a brake's question is open (review
    // 23b w09-1).
    for mut m in s
        .list_missions()?
        .into_iter()
        .filter(|m| m.state == "active" || m.state == "paused")
    {
        if sees_mission(&s, scope, &m)? || reads_as_worker(&s, scope, &m)? {
            super::orchestrate::fill_spend(&s, &mut m, now)?;
            if m.waiting_on.is_some() {
                out.push(m);
            }
        }
    }
    Ok(out)
}

/// `work { action: mission, mission_id, before_event? }`.
pub fn mission(
    store: &Mutex<Store>,
    scope: &ViewScope,
    id: i64,
    before_event: Option<i64>,
) -> Result<MissionDetail, IpcError> {
    let s = lock(store)?;
    let mut mission = visible(&s, scope, id)?;
    super::orchestrate::fill_spend(&s, &mut mission, crate::store::now_unix())?;
    let mut items = Vec::new();
    for i in s.mission_items(id)? {
        if crate::service::trackers::tickets::item_visible(&scope.org, &s, &i)? {
            items.push(i);
        }
    }
    let mut graph = super::graph::build(&s, scope, &items)?;
    // M7: the subagents each latest attempt used, for its task row.
    let now = crate::store::now_unix();
    let ids: Vec<i64> = graph
        .nodes
        .iter()
        .filter_map(|n| n.attempt.as_ref().map(|a| a.task_id))
        .collect();
    let mut used = s.task_subagents(&ids, now)?;
    for a in graph.nodes.iter_mut().filter_map(|n| n.attempt.as_mut()) {
        a.subagents = used.remove(&a.task_id).unwrap_or_default();
    }
    let phase = (mission.state == "active").then(|| graph.phase().to_string());
    let events = s.mission_events(id, before_event, MISSION_EVENTS_PAGE)?;
    let may_change = may_change_mission(&s, scope, &mission)?;
    let plan = super::orchestrate::plan_for(&s, &mission)?;
    let sessions = live_sessions(&s, scope, id)?;
    let stats = Some(mission_stats(&s, &mission, &items)?);
    // Each visible item's status category: lanes and touches show those alone.
    let status: std::collections::HashMap<i64, &str> = items
        .iter()
        .map(|it| (it.id, it.status_category.as_str()))
        .collect();
    let lanes = s
        .mission_lanes(id)?
        .into_iter()
        .map(|mut l| {
            l.item_ids.retain(|i| status.contains_key(i));
            // A lane whose every task is done is done (lanes design L4),
            // derived on read like the mission's phase.
            let done =
                !l.item_ids.is_empty() && l.item_ids.iter().all(|i| status.get(i) == Some(&"done"));
            if done && l.state != "held" {
                l.state = "done".into();
            }
            l
        })
        .collect();
    let limit_wait = Some(super::orchestrate::limit::Words::read(&s, id)?.newest_wait());
    let touches = s
        .mission_touches(id)?
        .into_iter()
        .filter(|(i, _)| status.contains_key(i))
        .collect();
    let finish = if crate::store::MISSION_FINAL_STATES.contains(&mission.state.as_str()) {
        Some(finish(&s, scope, id, sessions.clone())?)
    } else {
        None
    };
    Ok(MissionDetail {
        mission,
        items,
        events,
        phase,
        graph,
        may_change,
        plan,
        finish,
        sessions,
        stats,
        lanes,
        touches,
        limit_wait,
    })
}

/// [`stats::stats`] over `items`' attempts, now.
fn mission_stats(
    s: &Store,
    mission: &MissionRow,
    items: &[WorkItemRow],
) -> Result<stats::MissionStats, IpcError> {
    let mut attempts = Vec::new();
    for i in items {
        attempts.extend(s.tasks_for_item(i.id)?);
    }
    let checkout_of = |sid: i64| {
        s.get_session_by_id(sid)
            .ok()
            .flatten()
            .and_then(|r| r.worktree_id)
    };
    let now = crate::store::now_unix();
    let mut st = stats::stats(items, mission.root_item_id, &attempts, &checkout_of, now);
    st.waits = s.mission_waits(mission.id, now)?;
    let ids: Vec<i64> = attempts.iter().map(|t| t.id).collect();
    st.subagents = s
        .task_subagents(&ids, now)?
        .values()
        .flat_map(|by_type| by_type.values())
        .sum();
    Ok(st)
}

/// The running sessions on mission `id`'s member items that `scope` may
/// see, each behind the session's own fence.
fn live_sessions(s: &Store, scope: &ViewScope, id: i64) -> Result<Vec<FinishSession>, IpcError> {
    let mut sessions = Vec::new();
    for (sid, item_id) in s.mission_live_sessions(id)? {
        let Some(row) = s.get_session_by_id(sid)? else {
            continue;
        };
        if row.status != "running" || !scope.sees_session_row(&row).is_visible() {
            continue;
        }
        let worktree_kb = match row.worktree_id {
            Some(wt) => s.worktree_path(wt)?.and_then(|path| {
                crate::service::sessions::worktree_sizes::size_kb(&row.host_alias, &path)
                    .map(|(kb, _)| kb)
            }),
            None => None,
        };
        sessions.push(FinishSession {
            session_id: row.id,
            item_id,
            host_alias: row.host_alias,
            tmux_name: row.tmux_name,
            kind: row.kind,
            worktree_kb,
        });
    }
    Ok(sessions)
}

/// A finished mission's live sessions and pull requests, each behind the
/// session's own fence: a session the caller may not see is not listed, and
/// a PR is listed only where `prs` would list it.
fn finish(
    s: &Store,
    scope: &ViewScope,
    id: i64,
    sessions: Vec<FinishSession>,
) -> Result<MissionFinish, IpcError> {
    let mut prs = Vec::new();
    for url in s.mission_pr_urls(id)? {
        if let Some(pr) = s.pull_request_by_url(&url)? {
            if crate::service::prs::visible(s, scope, &pr)? {
                prs.push(pr);
            }
        }
    }
    prs.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then(b.id.cmp(&a.id)));
    Ok(MissionFinish { sessions, prs })
}

/// `work_link { action: mission_save, mission, mission_id?, item_id?,
/// expected_version? }`: without `mission_id` a new draft, rooted at
/// `item_id` or at a new native task of the mission's name; with it, a
/// change.
pub fn save(
    args: &WorkLinkArgs,
    store: &Mutex<Store>,
    scope: &ViewScope,
) -> Result<MissionRow, IpcError> {
    let input = args
        .mission
        .as_ref()
        .ok_or_else(|| IpcError::new(codes::E_INVALID, "mission_save needs mission"))?;
    match args.mission_id {
        Some(id) => update(args, input, store, scope, id),
        None => create(args, input, store, scope),
    }
}

fn create(
    args: &WorkLinkArgs,
    input: &MissionInput,
    store: &Mutex<Store>,
    scope: &ViewScope,
) -> Result<MissionRow, IpcError> {
    let name = input
        .name
        .as_deref()
        .ok_or_else(|| IpcError::new(codes::E_INVALID, "a new mission needs name"))?;
    let goal = input
        .goal
        .as_deref()
        .ok_or_else(|| IpcError::new(codes::E_INVALID, "a new mission needs goal"))?;
    let s = lock(store)?;
    // The owner is the caller's person; the hub's own reader (the
    // standalone desktop) writes the hub's personal owner. A caller that
    // proves no person owns nothing.
    let owner = match scope.person {
        Some(p) => Some(p),
        None if scope.is_internal() => s.personal_owner_id()?,
        None => {
            return Err(IpcError::new(
                codes::E_FORBIDDEN,
                "a mission is a person's; this caller proves no person",
            ))
        }
    };
    let org = input.org_id.filter(|o| *o != 0);
    if !scope.org.sees_org(org) {
        return Err(match org {
            Some(o) => orgs::not_found("organisation", o),
            None => IpcError::new(
                codes::E_FORBIDDEN,
                "this caller may not create unassigned work; name its organisation",
            ),
        });
    }
    let root = match args.item_id {
        Some(item) => {
            visible_item(&s, scope, item)?;
            Some(item)
        }
        // This is the org boundary, not a privacy fence: the new root is a
        // standalone native task, which has no links and no sessions, so
        // there is no row and no person to fence — the refusal is about
        // authority to add top-level work, `local::create_task`'s rule.
        None if !scope.org.is_all() => {
            return Err(IpcError::new(
                codes::E_FORBIDDEN,
                "root a mission at a task you can see (item_id); a new root task needs \
                 an unscoped caller, as any standalone task does",
            ))
        }
        None => None,
    };
    let new = NewMission {
        org_id: org,
        owner_person_id: owner,
        root_item_id: root,
        name,
        goal,
        non_goals: input.non_goals.as_deref(),
        done_when: input.done_when.as_deref().unwrap_or_default(),
        mode: input.mode.as_deref(),
        level: input.level,
    };
    // Everything a create can refuse is refused before a new root task is
    // made for it, so a refusal leaves nothing behind — the policy too,
    // which the row takes in a second write below.
    s.check_new_mission(&new)?;
    let policy = match &input.policy {
        Some(p) => Some(policy_over(None, p)?),
        None => None,
    };
    if let Some(p) = &policy {
        crate::store::check_policy(p)?;
    }
    let root_item_id = match root {
        Some(r) => r,
        None => {
            s.create_native_item(&crate::store::NativeItem {
                title: name,
                parent_id: None,
                project_id: None,
                notes: Some(goal),
            })?
            .id
        }
    };
    let created = s.create_mission(
        &NewMission {
            root_item_id: Some(root_item_id),
            ..new
        },
        &actor(scope),
    )?;
    // A policy named at birth (a planner host, say) is kept rather than
    // dropped: a mission is created with the defaults and then given it.
    match policy {
        Some(p) => s.update_mission(
            created.id,
            Some(created.version),
            &MissionPatch {
                policy: Some(p),
                ..MissionPatch::default()
            },
            &actor(scope),
        ),
        None => Ok(created),
    }
}

fn update(
    args: &WorkLinkArgs,
    input: &MissionInput,
    store: &Mutex<Store>,
    scope: &ViewScope,
    id: i64,
) -> Result<MissionRow, IpcError> {
    if input.org_id.is_some() {
        return Err(IpcError::new(
            codes::E_INVALID,
            "a mission keeps the organisation it was created in",
        ));
    }
    let s = lock(store)?;
    let before = changeable(&s, scope, id)?;
    // A partial policy changes only the keys it names (w29-1).
    let policy = match &input.policy {
        Some(p) => Some(policy_over(Some(&before.policy), p)?),
        None => None,
    };
    s.update_mission(
        id,
        args.expected_version.filter(|v| *v != 0),
        &MissionPatch {
            name: input.name.clone(),
            goal: input.goal.clone(),
            non_goals: input
                .non_goals
                .as_ref()
                .map(|n| (!n.trim().is_empty()).then(|| n.clone())),
            done_when: input.done_when.clone(),
            mode: input.mode.clone(),
            level: input.level,
            policy,
        },
        &actor(scope),
    )
}

/// `work_link { action: mission_state, mission_id, status, expected_version? }`.
pub fn set_state(
    args: &WorkLinkArgs,
    store: &Mutex<Store>,
    scope: &ViewScope,
) -> Result<MissionRow, IpcError> {
    let id = mission_id(args)?;
    let to = args.status.as_deref().ok_or_else(|| {
        IpcError::new(
            codes::E_INVALID,
            "mission_state needs status: active | paused (reopens a finished one) | completed | failed | cancelled",
        )
    })?;
    let s = lock(store)?;
    let m = changeable(&s, scope, id)?;
    let red = if to == "completed" && m.state != "completed" {
        red_prs(&s, scope, id)?
    } else {
        Vec::new()
    };
    let overridden = args.ci_override == Some(true);
    if !overridden {
        if let Some(e) = ci_refusal(&red) {
            return Err(e);
        }
    }
    let row = s.set_mission_state(
        id,
        args.expected_version.filter(|v| *v != 0),
        to,
        &actor(scope),
    )?;
    if !red.is_empty() {
        s.record_mission_event(
            id,
            &crate::store::NewMissionEvent {
                kind: "ci_override",
                actor: &actor(scope),
                work_item_id: None,
                task_id: None,
                decision_id: None,
                payload: Some(serde_json::json!({ "prs": red })),
            },
        )?;
    }
    Ok(row)
}

/// The pull requests of mission `id` whose CI was last seen failing, as
/// `scope` may name them: an open or merged one (a closed, unmerged one was
/// given up). A PR the caller may not see still counts, unnamed (`""`).
pub(crate) fn red_prs(s: &Store, scope: &ViewScope, id: i64) -> Result<Vec<String>, IpcError> {
    let mut out = Vec::new();
    for url in s.mission_pr_urls(id)? {
        let Some(pr) = s.pull_request_by_url(&url)? else {
            continue;
        };
        if pr.state == "CLOSED" || pr.ci_status.as_deref() != Some("failing") {
            continue;
        }
        out.push(if crate::service::prs::visible(s, scope, &pr)? {
            pr_label(&pr)
        } else {
            String::new()
        });
    }
    out.sort();
    Ok(out)
}

fn pr_label(pr: &PullRequestRow) -> String {
    match (&pr.repo, pr.number) {
        (Some(r), Some(n)) => format!("{r}#{n}"),
        _ => pr.url.clone(),
    }
}

/// PURE: the refusal of a completion while `red` (from [`red_prs`]) holds
/// a pull request; `None` when CI is not red.
pub(crate) fn ci_refusal(red: &[String]) -> Option<IpcError> {
    ci_refusal_saying(red, "a person completes the mission anyway (ci_override)")
}

/// PURE: [`ci_refusal`] for the loop's `complete` step, which takes no
/// override (review r8): it points to the mission's own Complete, which does.
pub(crate) fn ci_step_refusal(red: &[String]) -> Option<IpcError> {
    ci_refusal_saying(
        red,
        "complete the mission anyway with its own Complete, which takes a person's CI override",
    )
}

fn ci_refusal_saying(red: &[String], anyway: &str) -> Option<IpcError> {
    if red.is_empty() {
        return None;
    }
    let named: Vec<&str> = red
        .iter()
        .map(String::as_str)
        .filter(|l| !l.is_empty())
        .collect();
    let hidden = red.len() - named.len();
    let mut what = named.join(", ");
    if hidden > 0 {
        if !what.is_empty() {
            what.push_str(" and ");
        }
        what.push_str(&if hidden == 1 {
            "a pull request you cannot see".to_string()
        } else {
            format!("{hidden} pull requests you cannot see")
        });
    }
    Some(IpcError::new(
        codes::E_CI_FAILING,
        format!("CI is failing on {what}; fix it, or {anyway}"),
    ))
}

/// `work_link { action: mission_repo, mission_id, project_id, role?, on? }`.
pub fn repo(
    args: &WorkLinkArgs,
    store: &Mutex<Store>,
    scope: &ViewScope,
) -> Result<MissionRow, IpcError> {
    let id = mission_id(args)?;
    let project = args
        .project_id
        .ok_or_else(|| IpcError::new(codes::E_INVALID, "mission_repo needs project_id"))?;
    let s = lock(store)?;
    changeable(&s, scope, id)?;
    s.set_mission_repo(
        id,
        project,
        args.role.as_deref(),
        args.on.unwrap_or(true),
        &actor(scope),
    )
}

/// `work_link { action: mission_item, mission_id, item_id, on?, lane? }`. The
/// person fence on the item's own sessions is the tool layer's
/// (`require_drive_on_item_sessions`), as for a sprint.
pub fn item(
    args: &WorkLinkArgs,
    store: &Mutex<Store>,
    scope: &ViewScope,
) -> Result<MissionRow, IpcError> {
    let id = mission_id(args)?;
    let item = args
        .item_id
        .ok_or_else(|| IpcError::new(codes::E_INVALID, "mission_item needs item_id"))?;
    let s = lock(store)?;
    let m = changeable(&s, scope, id)?;
    visible_item(&s, scope, item)?;
    if let (Some(mo), Some(io)) = (m.org_id, s.item_org(item)?) {
        if mo != io {
            return Err(IpcError::new(
                codes::E_FORBIDDEN,
                format!(
                    "work item {item} belongs to another organisation than {}",
                    m.name
                ),
            ));
        }
    }
    let on = args.on.unwrap_or(true);
    let m = s.set_mission_item(id, item, on, &actor(scope))?;
    // Lanes design L2: a person puts the task in a lane, or takes it out.
    if let Some(l) = args.lane.as_deref().filter(|_| on) {
        let lane = Some(l.trim()).filter(|l| !l.is_empty());
        let project = s.get_work_item(item)?.and_then(|i| i.project_id);
        s.set_item_lane(id, item, lane, project, &actor(scope))?;
        return Ok(s.get_mission(id)?.unwrap_or(m));
    }
    Ok(m)
}

/// What `mission_delete` answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissionDeleted {
    pub removed: i64,
}

/// `work_link { action: mission_delete, mission_id }`: a draft or a
/// finished mission; its items stay.
pub fn delete(
    args: &WorkLinkArgs,
    store: &Mutex<Store>,
    scope: &ViewScope,
) -> Result<MissionDeleted, IpcError> {
    let id = mission_id(args)?;
    let s = lock(store)?;
    changeable(&s, scope, id)?;
    if !s.delete_mission(id)? {
        return Err(not_found(id));
    }
    Ok(MissionDeleted { removed: id })
}

/// Test fixture: a live session of `owner`'s on `item`, whose pull request
/// `number` is in `state` with CI `ci`. Answers the session.
#[cfg(test)]
pub(crate) fn test_mission_pr(
    s: &Store,
    item: i64,
    owner: i64,
    number: i64,
    state: &str,
    ci: &str,
) -> i64 {
    let name = format!("pr-{number}");
    let url = format!("https://github.com/acme/pay/pull/{number}");
    s.upsert_host("pr-host").unwrap();
    let pid = s.upsert_project("acme", "pay", "/src/pay").unwrap();
    let sid = s
        .upsert_session(&name, "pr-host", Some(pid), None, 1, 1, "running", None)
        .unwrap();
    s.conn_ref()
        .execute(
            "UPDATE sessions SET owner_person_id = ?1, pr_url = ?2 WHERE id = ?3",
            rusqlite::params![owner, url, sid],
        )
        .unwrap();
    s.link_session_work(sid, crate::store::WorkTarget::Item(item), "manual")
        .unwrap();
    Store::upsert_pull_request_in_tx(
        s.conn_ref(),
        &url,
        Some(ci),
        Some(&crate::service::outcome::PrEvidence {
            state: Some(state.into()),
            ..Default::default()
        }),
        crate::store::PrSeenBy {
            session_id: sid,
            session_name: &name,
            host_alias: "pr-host",
            project_id: None,
        },
        100,
    )
    .unwrap();
    sid
}

pub mod stats;

#[cfg(test)]
mod tests;
