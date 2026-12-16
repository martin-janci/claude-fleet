//! Typed `done_when` and the Verified / Unverified answer (orchestration
//! O3, design 2026-10-07 §6; Mode C's C3).
//!
//! An item's acceptance conditions are lines, typed by their prefix:
//!
//! | line              | passes when                                            |
//! |-------------------|--------------------------------------------------------|
//! | `ci` / `ci:<name>`| a fresh PR reading of a session on the item, on the    |
//! |                   | checkout's own commit, shows every check passed (or,   |
//! |                   | for a name, not among a complete list of failures)     |
//! | `review`          | the latest `review` run finished with outcome `done`   |
//! | `test:<command>`  | the latest `test` run finished `done` and reported     |
//! |                   | running the command                                    |
//!
//! A review or test run started before the item's latest `implement` run
//! judged older work, so it leaves its line pending until a fresh one runs.
//! | `person`, or any  | a person checked it                                    |
//! | other text        |                                                        |
//!
//! A person's recorded check of a line decides it whatever its type (CI on
//! a forge fleet cannot read is still checkable). Nothing an agent says
//! makes a line pass: a worker's own report never counts for its own item,
//! only a separate reviewer's or tester's run does, and recording a check
//! is a person's act. An item is `verified` when every line passed,
//! `failed` when any failed, and `unverified` otherwise.

use super::graph::{person_decides, require_mission_change, visible_item};
use super::WorkLinkArgs;
use crate::ipc_error::{codes, lock, IpcError};
use crate::service::evidence::is_stale;
use crate::service::view_scope::ViewScope;
use crate::store::{Store, TaskRow, VerificationRow, WorkItemRow};
use serde::{Deserialize, Serialize};
use std::sync::Mutex;

/// The kinds a condition line takes.
pub const COND_KINDS: [&str; 4] = ["ci", "review", "test", "person"];

/// One condition line, typed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cond {
    /// `ci` (every check) or `ci:<name>`.
    Ci(Option<String>),
    Review,
    /// `test` (any test run) or `test:<command>`.
    Test(Option<String>),
    /// A person checks it: `person`, or free text.
    Person,
}

impl Cond {
    pub fn kind(&self) -> &'static str {
        match self {
            Cond::Ci(_) => "ci",
            Cond::Review => "review",
            Cond::Test(_) => "test",
            Cond::Person => "person",
        }
    }
}

/// PURE: a line's type. Unknown prefixes are free text, which a person
/// checks.
pub fn parse_cond(line: &str) -> Cond {
    let t = line.trim();
    let (head, arg) = match t.split_once(':') {
        Some((h, a)) => (h.trim().to_ascii_lowercase(), Some(a.trim())),
        None => (t.to_ascii_lowercase(), None),
    };
    let arg = arg.filter(|a| !a.is_empty()).map(str::to_string);
    match head.as_str() {
        "ci" => Cond::Ci(arg),
        "review" if arg.is_none() => Cond::Review,
        "test" => Cond::Test(arg),
        _ => Cond::Person,
    }
}

/// One line's answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CondCheck {
    pub line: String,
    /// One of [`COND_KINDS`].
    pub kind: String,
    /// `pass` | `fail` | `pending`.
    pub state: String,
    /// Why, in a sentence.
    pub detail: String,
    /// Who decided it, for a recorded check (`person:<id>`), or the run
    /// that did (`task:<id>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<i64>,
}

/// An item's answer over all its lines.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verification {
    /// `verified` | `failed` | `unverified`.
    pub state: String,
    pub checks: Vec<CondCheck>,
}

fn check(line: &str, kind: &str, state: &str, detail: impl Into<String>) -> CondCheck {
    CondCheck {
        line: line.to_string(),
        kind: kind.to_string(),
        state: state.to_string(),
        detail: detail.into(),
        by: None,
        at: None,
    }
}

fn from_run(mut c: CondCheck, t: &TaskRow) -> CondCheck {
    c.by = Some(format!("task:{}", t.id));
    c.at = t.finished_at;
    c
}

