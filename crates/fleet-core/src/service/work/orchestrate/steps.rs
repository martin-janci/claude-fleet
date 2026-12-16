//! The deterministic loop (orchestration O4, design 2026-10-07 §5.3): the
//! mechanical next steps of a mission, decided without a model.
//!
//! [`plan_steps`] is pure over a mission's graph and attempts. It answers
//! what the loop would do next: run what is ready up to the mission's
//! parallelism, retry a failure once more with its error, send finished
//! work to review and test when its `done_when` asks for them, close what
//! is verified, complete a finite mission whose members are all done. What
//! needs judgment (the same error twice, retries spent, the task budget
//! used) becomes an `ask`, which only a person answers.
//!
//! The steps are shown on the mission (its Ready cards), applied by a
//! person (*Start wave*, a card's button), and applied by the loop itself
//! only at the level a person's grant allows (O6).

use crate::service::work::graph::{GraphNode, MissionGraph};
use crate::service::work::verify::{parse_cond, Cond};
use crate::store::{MissionRow, MissionTaskCounts, TaskRow, WorkItemRow};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

/// The steps the loop never takes itself, at any level. An `ask` needs a
/// person's answer. `complete` declares the mission done, and what makes it
/// due (items closed, `done_when` lines passed) rests partly on what agents
/// report: a worker's own `done` closes an item without lines, a reviewer's
/// or tester's report passes a `review` or `test` line. Mission completion
/// is never an agent's call (transition plan, "Where AI never decides"), so
/// a person presses it, and Fleet still checks it is due (review round 15,
/// F19).
pub const PERSON_ONLY_STEPS: [&str; 2] = ["ask", "complete"];

/// The kinds a step takes.
pub const STEP_KINDS: [&str; 8] = [
    "run",
    "retry",
    "review",
    "test",
    "close",
    "integrate",
    "complete",
    "ask",
];

/// The level at which the loop takes a mechanical step without a person.
pub const AUTO_LEVEL: i64 = 2;

/// One next step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Step {
    /// One of [`STEP_KINDS`].
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_id: Option<i64>,
    /// The run's role, for run / retry / review / test / integrate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// Why, in a sentence.
    pub reason: String,
    /// What the run's prompt adds: the last error, the reviewer's words,
    /// the command to test. Worker text, so it is quoted, never obeyed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    /// `true`: the loop may take it itself at [`AUTO_LEVEL`]; `false`
    /// (an ask, or completing the mission): only a person.
    pub auto: bool,
}

impl Step {
    /// Whether this step is an implement run (a `run` or a `retry`).
    pub fn is_impl(&self) -> bool {
        matches!(self.kind.as_str(), "run" | "retry") && implements(self.role.as_deref())
    }

    fn new(kind: &str, item: Option<i64>, role: Option<&str>, reason: String) -> Step {
        Step {
            kind: kind.into(),
            item_id: item,
            role: role.map(str::to_string),
            reason,
            context: None,
            auto: !PERSON_ONLY_STEPS.contains(&kind),
        }
    }

    fn with_context(mut self, c: impl Into<String>) -> Step {
        let c: String = c.into();
        self.context = (!c.trim().is_empty()).then(|| c.chars().take(2000).collect());
        self
    }

    /// The key a step is named by in a request to take it.
    pub fn key(&self) -> String {
        format!("{}:{}", self.kind, self.item_id.unwrap_or(0))
    }
}

/// What [`plan_steps`] reads.
pub struct StepInput<'a> {
    pub mission: &'a MissionRow,
    pub graph: &'a MissionGraph,
    pub items: &'a [WorkItemRow],
    /// Every member's attempts, newest first.
    pub attempts: &'a HashMap<i64, Vec<TaskRow>>,
    pub counts: MissionTaskCounts,
    /// Runs open at once: the policy's, or less when a grant says so.
    pub max_parallel: u32,
}

