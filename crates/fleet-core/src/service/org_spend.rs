//! Org administration phase C: each org's estimated spend, and its budget
//! (`docs/superpowers/specs/2026-10-06-org-administration-design.md`).
//!
//! Spend is `usage_daily_org` (migration 106): the live rows only — a
//! backfill row is history a first read of a transcript booked, not spend in
//! the window. Plus `aux_usage`: the `claude -p` runs fleet starts on its
//! own for the org (review w43-3), listed under nobody's by person. Those
//! are keyed by the TICKET's org (`item_org`) where the run has a ticket,
//! while a session's rows are keyed by the session's org. A budget is `budget.org_daily_usd` / `budget.org_monthly_usd`,
//! each org's own value else the fleet's (`settings::get_string_for`); `0`
//! is none. Fleet warns when an org reaches one; it never stops a session.
//!
//! **Who may see it.** An org's spend is a sum over its sessions, other
//! people's private ones among them, so it follows the rule `fleet_health`'s
//! `usage_by_day` already keeps for a person's device: all or nothing, and
//! only a caller that sees every session row there is gets it
//! ([`sees_all_spend`]). A one-person fleet's owner always does.

use crate::service::settings;
use crate::store::Store;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const SECS_PER_DAY: i64 = 86_400;

/// One org's live spend, in micro-USD.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrgSpend {
    /// Today (UTC).
    pub today_micros: i64,
    /// The last 7 UTC days, today included.
    pub week_micros: i64,
    /// This calendar month (UTC).
    pub month_micros: i64,
}

/// Which budget an org has reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Period {
    Daily,
    Monthly,
    /// A value a newer hub sends that this build does not know (w29-2):
    /// read as this, so the whole answer still decodes.
    #[serde(other)]
    Unknown,
}

/// An org at or over one of its budgets, as `fleet_health.org_budgets`
/// lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrgBudgetAlert {
    pub org_id: i64,
    pub org: String,
    pub period: Period,
    pub spent_micros: i64,
    pub budget_micros: i64,
}

/// The UTC day number the calendar month of `day` starts on.
pub fn month_start_day(day: i64) -> i64 {
    let dd: i64 = crate::service::usage::day_string(day)[8..]
        .parse()
        .unwrap_or(1);
    day - (dd - 1)
}

/// Every org's live spend at `now`, for the orgs that spent anything in
/// the window.
pub fn spend_by_org(s: &Store, now: i64) -> BTreeMap<i64, OrgSpend> {
    let today = now.div_euclid(SECS_PER_DAY);
    let read = |since: i64| s.org_live_cost_since(since).unwrap_or_default();
    let (day, week, month) = (read(today), read(today - 6), read(month_start_day(today)));
    let mut out: BTreeMap<i64, OrgSpend> = BTreeMap::new();
    for org in day.keys().chain(week.keys()).chain(month.keys()) {
        out.entry(*org).or_insert(OrgSpend {
            today_micros: day.get(org).copied().unwrap_or(0),
            week_micros: week.get(org).copied().unwrap_or(0),
            month_micros: month.get(org).copied().unwrap_or(0),
        });
    }
    out
}

/// How many UTC days an org's spend series covers, today last.
pub const SERIES_DAYS: i64 = 14;

/// One day of an org's spend series.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpendDay {
    /// `YYYY-MM-DD` (UTC).
    pub day: String,
    pub cost_micros: i64,
}

/// Org `org`'s live spend on each of the last [`SERIES_DAYS`] UTC days at
/// `now`, oldest first and today last; a day it spent nothing reads `0`.
pub fn series(s: &Store, org: i64, now: i64) -> Vec<SpendDay> {
    let today = now.div_euclid(SECS_PER_DAY);
    let first = today - (SERIES_DAYS - 1);
    let got = s.org_live_cost_by_day(org, first).unwrap_or_default();
    (first..=today)
        .map(|d| SpendDay {
            day: crate::service::usage::day_string(d),
            cost_micros: got.get(&d).copied().unwrap_or(0),
        })
        .collect()
}

/// One person's share of an org's live spend (redesign 11.8), in
/// micro-USD; `person_id` absent is nobody's: routines, missions and
/// sessions nobody claimed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersonSpend {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub person_id: Option<i64>,
    /// Their display name, else their name; absent for nobody's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub today_micros: i64,
    pub week_micros: i64,
    pub month_micros: i64,
}