/// How many runs of one check (a review, a test run) may end without their
/// report before the line waits on a person: the first is run again, the
/// next is handed to the loop, which asks. A run that stopped without its
/// report says nothing about the implementation, so it never retries it.
const UNREPORTED_CHECK_RUNS: usize = 2;

/// PURE: a run that finished with no report block. A run a person
/// cancelled is not one: it is never run again on its own
/// ([`cancelled_run`]).
fn ended_unreported(t: &TaskRow) -> bool {
    t.report.is_none() && !matches!(t.state.as_str(), "queued" | "running" | "cancelled")
}

/// PURE: the line after check run `t` that a person cancelled with no
/// report: pending on `t`, so the loop asks a person rather than starting
/// the run they stopped again (review w01-4). `None` for any other run.
fn cancelled_run(line: &str, kind: &str, who: &str, t: &TaskRow) -> Option<CondCheck> {
    (t.state == "cancelled" && t.report.is_none()).then(|| {
        from_run(
            check(line, kind, "pending", format!("the {who} was cancelled")),
            t,
        )
    })
}

/// PURE: the line after a check run `t` that ended without its report,
/// the `unreported`th such run on the current work: pending with no `by`
/// (the loop runs the check again) until [`UNREPORTED_CHECK_RUNS`], then
/// pending on `t` (the loop asks a person).
fn unreported(line: &str, kind: &str, who: &str, t: &TaskRow, unreported: usize) -> CondCheck {
    let detail = format!("the {who} ended without its report");
    if unreported < UNREPORTED_CHECK_RUNS {
        check(line, kind, "pending", format!("{detail}; it runs again"))
    } else {
        from_run(check(line, kind, "pending", detail), t)
    }
}

fn clip(s: &str, n: usize) -> String {
    let t: String = s.chars().take(n).collect();
    if s.chars().count() > n {
        format!("{t}…")
    } else {
        t
    }
}