fn failure_text(t: &TaskRow) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(e) = t.error.as_deref().filter(|e| !e.trim().is_empty()) {
        parts.push(e.trim().to_string());
    }
    if let Some(r) = &t.report {
        if !r.blockers.is_empty() {
            parts.push(format!("blockers: {}", r.blockers.join("; ")));
        }
        if !r.summary.is_empty() && parts.is_empty() {
            parts.push(r.summary.clone());
        }
    } else if t.state == "done" {
        parts.push(crate::service::work::report::REPORT_MISSING.to_string());
    }
    parts.join(" — ")
}

/// Whether an attempt ended without the work: failed, cancelled, or done
/// with a reported outcome other than `done`, or with no report at all.
/// A marker with no block is no evidence the work was done, so it is not
/// taken for success (TASK-289): the item is retried, or asked about.
pub fn attempt_failed(t: &TaskRow) -> bool {
    match t.state.as_str() {
        "failed" | "cancelled" => true,
        "done" => t.report.as_ref().is_none_or(|r| r.outcome != "done"),
        _ => false,
    }
}

/// Whether a run's role is implement (a run without one is too).
fn implements(role: Option<&str>) -> bool {
    matches!(role, None | Some("implement"))
}

fn is_impl(t: &TaskRow) -> bool {
    implements(t.role.as_deref())
}

/// Whether `t` is an open (queued or running) implement run.
pub fn open_impl(t: &TaskRow) -> bool {
    matches!(t.state.as_str(), "queued" | "running") && is_impl(t)
}

/// PURE: the mission's next steps, in graph order.
pub fn plan_steps(input: &StepInput<'_>) -> Vec<Step> {
    plan_steps_holding(input, &HashSet::new())
}

/// [`plan_steps`], with no test run for the items in `held_tests` (a lane
/// whose tests wait for its end, `lanes::held_lane_tests`): a held test
/// takes no slot and spends no attempt.
pub fn plan_steps_holding(input: &StepInput<'_>, held_tests: &HashSet<i64>) -> Vec<Step> {
    plan_steps_deciding(input, held_tests, None)
}

