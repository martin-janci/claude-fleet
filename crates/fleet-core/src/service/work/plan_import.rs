//! `work_link { action: mission_import, mission_id, plan }`: a plan's step
//! table read into a mission as its tasks and their edges, for the task
//! graph to draw (Missions › Graph).
//!
//! Each row is a step: its id (`3.1`), its title, the lane that owns it,
//! the steps it needs and, optionally, its status and the repository its
//! task works in (gap plan G2.5). A step becomes a local
//! task under the mission's root (top-level when it has none) titled
//! `"<step> <title>"`; its lane is its one assignee (a lane has one owner,
//! so the graph's "Assignee" lanes are the plan's lanes) and its lane in
//! the mission (`mission_lanes`, lanes design L2). Importing again
//! matches a member by that leading step id and brings it in line: title,
//! lane, status, and its edges to the other steps of the plan. Nothing is
//! ever removed but an edge between two steps of the plan that the plan no
//! longer draws.
//!
//! The whole table is checked before anything is written: the step ids, the
//! titles, a step needing itself and a cycle among the rows are refused up
//! front; a need naming no step is answered in `unknown_needs`, not refused.

use super::missions::{actor, changeable};
use super::WorkLinkArgs;
use crate::ipc_error::{codes, lock, IpcError};
use crate::service::view_scope::ViewScope;
use crate::store::{ItemEdit, NativeItem, Store, WorkItemRow, STATUS_CATEGORIES};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Mutex;

/// Most rows one import takes.
pub const PLAN_IMPORT_MAX_ROWS: usize = 200;
/// Longest step id, in characters.
pub const PLAN_STEP_MAX_CHARS: usize = 24;

/// One row of a plan's step table.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanRow {
    /// The step's id, e.g. `3.1`: no whitespace.
    pub step: String,
    pub title: String,
    /// The lane that owns the step; absent leaves the task's assignees.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lane: Option<String>,
    /// The step ids it waits for.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub needs: Vec<String>,
    /// `todo` | `in_progress` | `done`; absent leaves a task's status (a
    /// new one starts `todo`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// The repository (project id) a new step's task works in; a task the
    /// mission already has keeps its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<i64>,
}

/// What an import did.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanImport {
    pub created: usize,
    pub updated: usize,
    pub unchanged: usize,
    pub deps_added: usize,
    pub deps_removed: usize,
    /// Needs that name no step of the plan or of the mission, as
    /// `"<step> needs <id>"`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unknown_needs: Vec<String>,
}

/// The step id a member's title starts with, if it has one.
pub fn step_of(title: &str) -> Option<&str> {
    let first = title.split_whitespace().next()?;
    (title.len() > first.len() && first.chars().any(|c| c.is_ascii_digit())).then_some(first)
}

fn invalid(msg: impl Into<String>) -> IpcError {
    IpcError::new(codes::E_INVALID, msg.into())
}

/// PURE: the table, checked. Answers the rows in order with their steps
/// trimmed, or the first thing wrong with it.
pub fn check_plan(rows: &[PlanRow]) -> Result<Vec<PlanRow>, IpcError> {
    if rows.is_empty() {
        return Err(invalid("a plan needs at least one row"));
    }
    if rows.len() > PLAN_IMPORT_MAX_ROWS {
        return Err(invalid(format!(
            "a plan has at most {PLAN_IMPORT_MAX_ROWS} rows; this one has {}",
            rows.len()
        )));
    }
    let mut out = Vec::with_capacity(rows.len());
    let mut seen = BTreeSet::new();
    for (i, r) in rows.iter().enumerate() {
        let step = r.step.trim().to_string();
        if step.is_empty()
            || step.chars().count() > PLAN_STEP_MAX_CHARS
            || step.chars().any(|c| c.is_whitespace() || c.is_control())
            || !step.chars().any(|c| c.is_ascii_digit())
        {
            return Err(invalid(format!(
                "row {}: a step id is up to {PLAN_STEP_MAX_CHARS} characters with a digit \
                 and no space, like 3.1; got {:?}",
                i + 1,
                r.step
            )));
        }
        if !seen.insert(step.clone()) {
            return Err(invalid(format!("step {step} appears twice")));
        }
        if r.title.trim().is_empty() {
            return Err(invalid(format!("step {step} has no title")));
        }
        if let Some(s) = &r.status {
            if !STATUS_CATEGORIES.contains(&s.as_str()) {
                return Err(invalid(format!(
                    "step {step}: a status is one of {}",
                    STATUS_CATEGORIES.join(", ")
                )));
            }
        }
        let needs: Vec<String> = r
            .needs
            .iter()
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if needs.contains(&step) {
            return Err(invalid(format!("step {step} needs itself")));
        }
        // Its lane becomes the mission's (L2): refused here, before anything
        // is written, rather than half way through.
        if let Some(l) = r.lane.as_deref().filter(|l| !l.trim().is_empty()) {
            crate::store::lane_name(l)
                .map_err(|e| invalid(format!("step {step}'s lane: {}", e.message)))?;
        }
        out.push(PlanRow {
            step,
            title: r.title.trim().to_string(),
            lane: r
                .lane
                .as_deref()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(str::to_string),
            needs,
            status: r.status.clone(),
            project_id: r.project_id,
        });
    }
    if let Some(step) = cycle_in(&out) {
        return Err(invalid(format!(
            "the plan's needs go round in a circle through step {step}"
        )));
    }
    Ok(out)
}