/// PURE over the store: one line of `item`, as of `now`. `recorded` is the
/// item's newest recorded check per line.
pub fn check_line(
    s: &Store,
    item: &WorkItemRow,
    line: &str,
    recorded: &[VerificationRow],
    now: i64,
) -> Result<CondCheck, IpcError> {
    let cond = parse_cond(line);
    let kind = cond.kind();
    // A person's check of a review, test or CI line holds for the work it
    // was made on (review w28-5, the `gate::run_evidence` rule): an
    // implement run started after it redid that work, so the line is
    // judged from its runs again.
    // A person's `fail` of a line only a person checks holds until the
    // work is redone (review w43-4): read on after a retry, it failed the
    // new attempt unseen, and every retry asked again. Their `pass` holds.
    let redone_after = |r: &VerificationRow| -> Result<bool, IpcError> {
        let after = |at: i64| -> Result<bool, IpcError> {
            Ok(s.latest_item_task(item.id, "implement")?
                .is_some_and(|t| t.created_at > at))
        };
        match cond {
            Cond::Review | Cond::Test(_) | Cond::Ci(_) => after(r.at),
            Cond::Person => Ok(!r.ok && after(r.at)?),
        }
    };
    let mut person_fail_redone = false;
    let recorded = recorded
        .iter()
        .find(|r| r.line == line)
        .map(|r| {
            redone_after(r).map(|redone| {
                person_fail_redone = redone && matches!(cond, Cond::Person);
                (!redone).then_some(r)
            })
        })
        .transpose()?
        .flatten();
    if person_fail_redone {
        return Ok(check(
            line,
            kind,
            "pending",
            "the work changed since a person found it not met",
        ));
    }
    if let Some(r) = recorded {
        let mut c = check(
            line,
            kind,
            if r.ok { "pass" } else { "fail" },
            r.note.clone().unwrap_or_else(|| {
                if r.ok {
                    "checked by a person".into()
                } else {
                    "a person found it not met".into()
                }
            }),
        );
        c.by = Some(r.actor.clone());
        c.at = Some(r.at);
        return Ok(c);
    }
    // A review or test run older than the latest implementation judged
    // work that has since changed.
    let latest_work = match cond {
        Cond::Review | Cond::Test(_) => s.latest_item_task(item.id, "implement")?.map(|t| t.id),
        _ => None,
    };
    let stale = |t: &TaskRow| latest_work.is_some_and(|w| t.id < w);
    Ok(match cond {
        Cond::Person => check(line, kind, "pending", "waits for a person to check it"),
        Cond::Ci(name) => ci_check(s, item.id, line, name.as_deref(), now)?,
        Cond::Review => {
            let Some(t) = s.latest_item_task(item.id, "review")? else {
                return Ok(check(line, kind, "pending", "no review run yet"));
            };
            if stale(&t) {
                // No `by`: the loop reads a pending line without one as
                // "start a run".
                return Ok(check(
                    line,
                    kind,
                    "pending",
                    "the work changed since the review",
                ));
            }
            if let Some(c) = cancelled_run(line, kind, "review", &t) {
                return Ok(c);
            }
            let c = match (t.state.as_str(), t.report.as_ref()) {
                ("queued" | "running", _) => check(line, kind, "pending", "the review is running"),
                ("done", Some(r)) if r.outcome == "done" => check(
                    line,
                    kind,
                    "pass",
                    format!("the reviewer approved: {}", clip(&r.summary, 200)),
                ),
                ("done", Some(r)) => check(
                    line,
                    kind,
                    "fail",
                    format!(
                        "the reviewer answered {}: {}",
                        r.outcome,
                        clip(&r.summary, 200)
                    ),
                ),
                (_, None) => {
                    let n = s
                        .item_tasks(item.id, "review")?
                        .iter()
                        .filter(|r| !stale(r) && ended_unreported(r))
                        .count();
                    return Ok(unreported(line, kind, "review", &t, n));
                }
                _ => check(line, kind, "fail", "the review run did not finish"),
            };
            from_run(c, &t)
        }
        Cond::Test(command) => {
            let mut all = s.item_tasks(item.id, "test")?;
            all.extend(lane_test_passes(s, item.id, command.as_deref())?);
            all.sort_by_key(|t| std::cmp::Reverse(t.id));
            if all.is_empty() {
                return Ok(check(line, kind, "pending", "no test run yet"));
            }
            // Only runs that tested the current work count.
            let runs: Vec<&TaskRow> = all.iter().filter(|t| !stale(t)).collect();
            let Some(newest) = runs.first() else {
                // No `by`: the loop reads a pending line without one as
                // "start a run".
                return Ok(check(
                    line,
                    kind,
                    "pending",
                    "the work changed since the test run",
                ));
            };
            if matches!(newest.state.as_str(), "queued" | "running") {
                return Ok(from_run(
                    check(line, kind, "pending", "the test run is running"),
                    newest,
                ));
            }
            // A person accepted the newest check anyway (`ticket_check`'s
            // Accept anyway): it holds until a newer test run.
            let accepted = recorded.iter().find(|r| {
                r.line == super::ticket_check::CHECK_LINE
                    && r.ok
                    && newest.finished_at.is_some_and(|f| r.at >= f)
            });
            if let Some(r) = accepted {
                let mut c = check(
                    line,
                    kind,
                    "pass",
                    r.note
                        .clone()
                        .unwrap_or_else(|| "a person accepted the test run anyway".into()),
                );
                c.by = Some(r.actor.clone());
                c.at = Some(r.at);
                return Ok(c);
            }
            test_check(line, command.as_deref(), &runs)
        }
    })
}