/// Org `org`'s live spend at `now` by person, for everyone who spent in
/// the month or the week: most this month first, nobody's last. The rows
/// add up to the org's own figures; the caller decides whether to show them
/// at all ([`sees_all_spend`]), never which.
pub fn by_person(s: &Store, org: i64, now: i64) -> Vec<PersonSpend> {
    let today = now.div_euclid(SECS_PER_DAY);
    let read = |since: i64| s.org_person_live_cost_since(org, since).unwrap_or_default();
    let (day, week, month) = (read(today), read(today - 6), read(month_start_day(today)));
    let mut ids: Vec<i64> = week.keys().chain(month.keys()).copied().collect();
    ids.sort_unstable();
    ids.dedup();
    let mut out: Vec<PersonSpend> = ids
        .into_iter()
        .map(|id| {
            let person = (id != 0).then_some(id);
            let name = person
                .and_then(|p| s.get_person(p).ok().flatten())
                .map(|p| p.display_name.unwrap_or(p.name));
            PersonSpend {
                person_id: person,
                name: name.or_else(|| person.map(|p| format!("person {p}"))),
                today_micros: day.get(&id).copied().unwrap_or(0),
                week_micros: week.get(&id).copied().unwrap_or(0),
                month_micros: month.get(&id).copied().unwrap_or(0),
            }
        })
        .collect();
    out.sort_by(|a, b| {
        (
            a.person_id.is_none(),
            std::cmp::Reverse(a.month_micros),
            std::cmp::Reverse(a.week_micros),
        )
            .cmp(&(
                b.person_id.is_none(),
                std::cmp::Reverse(b.month_micros),
                std::cmp::Reverse(b.week_micros),
            ))
    });
    out
}

/// How many days the calendar month of `day` has.
pub fn days_in_month(day: i64) -> i64 {
    let start = month_start_day(day);
    month_start_day(start + 31) - start
}

/// The day of the month (1-based) on which `spent` so far this month,
/// carried on at its average daily pace, reaches `budget` — `None` when
/// nothing is spent yet, when it is already reached, or when the month ends
/// first. `today` is a UTC day number.
pub fn pace_day(today: i64, spent: i64, budget: i64) -> Option<i64> {
    let elapsed = today - month_start_day(today) + 1;
    if spent <= 0 || spent >= budget {
        return None;
    }
    // Days at `spent / elapsed` a day until `budget`, rounded up.
    let needed = (budget as i128 * elapsed as i128 + spent as i128 - 1) / spent as i128;
    (needed <= days_in_month(today) as i128).then_some(needed as i64)
}

/// Org `org`'s budgets in whole USD, `(daily, monthly)`; `0` is none.
pub fn budgets(s: &Store, org: i64) -> (u64, u64) {
    let read = |key: &str| {
        settings::get_string_for(s, key, Some(org))
            .parse::<u64>()
            .unwrap_or(0)
    };
    (
        read(settings::BUDGET_ORG_DAILY_USD),
        read(settings::BUDGET_ORG_MONTHLY_USD),
    )
}

/// The budgets `spend` has reached, with what was spent against each.
pub fn reached(spend: OrgSpend, (daily, monthly): (u64, u64)) -> Vec<(Period, i64, i64)> {
    let micros = |usd: u64| (usd as i64).saturating_mul(1_000_000);
    let mut out = Vec::new();
    if daily > 0 && spend.today_micros >= micros(daily) {
        out.push((Period::Daily, spend.today_micros, micros(daily)));
    }
    if monthly > 0 && spend.month_micros >= micros(monthly) {
        out.push((Period::Monthly, spend.month_micros, micros(monthly)));
    }
    out
}

/// Every org at or over a budget at `now`, by org then period.
pub fn alerts(s: &Store, now: i64) -> Vec<OrgBudgetAlert> {
    let spend = spend_by_org(s, now);
    let mut out = Vec::new();
    for o in s.list_orgs().unwrap_or_default() {
        let got = spend.get(&o.id).copied().unwrap_or_default();
        for (period, spent_micros, budget_micros) in reached(got, budgets(s, o.id)) {
            out.push(OrgBudgetAlert {
                org_id: o.id,
                org: o.name.clone(),
                period,
                spent_micros,
                budget_micros,
            });
        }
    }
    out
}

/// [`alerts`] for the orgs `person` administers. An org's admin reads its
/// spend and budget on the org page whether or not they see every session
/// (`orgs::org_details`), so they are warned when it is reached too: the
/// all-or-nothing rule of `fleet_health` left the admin who set a budget
/// with no warning at all (review w43-6).
pub fn alerts_for_admin(s: &Store, now: i64, person: i64) -> Vec<OrgBudgetAlert> {
    let mut out = alerts(s, now);
    out.retain(|a| {
        s.org_role(a.org_id, person)
            .is_ok_and(|r| r.as_deref() == Some(crate::store::ROLE_ADMIN))
    });
    out
}