/// PURE: a step on a cycle among the rows' needs, if there is one.
fn cycle_in(rows: &[PlanRow]) -> Option<String> {
    let needs: BTreeMap<&str, Vec<&str>> = rows
        .iter()
        .map(|r| {
            (
                r.step.as_str(),
                r.needs.iter().map(String::as_str).collect(),
            )
        })
        .collect();
    // 0 unvisited, 1 on the stack, 2 done.
    let mut mark: HashMap<&str, u8> = HashMap::new();
    for &start in needs.keys() {
        if mark.get(start).copied().unwrap_or(0) != 0 {
            continue;
        }
        let mut stack: Vec<(&str, usize)> = vec![(start, 0)];
        mark.insert(start, 1);
        while let Some((node, i)) = stack.pop() {
            let next = needs.get(node).and_then(|n| n.get(i)).copied();
            match next {
                Some(n) => {
                    stack.push((node, i + 1));
                    if !needs.contains_key(n) {
                        continue;
                    }
                    match mark.get(n).copied().unwrap_or(0) {
                        1 => return Some(n.to_string()),
                        0 => {
                            mark.insert(n, 1);
                            stack.push((n, 0));
                        }
                        _ => {}
                    }
                }
                None => {
                    mark.insert(node, 2);
                }
            }
        }
    }
    None
}

/// `work_link { action: mission_import, mission_id, plan }`.
pub fn import(
    args: &WorkLinkArgs,
    store: &Mutex<Store>,
    scope: &ViewScope,
) -> Result<PlanImport, IpcError> {
    let id = super::missions::mission_id(args)?;
    let rows = check_plan(
        args.plan
            .as_deref()
            .ok_or_else(|| invalid("mission_import needs plan"))?,
    )?;
    let who = actor(scope);
    let s = lock(store)?;
    let m = changeable(&s, scope, id)?;
    // A repository that is not there refuses the whole table, before any
    // row is written.
    for r in &rows {
        if let Some(pid) = r.project_id {
            if s.get_project(pid)?.is_none() {
                return Err(IpcError::new(
                    codes::E_NOTFOUND,
                    format!("step {}: repository {pid} not found", r.step),
                ));
            }
        }
    }
    let root = m.root_item_id;

    let members = s.mission_items(id)?;
    let mut by_step: HashMap<String, WorkItemRow> = HashMap::new();
    for it in &members {
        if Some(it.id) == root {
            continue;
        }
        if let Some(step) = step_of(&it.title) {
            by_step
                .entry(step.to_string())
                .or_insert_with(|| it.clone());
        }
    }
    let new_rows = rows
        .iter()
        .filter(|r| !by_step.contains_key(&r.step))
        .count();
    if new_rows > 0 {
        s.check_mission_room(id, new_rows)?;
    }
    check_merge_waves(&s, root, &members, &by_step, &rows)?;

    let mut out = PlanImport::default();
    let mut ids: HashMap<String, i64> = HashMap::new();
    for r in &rows {
        let title = format!("{} {}", r.step, r.title);
        let lane = r.lane.clone().map(|l| vec![l]);
        let (row, created) = match by_step.get(&r.step) {
            Some(it) => (it.clone(), false),
            None => {
                let it = s.create_native_item(&NativeItem {
                    title: &title,
                    parent_id: root,
                    project_id: r.project_id,
                    notes: None,
                })?;
                s.set_mission_item(id, it.id, true, &who)?;
                (it, true)
            }
        };
        let mut changed = false;
        if row.source == "local" {
            let new_title = (row.title != title).then_some(title.as_str());
            let new_lane = lane.as_deref().filter(|l| *l != row.assignees.as_slice());
            if new_title.is_some() || new_lane.is_some() {
                s.edit_local_item(
                    row.id,
                    &ItemEdit {
                        title: new_title,
                        notes: None,
                        assignees: new_lane,
                        due_at: None,
                        ..ItemEdit::default()
                    },
                )?;
                changed = true;
            }
            if let Some(st) = r.status.as_deref() {
                if st != row.status_category {
                    s.set_item_status(row.id, st)?;
                    changed = true;
                }
            }
        }
        // The step's lane is also the mission's lane (lanes design L2):
        // the tasks one lead session will work through on one branch.
        if let Some(l) = r.lane.as_deref() {
            if s.set_item_lane(id, row.id, Some(l), r.project_id, &who)? && !created {
                changed = true;
            }
        }
        if created {
            out.created += 1;
        } else if changed {
            out.updated += 1;
        } else {
            out.unchanged += 1;
        }
        ids.insert(r.step.clone(), row.id);
    }
    // A need may name a member the table leaves out.
    for (step, it) in &by_step {
        ids.entry(step.clone()).or_insert(it.id);
    }

    let plan_items: BTreeSet<i64> = rows.iter().map(|r| ids[&r.step]).collect();
    let existing = s.item_deps(&plan_items.iter().copied().collect::<Vec<_>>())?;
    // What each row wants, then every removal before any add (w23-5): a
    // plan that turns an edge round (`2 needs 1` becomes `1 needs 2`) adds
    // the new edge while the old one still stood, and the cycle check
    // refused it half way through the import.
    let mut wants: Vec<(i64, BTreeSet<i64>)> = Vec::with_capacity(rows.len());
    for r in &rows {
        let item = ids[&r.step];
        let mut want = BTreeSet::new();
        for n in &r.needs {
            match ids.get(n) {
                Some(&d) => {
                    want.insert(d);
                }
                None => out.unknown_needs.push(format!("{} needs {n}", r.step)),
            }
        }
        wants.push((item, want));
    }
    for (item, want) in &wants {
        for e in existing.iter().filter(|e| e.item_id == *item) {
            if plan_items.contains(&e.depends_on)
                && !want.contains(&e.depends_on)
                && s.remove_item_dep(*item, e.depends_on, &who)?
            {
                out.deps_removed += 1;
            }
        }
    }
    for (item, want) in &wants {
        for &d in want {
            if s.add_item_dep(*item, d, "person", &who)? {
                out.deps_added += 1;
            }
        }
    }
    Ok(out)
}