/// The passing test runs of `item_id`'s lane-mates when its mission runs a
/// lane's tests at the lane's end (mission improvements M5): one run in the
/// lane's checkout tested every task of the lane. Only a pass is shared; a
/// failure stays its own task's, so only that task is retried, and a run
/// that did not report running `command` is not this line's (it would count
/// toward the line's unreported runs). The usual staleness rule still
/// applies: a run older than this task's latest implementation did not
/// test it.
fn lane_test_passes(
    s: &Store,
    item_id: i64,
    command: Option<&str>,
) -> Result<Vec<TaskRow>, IpcError> {
    let Some(mission) = s
        .item_mission(item_id)?
        .map(|m| s.get_mission(m))
        .transpose()?
        .flatten()
    else {
        return Ok(Vec::new());
    };
    if mission.policy.execution != "lane" || mission.policy.lane_test_at != "lane" {
        return Ok(Vec::new());
    }
    let Some(lane) = s
        .item_lane(item_id)?
        .map(|l| s.get_mission_lane(l))
        .transpose()?
        .flatten()
    else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for other in lane.item_ids.iter().filter(|i| **i != item_id) {
        out.extend(s.item_tasks(*other, "test")?.into_iter().filter(|t| {
            t.state == "done"
                && t.report
                    .as_ref()
                    .is_some_and(|r| r.outcome == "done" && command.is_none_or(|c| ran(r, c)))
        }));
    }
    Ok(out)
}

/// How many finished test runs may leave a `test:<command>` line unreported
/// before it fails: one to ask, one to ask again with only the missing
/// commands. A line that waited on a run nobody starts again was stuck for
/// good (the loop starts a run only for a pending line with no `by`).
const UNREPORTED_TEST_RUNS: usize = 2;

/// PURE: whether a test run's report says it ran `cmd`.
fn ran(r: &crate::store::TaskReport, cmd: &str) -> bool {
    r.tests_run.iter().any(|x| x.contains(cmd))
}

/// PURE: a test line over the runs that tested the current work, newest
/// first, the newest finished. Each command is judged by the newest run that
/// reported running it, so two `test:` lines answered by two runs both
/// pass; a line no run reported waits for a run of its own.
fn test_check(line: &str, command: Option<&str>, runs: &[&TaskRow]) -> CondCheck {
    let kind = "test";
    let verdict = |t: &TaskRow| -> CondCheck {
        let c = match (t.state.as_str(), t.report.as_ref()) {
            ("done", Some(r)) if r.outcome != "done" => check(
                line,
                kind,
                "fail",
                format!(
                    "the tester answered {}: {}",
                    r.outcome,
                    clip(&r.summary, 200)
                ),
            ),
            ("done", Some(_)) => match command {
                Some(cmd) => check(line, kind, "pass", format!("ran {cmd}")),
                None => check(line, kind, "pass", "the test run passed"),
            },
            _ => check(line, kind, "fail", "the test run did not finish"),
        };
        from_run(c, t)
    };
    let newest = runs[0];
    let cancelled_newest = || cancelled_run(line, kind, "test run", newest);
    // The newest run stopped without its report: it says nothing of the
    // work, so the check runs again, then waits on a person.
    let unreported_newest = || {
        let n = runs.iter().filter(|t| ended_unreported(t)).count();
        unreported(line, kind, "test run", newest, n)
    };
    let Some(cmd) = command else {
        if let Some(c) = cancelled_newest() {
            return c;
        }
        return if ended_unreported(newest) {
            unreported_newest()
        } else {
            verdict(newest)
        };
    };
    let reported = |t: &&&TaskRow| t.report.as_ref().is_some_and(|r| ran(r, cmd));
    if let Some(t) = runs.iter().find(reported) {
        return verdict(t);
    }
    if let Some(c) = cancelled_newest() {
        return c;
    }
    if ended_unreported(newest) {
        return unreported_newest();
    }
    // No run reported this command. A run that failed or broke still
    // fails the item; a passing one that skipped it asks for another.
    let v = verdict(newest);
    if v.state == "fail" {
        return v;
    }
    let finished = runs.len();
    if finished >= UNREPORTED_TEST_RUNS {
        return from_run(
            check(
                line,
                kind,
                "fail",
                format!("{finished} test runs did not report running {cmd}"),
            ),
            newest,
        );
    }
    check(
        line,
        kind,
        "pending",
        format!("the test run did not report running {cmd}"),
    )
}