/// [`plan_steps_holding`], with the failure questions of `decided` taken as
/// answered "retry": no `ask` for its spent retries or for the same failure
/// twice. Those asks are what the planner is called about, so its retry of
/// that item is judged by the remaining gates alone (review w08-1).
pub fn plan_steps_deciding(
    input: &StepInput<'_>,
    held_tests: &HashSet<i64>,
    decided: Option<i64>,
) -> Vec<Step> {
    let m = input.mission;
    let p = &m.policy;
    let mut steps: Vec<Step> = Vec::new();
    if m.state != "active" || !crate::store::mode_runs_loop(&m.mode) {
        return steps;
    }
    let root = m.root_item_id;
    let members: HashMap<i64, &WorkItemRow> = input.items.iter().map(|i| (i.id, i)).collect();
    // The root is the mission's container: it runs only when it is all
    // there is.
    let sole_root = input.items.len() == 1 && root.is_some();
    let runnable = |n: &GraphNode| Some(n.item_id) != root || sole_root;
    let no_attempts: Vec<TaskRow> = Vec::new();
    let budget_left = (p.max_tasks as i64 - input.counts.total).max(0);
    let mut slots = (input.max_parallel as i64 - input.counts.open).max(0);
    let mut spent = 0i64;
    // Whether any node's step was dropped for the attempt budget, in any
    // arm (review w28-4): a failed item with retries left or a finished
    // one waiting for its review or test gets no step either.
    let over_budget = std::cell::Cell::new(false);
    let take = |slots: &mut i64, spent: &mut i64| -> bool {
        if *slots > 0 && *spent < budget_left {
            *slots -= 1;
            *spent += 1;
            true
        } else {
            if *spent >= budget_left {
                over_budget.set(true);
            }
            false
        }
    };
    let mut budget_asked = false;
    for n in &input.graph.nodes {
        if !runnable(n) {
            continue;
        }
        let Some(item) = members.get(&n.item_id) else {
            continue;
        };
        let tries = input.attempts.get(&n.item_id).unwrap_or(&no_attempts);
        let impls: Vec<&TaskRow> = tries.iter().filter(|t| is_impl(t)).collect();
        let open_role = |role: &str| {
            tries.iter().any(|t| {
                t.role.as_deref() == Some(role) && matches!(t.state.as_str(), "queued" | "running")
            })
        };
        let title = &item.title;
        match n.state.as_str() {
            "ready" => {
                if take(&mut slots, &mut spent) {
                    steps.push(Step::new(
                        "run",
                        Some(n.item_id),
                        Some("implement"),
                        format!("{title} is ready"),
                    ));
                } else if budget_left - spent <= 0 && !budget_asked {
                    budget_asked = true;
                    steps.push(Step::new(
                        "ask",
                        None,
                        None,
                        format!("the mission used its {} attempts", p.max_tasks),
                    ));
                }
            }
            "failed" => {
                let failures: Vec<&&TaskRow> = impls.iter().filter(|t| attempt_failed(t)).collect();
                let same_twice = failures.len() >= 2
                    && failure_text(failures[0]) == failure_text(failures[1])
                    && !failure_text(failures[0]).is_empty();
                let last = failures
                    .first()
                    .map(|t| failure_text(t))
                    .unwrap_or_default();
                let answered = decided == Some(n.item_id);
                if same_twice && !answered {
                    steps.push(
                        Step::new(
                            "ask",
                            Some(n.item_id),
                            None,
                            format!("{title} failed twice the same way"),
                        )
                        .with_context(last),
                    );
                } else if impls.len() as u32 > p.max_retries && !answered {
                    steps.push(
                        Step::new(
                            "ask",
                            Some(n.item_id),
                            None,
                            format!(
                                "{title} failed {} times; its retries are spent",
                                impls.len()
                            ),
                        )
                        .with_context(last),
                    );
                } else if take(&mut slots, &mut spent) {
                    steps.push(
                        Step::new(
                            "retry",
                            Some(n.item_id),
                            Some("implement"),
                            format!(
                                "{title} failed; attempt {} of {}",
                                impls.len() + 1,
                                p.max_retries + 1
                            ),
                        )
                        .with_context(last),
                    );
                }
            }
            "verifying" => {
                steps.extend(verify_steps(
                    n,
                    title,
                    p.require_review,
                    tries,
                    &open_role,
                    if decided == Some(n.item_id) {
                        u32::MAX
                    } else {
                        p.max_retries
                    },
                    held_tests.contains(&n.item_id),
                    &mut || take(&mut slots, &mut spent),
                ));
            }
            _ => {}
        }
    }
    if over_budget.get() && !budget_asked {
        steps.push(Step::new(
            "ask",
            None,
            None,
            format!("the mission used its {} attempts", p.max_tasks),
        ));
    }
    // A finite mission whose members are all done completes, once its own
    // done_when (on the root) holds.
    if m.mode == "finite" && !input.items.is_empty() {
        let others_done = input
            .items
            .iter()
            .filter(|i| Some(i.id) != root || sole_root)
            .all(|i| i.status_category == "done");
        let root_ok = root
            .and_then(|r| input.graph.nodes.iter().find(|n| n.item_id == r))
            .map(|n| {
                n.verification
                    .as_ref()
                    .is_none_or(|v| v.state == "verified")
            })
            .unwrap_or(true);
        if others_done && root_ok {
            steps.push(Step::new(
                "complete",
                root,
                None,
                "every task is done and the mission's done_when holds".into(),
            ));
        }
    }
    // A tracker's ticket is closed in its tracker: fleet cannot set its
    // status (`set_item_status` refuses), so a `close` step for one failed
    // every pass and nothing told a person to move the ticket (w23-3).
    for step in &mut steps {
        if step.kind != "close" {
            continue;
        }
        let Some(item) = step
            .item_id
            .and_then(|id| input.items.iter().find(|i| i.id == id))
            .filter(|i| i.tracker_id.is_some())
        else {
            continue;
        };
        let name = item.key.as_deref().unwrap_or(&item.title);
        *step = Step::new(
            "ask",
            step.item_id,
            None,
            format!("{name} is finished here; move it to done in its tracker"),
        );
    }
    steps
}

