//! Findings → episodes in `autofix_findings`.

use super::{detector_of, Finding};
use crate::ipc_error::IpcError;
use crate::store::{AutofixRow, NewAutofixFinding, Store};

/// How long a fix has to make its finding disappear before it counts as failed.
pub const AUTOFIX_VERIFY_SECS: i64 = 600;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncOutcome {
    pub opened: Vec<i64>,
    pub cleared: Vec<i64>,
    pub failed: Vec<i64>,
}

/// Which kinds a scan is allowed to clear.
#[derive(Debug, Clone, Copy)]
pub enum Scope<'a> {
    All,
    Detector(&'a str),
}

impl Scope<'_> {
    fn covers(&self, kind: &str) -> bool {
        match self {
            Scope::All => true,
            Scope::Detector(id) => detector_of(kind).is_some_and(|d| d.id == *id),
        }
    }
}

pub fn sync(
    s: &Store,
    found: &[Finding],
    scope: Scope<'_>,
    now: i64,
) -> Result<SyncOutcome, IpcError> {
    sync_with(s, found, scope, &Judge::default(), now)
}

/// What a sync may conclude about a live row the scan did not report.
#[derive(Default)]
pub struct Judge<'a> {
    /// Hosts no detector could judge this pass (an unreachable host): their
    /// rows are left as they are, since a finding that was not looked for is
    /// not a finding that went away.
    pub unjudged_hosts: std::collections::BTreeSet<&'a str>,
    /// `(detector id, host)`: hosts one detector alone could not judge (it
    /// has no reading of them yet), though they answer.
    pub unjudged_for: std::collections::BTreeSet<(&'a str, &'a str)>,
    /// Detectors that could judge nothing this pass (an input they all
    /// need could not be read).
    pub unjudged_detectors: std::collections::BTreeSet<&'a str>,
    /// A row that dropped out for a reason other than a fix (its detector is
    /// off, its host or session is gone). It is `retired`, not `cleared`, so
    /// it never shows as fixed. `None`: every dropped row is `cleared`.
    #[allow(clippy::type_complexity)]
    pub retire: Option<&'a dyn Fn(&AutofixRow) -> bool>,
}

impl Judge<'_> {
    /// Why nothing looked for `row` this pass, when nothing did.
    fn unjudged(&self, row: &AutofixRow) -> Option<String> {
        let host = row.host_alias.as_deref();
        if let Some(h) = host.filter(|h| self.unjudged_hosts.contains(h)) {
            return Some(format!("{h} is unreachable"));
        }
        let detector = detector_of(&row.kind).map(|d| d.id)?;
        if self.unjudged_detectors.contains(detector) {
            return Some("fleet could not run this check".to_string());
        }
        let h = host.filter(|h| self.unjudged_for.contains(&(detector, *h)))?;
        Some(format!("fleet has no reading of {h} yet"))
    }
}