fn ci_check(
    s: &Store,
    item_id: i64,
    line: &str,
    name: Option<&str>,
    now: i64,
) -> Result<CondCheck, IpcError> {
    let pending = |d: &str| check(line, "ci", "pending", d);
    let Some((ev, checked_at)) = s.item_pr_evidence(item_id)? else {
        return Ok(pending("no PR reading for this task"));
    };
    if is_stale(checked_at, now) {
        return Ok(pending("the last PR reading is old"));
    }
    if let (Some(h), Some(l)) = (&ev.head_oid, &ev.local_head) {
        if h != l {
            return Ok(pending("the PR is on another commit than the checkout"));
        }
    }
    let c = &ev.checks;
    if c.total == 0 {
        return Ok(pending("the PR has no checks"));
    }
    let complete = c.failing_total as usize <= c.failing.len();
    let mut out = match name {
        Some(n) => {
            if c.failing.iter().any(|f| f.name.eq_ignore_ascii_case(n)) {
                check(line, "ci", "fail", format!("{n} failed"))
            } else if c.failing_total == 0 && c.pending == 0 {
                check(line, "ci", "pass", format!("all {} checks passed", c.total))
            } else if c.pending > 0 {
                pending(&format!("{} checks are still running", c.pending))
            } else if complete {
                check(
                    line,
                    "ci",
                    "pass",
                    format!("{n} is not among the {} failing checks", c.failing_total),
                )
            } else {
                pending(&format!("{} checks failed, not all named", c.failing_total))
            }
        }
        None => {
            if c.failing_total > 0 {
                check(
                    line,
                    "ci",
                    "fail",
                    format!("{} checks failed", c.failing_total),
                )
            } else if c.pending > 0 {
                pending(&format!("{} checks are still running", c.pending))
            } else {
                check(line, "ci", "pass", format!("all {} checks passed", c.total))
            }
        }
    };
    out.at = checked_at;
    Ok(out)
}

/// The lines that decide `item`: its own, then its mission's when it is
/// that mission's root.
pub fn lines_for(s: &Store, item: &WorkItemRow) -> Result<Vec<String>, IpcError> {
    let mut lines = item.done_when.clone();
    if let Some(m) = s.item_mission(item.id)? {
        if let Some(m) = s.get_mission(m)? {
            if m.root_item_id == Some(item.id) {
                for l in m.done_when {
                    if !lines.contains(&l) {
                        lines.push(l);
                    }
                }
            }
        }
    }
    Ok(lines)
}

/// `item`'s verification as of `now`, `None` when it has no lines.
pub fn verification(
    s: &Store,
    item: &WorkItemRow,
    now: i64,
) -> Result<Option<Verification>, IpcError> {
    verification_with(s, item, None, now)
}

/// [`verification`], reusing `recorded` (the item's
/// `latest_verifications`) when the caller already read them, as
/// `graph::build` does for an implemented item.
pub fn verification_with(
    s: &Store,
    item: &WorkItemRow,
    recorded: Option<&[VerificationRow]>,
    now: i64,
) -> Result<Option<Verification>, IpcError> {
    let lines = lines_for(s, item)?;
    if lines.is_empty() {
        return Ok(None);
    }
    let read;
    let recorded = match recorded {
        Some(r) => r,
        None => {
            read = s.latest_verifications(item.id)?;
            &read[..]
        }
    };
    let checks = lines
        .iter()
        .map(|l| check_line(s, item, l, recorded, now))
        .collect::<Result<Vec<_>, _>>()?;
    let state = if checks.iter().any(|c| c.state == "fail") {
        "failed"
    } else if checks.iter().all(|c| c.state == "pass") {
        "verified"
    } else {
        "unverified"
    };
    Ok(Some(Verification {
        state: state.into(),
        checks,
    }))
}

use crate::store::now_unix;

/// What `done_when` and `verify` answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifyOutcome {
    pub item_id: i64,
    #[serde(default)]
    pub changed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<Verification>,
}