/// The planner's merge-wave rule (TASK-294), for a table: the mission as it
/// would be after this import — its titles, new steps and edges, the way
/// [`import`] writes them — must not leave a merge-wave step short of an
/// item of its wave it was not already short of. Read before anything is
/// written, so a refusal changes nothing.
fn check_merge_waves(
    s: &Store,
    root: Option<i64>,
    members: &[WorkItemRow],
    by_step: &HashMap<String, WorkItemRow>,
    rows: &[PlanRow],
) -> Result<(), IpcError> {
    use crate::service::work::orchestrate::planner::{check_merge_change, member_nodes, PlanNode};
    let member_ids: Vec<i64> = members.iter().map(|i| i.id).collect();
    let before = member_nodes(members, &s.item_deps(&member_ids)?, root);
    // A new step has no id yet: it stands in as -(its row + 1).
    let mut ids: HashMap<&str, i64> = by_step
        .iter()
        .map(|(step, it)| (step.as_str(), it.id))
        .collect();
    for (i, r) in rows.iter().enumerate() {
        ids.entry(r.step.as_str()).or_insert(-(i as i64) - 1);
    }
    let steps: HashMap<i64, &str> = ids.iter().map(|(step, id)| (*id, *step)).collect();
    let plan_items: BTreeSet<i64> = rows.iter().map(|r| ids[r.step.as_str()]).collect();
    let mut after = before.clone();
    for r in rows {
        let item = ids[r.step.as_str()];
        let want: Vec<i64> = r
            .needs
            .iter()
            .filter_map(|n| ids.get(n.as_str()).copied())
            .collect();
        let node = match after.iter_mut().find(|n| n.item_id == item) {
            Some(n) => n,
            None => {
                after.push(PlanNode {
                    item_id: item,
                    title: String::new(),
                    depends_on: Vec::new(),
                    rejected: false,
                    pending: false,
                    done: false,
                    integration: false,
                });
                after.last_mut().expect("just pushed")
            }
        };
        // `import` retitles only a local task.
        if by_step.get(&r.step).is_none_or(|it| it.source == "local") {
            node.title = format!("{} {}", r.step, r.title);
        }
        node.depends_on
            .retain(|d| !plan_items.contains(d) || want.contains(d));
        for d in want {
            if !node.depends_on.contains(&d) {
                node.depends_on.push(d);
            }
        }
    }
    check_merge_change(&before, &after, |id| match steps.get(&id) {
        Some(step) => format!("step {step}"),
        None => format!("item {id}"),
    })
    .map_err(invalid)
}

#[cfg(test)]
mod tests;