/// [`sync`], with a [`Judge`] saying which dropped rows were not judged
/// this pass and which went away without being fixed.
///
/// A row is cleared only when the scan could have reported it and did not,
/// and never while its dismissal runs: a finding that drops out of one scan
/// for an unrelated reason would otherwise come back as a new, undismissed
/// episode (and a Safe fix the person put off would run by itself).
pub fn sync_with(
    s: &Store,
    found: &[Finding],
    scope: Scope<'_>,
    judge: &Judge<'_>,
    now: i64,
) -> Result<SyncOutcome, IpcError> {
    let mut out = SyncOutcome::default();
    let mut seen = std::collections::BTreeSet::new();
    for f in found {
        let body = serde_json::to_string(&f.body).map_err(|e| {
            IpcError::new(
                crate::ipc_error::codes::E_INTERNAL,
                format!("finding body: {e}"),
            )
        })?;
        let (id, opened) = s.upsert_autofix_finding(
            &NewAutofixFinding {
                kind: &f.kind,
                subject: &f.subject,
                host_alias: f.host_alias.as_deref(),
                severity: f.severity.as_str(),
                body: &body,
            },
            now,
        )?;
        seen.insert(id);
        if opened {
            out.opened.push(id);
        }
    }
    for row in s.live_autofix_findings()? {
        if !scope.covers(&row.kind) {
            continue;
        }
        if !seen.contains(&row.id) {
            // Retired first: a switched-off detector or a removed host says
            // nothing more about the row, whether or not it can be reached.
            if judge.retire.is_some_and(|r| r(&row)) {
                s.set_autofix_state(row.id, "retired", None, now)?;
                continue;
            }
            if let Some(why) = judge.unjudged(&row) {
                // A fix nobody can check is not a fix that failed, and not
                // one still being checked for ever: past the verify window
                // the row waits, open, for the next look.
                if row.state == "verifying"
                    && row
                        .last_attempt_at
                        .is_some_and(|t| now - t >= AUTOFIX_VERIFY_SECS)
                {
                    s.set_autofix_state(
                        row.id,
                        "open",
                        Some(&format!("could not check: {why}")),
                        now,
                    )?;
                }
                continue;
            }
            if row.state == "dismissed" && row.dismissed_until.is_some_and(|u| u > now) {
                continue;
            }
            s.set_autofix_state(row.id, "cleared", None, now)?;
            out.cleared.push(row.id);
            continue;
        }
        match row.state.as_str() {
            "dismissed" if row.dismissed_until.is_some_and(|u| u <= now) => {
                s.set_autofix_state(row.id, "open", None, now)?;
            }
            "verifying"
                if row
                    .last_attempt_at
                    .is_some_and(|t| now - t >= AUTOFIX_VERIFY_SECS) =>
            {
                s.set_autofix_state(
                    row.id,
                    "apply_failed",
                    Some("the fix ran, but the problem is still there"),
                    now,
                )?;
                out.failed.push(row.id);
            }
            _ => {}
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::autofix::{FindingBody, Severity};
    use crate::store::Store;

    fn f(kind: &str) -> Finding {
        Finding {
            kind: kind.into(),
            subject: "hub".into(),
            host_alias: None,
            severity: Severity::Info,
            body: FindingBody {
                title: "t".into(),
                explanation: "e".into(),
                evidence: vec![],
                fix: None,
                action: None,
            },
        }
    }

    #[test]
    fn found_opens_and_vanished_clears() {
        let s = Store::open_in_memory().unwrap();
        let o = sync(&s, &[f("operator_unbound")], Scope::All, 10).unwrap();
        assert_eq!(o.opened.len(), 1);
        let o = sync(&s, &[], Scope::All, 20).unwrap();
        assert_eq!(o.cleared.len(), 1);
        assert!(s.live_autofix_findings().unwrap().is_empty());
    }

    #[test]
    fn a_detector_rescan_leaves_other_detectors_alone() {
        let s = Store::open_in_memory().unwrap();
        sync(
            &s,
            &[f("operator_unbound"), f("host.hooks_silent")],
            Scope::All,
            10,
        )
        .unwrap();
        let o = sync(&s, &[], Scope::Detector("operator_unbound"), 20).unwrap();
        assert_eq!(o.cleared.len(), 1);
        let live = s.live_autofix_findings().unwrap();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].kind, "host.hooks_silent");
    }

    #[test]
    fn an_expired_dismissal_reopens() {
        let s = Store::open_in_memory().unwrap();
        let id = sync(&s, &[f("k")], Scope::All, 10).unwrap().opened[0];
        s.dismiss_autofix_finding(id, 50).unwrap();
        sync(&s, &[f("k")], Scope::All, 40).unwrap();
        assert_eq!(s.autofix_finding(id).unwrap().unwrap().state, "dismissed");
        sync(&s, &[f("k")], Scope::All, 60).unwrap();
        assert_eq!(s.autofix_finding(id).unwrap().unwrap().state, "open");
    }

    #[test]
    fn a_fix_that_did_not_help_fails_after_the_verify_window() {
        let s = Store::open_in_memory().unwrap();
        let id = sync(&s, &[f("k")], Scope::All, 10).unwrap().opened[0];
        s.mark_autofix_attempt(id, 100).unwrap();
        sync(&s, &[f("k")], Scope::All, 100 + AUTOFIX_VERIFY_SECS - 1).unwrap();
        assert_eq!(s.autofix_finding(id).unwrap().unwrap().state, "verifying");
        let o = sync(&s, &[f("k")], Scope::All, 100 + AUTOFIX_VERIFY_SECS).unwrap();
        assert_eq!(o.failed, vec![id]);
        let row = s.autofix_finding(id).unwrap().unwrap();
        assert_eq!(row.state, "apply_failed");
        assert!(row.last_error.unwrap().contains("still there"));
    }

    #[test]
    fn a_dismissal_outlives_a_scan_that_missed_the_finding() {
        let s = Store::open_in_memory().unwrap();
        let id = sync(&s, &[f("k")], Scope::All, 10).unwrap().opened[0];
        s.dismiss_autofix_finding(id, 50).unwrap();
        let o = sync(&s, &[], Scope::All, 20).unwrap();
        assert!(o.cleared.is_empty());
        let o = sync(&s, &[f("k")], Scope::All, 30).unwrap();
        assert!(o.opened.is_empty(), "the same episode, still dismissed");
        assert_eq!(s.autofix_finding(id).unwrap().unwrap().state, "dismissed");
        // Once the dismissal ends, a finding that is gone is cleared.
        let o = sync(&s, &[], Scope::All, 60).unwrap();
        assert_eq!(o.cleared, vec![id]);
    }

    #[test]
    fn an_unjudged_hosts_rows_are_left_alone() {
        let s = Store::open_in_memory().unwrap();
        let mut on_h1 = f("host.hooks_silent");
        on_h1.subject = "host:h1".into();
        on_h1.host_alias = Some("h1".into());
        let id = sync(&s, &[on_h1], Scope::All, 10).unwrap().opened[0];
        s.mark_autofix_attempt(id, 15).unwrap();
        let judge = Judge {
            unjudged_hosts: std::collections::BTreeSet::from(["h1"]),
            ..Default::default()
        };
        let o = sync_with(&s, &[], Scope::All, &judge, 20).unwrap();
        assert!(o.cleared.is_empty(), "not looked at is not fixed");
        assert_eq!(s.autofix_finding(id).unwrap().unwrap().state, "verifying");
        let o = sync(&s, &[], Scope::All, 30).unwrap();
        assert_eq!(o.cleared, vec![id], "judged and gone: cleared");
    }

    /// r01-6: a fix nobody can check (the host stopped answering) does not
    /// stay `verifying` for ever: past the window it waits, open, with why.
    #[test]
    fn an_unjudged_verifying_row_goes_back_to_open_after_the_verify_window() {
        let s = Store::open_in_memory().unwrap();
        let mut on_h1 = f("host.hooks_silent");
        on_h1.subject = "host:h1".into();
        on_h1.host_alias = Some("h1".into());
        let id = sync(&s, &[on_h1], Scope::All, 10).unwrap().opened[0];
        s.mark_autofix_attempt(id, 15).unwrap();
        let judge = Judge {
            unjudged_hosts: std::collections::BTreeSet::from(["h1"]),
            ..Default::default()
        };
        sync_with(&s, &[], Scope::All, &judge, 15 + AUTOFIX_VERIFY_SECS - 1).unwrap();
        assert_eq!(s.autofix_finding(id).unwrap().unwrap().state, "verifying");
        let o = sync_with(&s, &[], Scope::All, &judge, 15 + AUTOFIX_VERIFY_SECS).unwrap();
        assert!(o.cleared.is_empty() && o.failed.is_empty(), "{o:?}");
        let row = s.autofix_finding(id).unwrap().unwrap();
        assert_eq!(row.state, "open");
        assert_eq!(
            row.last_error.as_deref(),
            Some("could not check: h1 is unreachable")
        );
        assert_eq!(row.attempts, 1, "the try that ran still counts");
    }

    /// r01-5: one detector with no reading of a host leaves its own rows
    /// there alone, and only its own.
    #[test]
    fn a_detector_without_a_reading_leaves_only_its_own_rows() {
        let s = Store::open_in_memory().unwrap();
        let on = |kind: &str| {
            let mut x = f(kind);
            x.subject = "host:h1".into();
            x.host_alias = Some("h1".into());
            x
        };
        let o = sync(
            &s,
            &[on("host_mcp_entry.missing"), on("host.hooks_silent")],
            Scope::All,
            10,
        )
        .unwrap();
        let (mcp, hooks) = (o.opened[0], o.opened[1]);
        let judge = Judge {
            unjudged_for: std::collections::BTreeSet::from([("host_mcp_entry", "h1")]),
            ..Default::default()
        };
        let o = sync_with(&s, &[], Scope::All, &judge, 20).unwrap();
        assert_eq!(o.cleared, vec![hooks]);
        assert_eq!(s.autofix_finding(mcp).unwrap().unwrap().state, "open");
        // A detector that could run nothing: every row of it stays.
        let judge = Judge {
            unjudged_detectors: std::collections::BTreeSet::from(["host_mcp_entry"]),
            ..Default::default()
        };
        let o = sync_with(&s, &[], Scope::All, &judge, 30).unwrap();
        assert!(o.cleared.is_empty());
        let o = sync(&s, &[], Scope::All, 40).unwrap();
        assert_eq!(o.cleared, vec![mcp]);
    }

    #[test]
    fn a_verifying_row_that_vanished_is_cleared() {
        let s = Store::open_in_memory().unwrap();
        let id = sync(&s, &[f("k")], Scope::All, 10).unwrap().opened[0];
        s.mark_autofix_attempt(id, 100).unwrap();
        let o = sync(&s, &[], Scope::All, 101).unwrap();
        assert_eq!(o.cleared, vec![id]);
    }

    #[test]
    fn a_retired_row_is_not_cleared_and_never_counts_as_fixed() {
        let s = Store::open_in_memory().unwrap();
        let id = sync(&s, &[f("k")], Scope::All, 10).unwrap().opened[0];
        s.mark_autofix_attempt(id, 15).unwrap();
        let retire = |r: &AutofixRow| r.kind == "k";
        let judge = Judge {
            retire: Some(&retire),
            ..Default::default()
        };
        let o = sync_with(&s, &[], Scope::All, &judge, 20).unwrap();
        assert!(o.cleared.is_empty());
        assert_eq!(s.autofix_finding(id).unwrap().unwrap().state, "retired");
        assert!(s.live_autofix_findings().unwrap().is_empty());
        assert!(s.recently_fixed_autofix_findings(0).unwrap().is_empty());
    }
}