/// Whether `view` sees every session row there is: the condition for an
/// org's spend (see the module doc). An unreadable store answers `false`.
pub fn sees_all_spend(s: &Store, view: &crate::service::view_scope::ViewScope) -> bool {
    s.list_all_sessions()
        .map(|rows| rows.iter().all(|r| view.sees_session_row(r).is_visible()))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{UsageDelta, UsageTotals};

    #[test]
    fn a_month_starts_on_its_first_day() {
        let d = crate::service::usage::day_number("2026-10-06").unwrap();
        assert_eq!(
            crate::service::usage::day_string(month_start_day(d)),
            "2026-10-01"
        );
        let first = crate::service::usage::day_number("2026-03-01").unwrap();
        assert_eq!(month_start_day(first), first);
    }

    #[test]
    fn spend_is_per_day_week_and_month_and_budgets_are_reached_at_or_over() {
        let s = Store::open_in_memory().unwrap();
        s.insert_host("a", Some("a")).unwrap();
        let org = s.add_org("Acme", None, false).unwrap().id;
        s.set_host_org("a", Some(org)).unwrap();
        let id = s
            .upsert_session("x", "a", None, None, 1, 1, "running", None)
            .unwrap();
        let today = crate::service::usage::day_number("2026-10-06").unwrap();
        let book = |day: i64, micros: i64| {
            s.apply_usage(
                id,
                "a",
                &UsageDelta {
                    reset: false,
                    totals: UsageTotals {
                        cost_micros: micros,
                        input_tokens: 1,
                        ..Default::default()
                    },
                    model: None,
                    offset: day + micros,
                    source: "s.jsonl".into(),
                    last_msg_id: None,
                    last_msg_usage: None,
                    now: day * SECS_PER_DAY + 10,
                    by_day: Vec::new(),
                    backfill_until: None,
                },
            )
            .unwrap();
        };
        book(today - 40, 9_000_000); // last month: in nothing
        book(today - 5, 2_000_000); // this month and this week
        book(today, 3_000_000);
        let got = spend_by_org(&s, today * SECS_PER_DAY + 100)[&org];
        assert_eq!(
            got,
            OrgSpend {
                today_micros: 3_000_000,
                week_micros: 5_000_000,
                month_micros: 5_000_000,
            }
        );
        assert_eq!(budgets(&s, org), (0, 0));
        assert!(
            alerts(&s, today * SECS_PER_DAY).is_empty(),
            "no budget, no alert"
        );
        settings::set(&s, settings::BUDGET_ORG_DAILY_USD, "3").unwrap();
        settings::set_for_org(
            &s,
            org,
            settings::BUDGET_ORG_MONTHLY_USD,
            Some("10"),
            settings::Actor::Person,
        )
        .unwrap();
        assert_eq!(budgets(&s, org), (3, 10));
        let a = alerts(&s, today * SECS_PER_DAY + 100);
        assert_eq!(a.len(), 1, "{a:?}");
        assert_eq!(
            (a[0].period, a[0].spent_micros, a[0].budget_micros),
            (Period::Daily, 3_000_000, 3_000_000)
        );
        assert_eq!(
            reached(got, (0, 5)),
            vec![(Period::Monthly, 5_000_000, 5_000_000)]
        );
    }

    /// Review w43-3: fleet's own `claude -p` runs for an org are its spend
    /// too: in the figures, the series, a budget's alert, and nobody's share.
    #[test]
    fn an_orgs_spend_counts_fleets_own_runs_for_it() {
        let s = Store::open_in_memory().unwrap();
        let org = s.add_org("Client", None, false).unwrap().id;
        let other = s.add_org("Other", None, false).unwrap().id;
        let today = crate::service::usage::day_number("2026-10-06").unwrap();
        let book = |org: Option<i64>, day: i64, micros: i64| {
            s.insert_aux_usage(&crate::store::NewAuxUsage {
                origin: "ticket_check",
                host_alias: "a".into(),
                model: "m".into(),
                org_id: org,
                cost_micros: micros,
                at: day * SECS_PER_DAY + 10,
                ..Default::default()
            })
            .unwrap();
        };
        book(Some(org), today - 40, 9_000_000);
        book(Some(org), today - 5, 2_000_000);
        book(Some(org), today, 3_000_000);
        book(None, today, 7_000_000); // no org: nobody's budget
        book(Some(other), today, 0); // a run that reported no cost
        let now = today * SECS_PER_DAY + 100;
        let all = spend_by_org(&s, now);
        assert_eq!(
            all[&org],
            OrgSpend {
                today_micros: 3_000_000,
                week_micros: 5_000_000,
                month_micros: 5_000_000,
            }
        );
        assert!(!all.contains_key(&other), "{all:?}");
        let days = series(&s, org, now);
        assert_eq!(days.last().unwrap().cost_micros, 3_000_000);
        assert_eq!(days[days.len() - 6].cost_micros, 2_000_000);
        let people = by_person(&s, org, now);
        assert_eq!(people.len(), 1, "{people:?}");
        assert_eq!(
            (people[0].person_id, people[0].month_micros),
            (None, 5_000_000)
        );
        settings::set(&s, settings::BUDGET_ORG_DAILY_USD, "3").unwrap();
        let a = alerts(&s, now);
        assert_eq!(a.len(), 1, "{a:?}");
        assert_eq!((a[0].org_id, a[0].spent_micros), (org, 3_000_000));
        // Review w43-6: the org's admin is warned; its member and another
        // org's admin are not.
        let ann = s.create_person("ann", None).unwrap().id;
        let bob = s.create_person("bob", None).unwrap().id;
        s.set_org_member(org, ann, crate::store::ROLE_ADMIN, None)
            .unwrap();
        s.set_org_member(org, bob, crate::store::ROLE_MEMBER, None)
            .unwrap();
        s.set_org_member(other, bob, crate::store::ROLE_ADMIN, None)
            .unwrap();
        assert_eq!(alerts_for_admin(&s, now, ann), a);
        assert!(alerts_for_admin(&s, now, bob).is_empty());
    }

    /// Redesign 11.8: each session's spend is booked to its owner as well;
    /// the rows add up to the org's figures, most this month first and
    /// nobody's (no owner) last.
    #[test]
    fn spend_by_person_adds_up_to_the_orgs_and_puts_nobody_last() {
        let s = Store::open_in_memory().unwrap();
        s.insert_host("a", Some("a")).unwrap();
        let org = s.add_org("Acme", None, false).unwrap().id;
        s.set_host_org("a", Some(org)).unwrap();
        let ada = s.create_person("ada", Some("Ada L")).unwrap().id;
        let bob = s.create_person("bob", None).unwrap().id;
        let session = |name: &str, owner: Option<i64>| {
            let id = s
                .upsert_session(name, "a", None, None, 1, 1, "running", None)
                .unwrap();
            s.conn_ref()
                .execute(
                    "UPDATE sessions SET owner_person_id = ?1 WHERE id = ?2",
                    rusqlite::params![owner, id],
                )
                .unwrap();
            id
        };
        let (a, b, routine) = (
            session("x", Some(ada)),
            session("y", Some(bob)),
            session("z", None),
        );
        let today = crate::service::usage::day_number("2026-10-20").unwrap();
        let book = |id: i64, day: i64, micros: i64| {
            s.apply_usage(
                id,
                "a",
                &UsageDelta {
                    reset: false,
                    totals: UsageTotals {
                        cost_micros: micros,
                        input_tokens: 1,
                        ..Default::default()
                    },
                    model: None,
                    offset: id * 1_000 + day + micros,
                    source: "s.jsonl".into(),
                    last_msg_id: None,
                    last_msg_usage: None,
                    now: day * SECS_PER_DAY + 10,
                    by_day: Vec::new(),
                    backfill_until: None,
                },
            )
            .unwrap();
        };
        book(a, today - 10, 4_000_000); // this month, not this week
        book(a, today, 1_000_000);
        book(b, today - 2, 2_000_000);
        book(routine, today, 9_000_000);
        let now = today * SECS_PER_DAY + 100;
        let rows = by_person(&s, org, now);
        let line = |r: &PersonSpend| {
            (
                r.name.clone(),
                r.today_micros,
                r.week_micros,
                r.month_micros,
            )
        };
        assert_eq!(
            rows.iter().map(line).collect::<Vec<_>>(),
            vec![
                (Some("Ada L".into()), 1_000_000, 1_000_000, 5_000_000),
                (Some("bob".into()), 0, 2_000_000, 2_000_000),
                (None, 9_000_000, 9_000_000, 9_000_000),
            ]
        );
        assert_eq!(rows[2].person_id, None);
        let total = spend_by_org(&s, now)[&org];
        let sum = |f: fn(&PersonSpend) -> i64| rows.iter().map(f).sum::<i64>();
        assert_eq!(
            (
                sum(|r| r.today_micros),
                sum(|r| r.week_micros),
                sum(|r| r.month_micros)
            ),
            (total.today_micros, total.week_micros, total.month_micros)
        );
        // Removing the org takes its person roll-up with it.
        s.remove_org(org).unwrap();
        assert!(by_person(&s, org, now).is_empty());
    }
}