/// `n`'s close, or, when its implement run left no git evidence (completion
/// gate, `gate::RunEvidence`), an ask that names what is missing: the loop
/// never closes work nothing shows was done, and a person answers it by
/// overriding the evidence with a reason or sending the work back. Nothing
/// while the run has not finished.
fn close_step(n: &GraphNode, title: &str, reason: String) -> Option<Step> {
    match n.evidence.as_ref() {
        Some(e) if e.state == "missing" => Some(
            Step::new(
                "ask",
                Some(n.item_id),
                None,
                format!("{title} has no run evidence"),
            )
            .with_context(e.detail.clone()),
        ),
        Some(e) if e.state == "pending" => None,
        _ => Some(Step::new("close", Some(n.item_id), None, reason)),
    }
}

/// The steps of an item whose implementation finished: review and test
/// runs its lines ask for, a retry when a reviewer or tester found it not
/// done, and closing it once it is verified. No test run while
/// `test_held`.
#[allow(clippy::too_many_arguments)]
fn verify_steps(
    n: &GraphNode,
    title: &str,
    require_review: bool,
    tries: &[TaskRow],
    open_role: &dyn Fn(&str) -> bool,
    max_retries: u32,
    test_held: bool,
    take: &mut dyn FnMut() -> bool,
) -> Vec<Step> {
    let mut out = Vec::new();
    let impls: Vec<&TaskRow> = tries.iter().filter(|t| is_impl(t)).collect();
    let Some(v) = &n.verification else {
        // No lines: done means done, after a review when the policy asks.
        // The review that counts is one newer than the latest
        // implementation (`tries` is newest first).
        let latest_impl = impls.first().map(|t| t.id);
        let review = tries
            .iter()
            .find(|t| t.role.as_deref() == Some("review") && latest_impl.is_none_or(|i| t.id > i));
        if let Some(r) = review.filter(|r| {
            require_review && matches!(r.state.as_str(), "done" | "failed" | "cancelled")
        }) {
            if !attempt_failed(r) {
                out.extend(close_step(
                    n,
                    title,
                    format!("{title} is implemented and reviewed"),
                ));
            } else if r.report.is_none() {
                // The reviewer's run gave no verdict, whether it printed
                // its marker without the block or stopped twice without
                // either and was failed: nothing says the implementation
                // is wrong, so it is not retried.
                out.push(
                    Step::new(
                        "ask",
                        Some(n.item_id),
                        None,
                        format!("the review of {title} ended without its report"),
                    )
                    .with_context(failure_text(r)),
                );
            } else if (impls.len() as u32) <= max_retries {
                if take() {
                    out.push(
                        Step::new(
                            "retry",
                            Some(n.item_id),
                            Some("implement"),
                            format!("{title} did not pass its review"),
                        )
                        .with_context(failure_text(r)),
                    );
                }
            } else {
                out.push(
                    Step::new(
                        "ask",
                        Some(n.item_id),
                        None,
                        format!("{title} did not pass its review"),
                    )
                    .with_context(failure_text(r)),
                );
            }
        } else if require_review && review.is_none() && !open_role("review") {
            if take() {
                out.push(Step::new(
                    "review",
                    Some(n.item_id),
                    Some("review"),
                    format!("{title} is implemented; the policy asks for a review"),
                ));
            }
        } else if !require_review {
            out.extend(close_step(
                n,
                title,
                format!("{title} is implemented and has no done_when"),
            ));
        }
        return out;
    };
    if v.state == "verified" {
        out.extend(close_step(n, title, format!("{title} is verified")));
        return out;
    }
    if v.state == "failed" {
        let why: Vec<String> = v
            .checks
            .iter()
            .filter(|c| c.state == "fail")
            .map(|c| format!("{}: {}", c.line, c.detail))
            .collect();
        // A retry the loop applies for the planner's answer to this ask
        // (`decided`: the retry cap lifted to `u32::MAX`) takes a line a
        // person failed too, with their reason as its context (review
        // w22-3): only a fresh plan asks about it.
        let by_run = max_retries == u32::MAX
            || v.checks
                .iter()
                .any(|c| c.state == "fail" && matches!(c.kind.as_str(), "review" | "test" | "ci"));
        if by_run && (impls.len() as u32) <= max_retries {
            if take() {
                out.push(
                    Step::new(
                        "retry",
                        Some(n.item_id),
                        Some("implement"),
                        format!("{title} is not done yet"),
                    )
                    .with_context(why.join("\n")),
                );
            }
        } else {
            out.push(
                Step::new(
                    "ask",
                    Some(n.item_id),
                    None,
                    format!("{title} did not pass its checks"),
                )
                .with_context(why.join("\n")),
            );
        }
        return out;
    }
    let mut test_planned = false;
    let mut asked: Vec<i64> = Vec::new();
    for c in v.checks.iter().filter(|c| c.state == "pending") {
        // A check run that ended without its report, past the one rerun
        // (`verify::unreported`): the line waits on it, so a person is
        // asked rather than the item sitting `verifying` with no step.
        let quiet = c
            .by
            .as_deref()
            .and_then(|b| b.strip_prefix("task:"))
            .and_then(|id| id.parse::<i64>().ok())
            .and_then(|id| tries.iter().find(|t| t.id == id))
            .filter(|t| t.report.is_none() && !matches!(t.state.as_str(), "queued" | "running"));
        if let Some(t) = quiet {
            if !asked.contains(&t.id) {
                asked.push(t.id);
                let what = if t.role.as_deref() == Some("review") {
                    "the review"
                } else {
                    "the test run"
                };
                let how = if t.state == "cancelled" {
                    "was cancelled"
                } else {
                    "ended without its report"
                };
                out.push(
                    Step::new(
                        "ask",
                        Some(n.item_id),
                        None,
                        format!("{what} of {title} {how}"),
                    )
                    .with_context(failure_text(t)),
                );
            }
            continue;
        }
        match parse_cond(&c.line) {
            Cond::Review if !open_role("review") && c.by.is_none() && take() => {
                out.push(Step::new(
                    "review",
                    Some(n.item_id),
                    Some("review"),
                    format!("{title} waits for its review"),
                ));
            }
            Cond::Test(cmd)
                if !test_planned
                    && !test_held
                    && !open_role("test")
                    && c.by.is_none()
                    && take() =>
            {
                test_planned = true;
                let what = cmd.clone().unwrap_or_else(|| "its tests".into());
                // One run answers every command still waiting, so two
                // `test:` lines do not need two runs.
                let cmds: Vec<String> = v
                    .checks
                    .iter()
                    .filter(|c| c.state == "pending" && c.by.is_none())
                    .filter_map(|c| match parse_cond(&c.line) {
                        Cond::Test(Some(c)) => Some(c),
                        _ => None,
                    })
                    .collect();
                out.push(
                    Step::new(
                        "test",
                        Some(n.item_id),
                        Some("test"),
                        format!("{title} waits for {what}"),
                    )
                    .with_context(if cmds.is_empty() {
                        "Run the project's tests.".into()
                    } else {
                        cmds.iter()
                            .map(|c| format!("Run exactly: {c}"))
                            .collect::<Vec<_>>()
                            .join("\n")
                    }),
                );
            }
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests;