/// `work_link { action: done_when, item_id, done_when: [...] }`: replace an
/// item's condition lines (`[]` clears them).
pub fn set_done_when(
    args: &WorkLinkArgs,
    store: &Mutex<Store>,
    scope: &ViewScope,
) -> Result<VerifyOutcome, IpcError> {
    let item_id = args
        .item_id
        .ok_or_else(|| IpcError::new(codes::E_INVALID, "done_when needs item_id"))?;
    let lines = args
        .done_when
        .as_deref()
        .ok_or_else(|| IpcError::new(codes::E_INVALID, "done_when needs done_when (a list)"))?;
    let s = lock(store)?;
    visible_item(&s, scope, item_id)?;
    require_mission_change(&s, scope, item_id)?;
    let changed = s.set_item_done_when(item_id, lines, &super::graph::actor(scope))?;
    let item = visible_item(&s, scope, item_id)?;
    Ok(VerifyOutcome {
        item_id,
        changed,
        verification: verification(&s, &item, now_unix())?,
    })
}

/// `work_link { action: verify, item_id, line, ok, note? }`: a person
/// records a check of one of the item's lines. A person's act, as accepting
/// a proposal is: an agent never verifies, its own work or anybody's.
///
/// `line: "run evidence"` (`gate::EVIDENCE_LINE`) is the completion gate's
/// override for an implement run that left no git evidence: `ok: true`
/// needs a `note`, the reason, and holds until a newer implement run.
/// `line: "ai check"` (`ticket_check::CHECK_LINE`) accepts an AI check
/// that did not pass.
pub fn verify(
    args: &WorkLinkArgs,
    store: &Mutex<Store>,
    scope: &ViewScope,
) -> Result<VerifyOutcome, IpcError> {
    person_decides(scope)?;
    let item_id = args
        .item_id
        .ok_or_else(|| IpcError::new(codes::E_INVALID, "verify needs item_id"))?;
    let line = args
        .line
        .as_deref()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .ok_or_else(|| IpcError::new(codes::E_INVALID, "verify needs line"))?;
    let ok = args
        .ok
        .ok_or_else(|| IpcError::new(codes::E_INVALID, "verify needs ok (true or false)"))?;
    let s = lock(store)?;
    let item = visible_item(&s, scope, item_id)?;
    require_mission_change(&s, scope, item_id)?;
    let own_line = lines_for(&s, &item)?.iter().any(|l| l == line);
    if !own_line && line == super::gate::EVIDENCE_LINE {
        // The completion gate's evidence override: a person accepts an
        // implement run that left no commits or files, and says why.
        if s.latest_item_task(item_id, "implement")?.is_none() {
            return Err(IpcError::new(
                codes::E_INVALID,
                format!("work item {item_id} has no implement run to vouch for"),
            ));
        }
        if ok && args.note.as_deref().is_none_or(|n| n.trim().is_empty()) {
            return Err(IpcError::new(
                codes::E_INVALID,
                "overriding the run evidence needs a note: the reason",
            ));
        }
    } else if !own_line && line == super::ticket_check::CHECK_LINE {
        // Accept anyway: a person overrules an AI check that did not pass
        // (`ticket_check`); it holds until a newer check.
        if s.latest_item_task(item_id, super::ticket_check::ROLE)?
            .is_none()
        {
            return Err(IpcError::new(
                codes::E_INVALID,
                format!("work item {item_id} has no AI check to accept"),
            ));
        }
    } else if !own_line {
        return Err(IpcError::new(
            codes::E_INVALID,
            format!("work item {item_id} has no done_when line {line:?}"),
        ));
    }
    s.record_verification(
        item_id,
        line,
        ok,
        &super::graph::actor(scope),
        args.note.as_deref(),
    )?;
    Ok(VerifyOutcome {
        item_id,
        changed: true,
        verification: verification(&s, &item, now_unix())?,
    })
}

#[cfg(test)]
mod tests;
