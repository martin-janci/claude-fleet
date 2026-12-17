//! Detector 3: a live session whose pane shows a stuck state
//! (`pane_intel::StuckKind`). It lists the playbooks' states as findings
//! and delegates the keystrokes to the playbook executor:
//!
//! | kind          | fix                         | safety                                   |
//! |---------------|-----------------------------|------------------------------------------|
//! | reconnect     | press Enter                 | NeedsApproval                            |
//! | trust_prompt  | choose the yes row          | NeedsApproval                            |
//! | auth_menu     | resume under another signed-in login on the host; none without one: a login on the host | Safe and automatic onto a login of the session's own account, else NeedsApproval |
//! | press_enter   | press Enter                 | Safe when `playbooks.press_enter` is on (the playbook runs it), else NeedsApproval |
//! | oom           | recreate                    | Safe when `playbooks.oom_recreate` is on (the playbook runs it), else NeedsApproval |
//!
//! The controller is never sent keys: its findings carry no fix.
//!
//! `trust_prompt` is not an Enter: Enter answers the dialog's focused row,
//! and since Claude Code 2.1.322 that row is `No, exit`, which ends the
//! session. Its fix reads the pane and chooses the yes row, or sends
//! nothing (`playbooks::accept_trust_on`). The plan stays `press_enter`
//! with `stuck_kind: trust_prompt`, so a finding stored by an older build
//! is applied the safe way too.
//!
//! `stuck.ai` is the one finding not read off `stuck_kind`: a session J2
//! (`decide::turn_outcome`, in assist) read as stuck at the end of a turn,
//! on a screen no pane rule knows. Without a model answer it only says so.
//! With `decide::stuck_triage`'s answer it offers that step: `recreate` →
//! restart on its conversation, ALWAYS NeedsApproval and never automatic;
//! `enter`, `wait` and `needs_person` are said in words. Control's own session and the controller get words only.
//!
//! `reconnect` is matched on a substring anywhere in the pane's tail (tool
//! output that says "Reconnecting to db…" matches too), so its Enter is never
//! pressed by itself: in a working session, or one at a permission prompt,
//! that Enter would submit queued input or approve the preselected choice.

use super::{ClientAction, Finding, FindingBody, Fix, FixPlan, Safety, ScanCx, Severity};
use crate::store::SessionRow;

fn name(r: &SessionRow) -> &str {
    r.friendly_name
        .as_deref()
        .filter(|n| !n.trim().is_empty())
        .unwrap_or(&r.tmux_name)
}

fn press(r: &SessionRow, kind: &str, safety: Safety, auto: bool, what: &str) -> Fix {
    Fix {
        summary: format!("Press Enter in {}", name(r)),
        changes: vec![format!(
            "Presses Enter once in the session's pane on {}: {what} Nothing is typed when \
             someone is attached to the session.",
            r.host_alias
        )],
        safety,
        reversible: false,
        auto,
        plan: FixPlan::PressEnter {
            session_id: r.id,
            host: r.host_alias.clone(),
            tmux_name: r.tmux_name.clone(),
            stuck_kind: kind.to_string(),
        },
    }
}

/// The `trust_prompt` fix: the keys that choose the dialog's yes row.
fn accept_trust(r: &SessionRow, kind: &str) -> Fix {
    Fix {
        summary: format!("Answer the trust dialog in {}", name(r)),
        changes: vec![format!(
            "Reads the session's pane on {}, moves the cursor to \"Yes, I trust this folder\" \
             when \"No, exit\" is the focused row, and presses Enter only once the pane shows \
             the cursor on the yes. It sends nothing when it does not recognise the dialog, or \
             when someone is attached to the session.",
            r.host_alias
        )],
        safety: Safety::NeedsApproval,
        reversible: false,
        auto: false,
        plan: FixPlan::PressEnter {
            session_id: r.id,
            host: r.host_alias.clone(),
            tmux_name: r.tmux_name.clone(),
            stuck_kind: kind.to_string(),
        },
    }
}

/// What [`other_login`] picked. The profile is `""` for the host's own login.
struct OtherLogin {
    profile: String,
    same_account: bool,
    /// An API-key login: billed per token (the fix says so, w05-7).
    api_key: bool,
    /// Percent used, when the account is at or past `accounts.pause_at`.
    over_line: Option<f64>,
}

/// The login a session stopped at the sign-in menu can be resumed under:
/// another login on its host that fleet does not know to be signed out, one
/// of the session's own account first (the same subscription, so nothing
/// about who pays changes), a setup token before a `/login` among equals.
/// Never a login on an account the session's project forbids or whose daily
/// limit is spent (`restart_session` refuses both, review w12-4); a login
/// under `accounts.pause_at` before one over it.
fn other_login(cx: &ScanCx, r: &SessionRow) -> Option<OtherLogin> {
    use crate::service::login_health::{is_setup_token, is_signed_out};
    let host = cx.hosts.iter().find(|h| h.alias == r.host_alias)?;
    let own = r.claude_profile.as_deref().filter(|p| !p.is_empty());
    let account = r.account_uuid.as_deref().or(match own {
        None => host.account_uuid.as_deref(),
        Some(p) => host
            .claude_profiles
            .iter()
            .flatten()
            .find(|x| x.name == p)
            .and_then(|x| x.account_uuid.as_deref()),
    });
    let barred = cx
        .barred_accounts
        .iter()
        .find(|(id, _)| *id == r.id)
        .map(|(_, a)| a.as_slice())
        .unwrap_or_default();
    crate::service::account_limits::host_logins(host, &[], cx.now)
        .into_iter()
        .filter(|l| l.profile.as_deref() != own)
        .filter(|l| !is_signed_out(host, l.profile.as_deref()))
        .filter(|l| !barred.contains(&l.account_uuid))
        .map(|l| {
            let same = account == Some(l.account_uuid.as_str());
            let token = is_setup_token(host, l.profile.as_deref());
            let api_key = crate::service::add_account::is_api_key_account(&l.account_uuid);
            let over_line = cx
                .over_line_accounts
                .iter()
                .find(|(a, _)| a == &l.account_uuid)
                .map(|(_, u)| *u);
            // Stable: the first of the best rank wins, in the host's order.
            (
                (over_line.is_some(), !same, !token),
                OtherLogin {
                    profile: l.profile.unwrap_or_default(),
                    same_account: same,
                    api_key,
                    over_line,
                },
            )
        })
        .min_by(|a, b| a.0.cmp(&b.0))
        .map(|(_, l)| l)
}

/// The `auth_menu` fix: resume the session under `profile`.
fn switch_login(r: &SessionRow, to: &OtherLogin) -> Fix {
    let (profile, same_account) = (to.profile.as_str(), to.same_account);
    let mut who_pays = if to.api_key {
        "It is an API key, not a subscription: from now on the session is billed per token \
         on that key."
            .to_string()
    } else if same_account {
        "It is the same account, so its usage is counted where it was.".to_string()
    } else {
        "It is another account, so the session's usage is counted there from now on.".to_string()
    };
    if let Some(used) = to.over_line {
        who_pays.push_str(&format!(
            " That account is at {used:.0}% of its limit, so the session may stop there soon."
        ));
    }
    let login = if profile.is_empty() {
        format!("{}'s own login", r.host_alias)
    } else {
        format!("the login {profile}")
    };
    Fix {
        summary: format!("Resume {} under {login}", name(r)),
        changes: vec![format!(
            "Restarts the session's Claude Code on {} under {login}, which is signed in, and              resumes the same conversation. {} The login it leaves stays signed out until              someone signs it in.",
            r.host_alias, who_pays
        )],
        // Onto a login past the line only when a person says so, whatever
        // the account.
        safety: if same_account && to.over_line.is_none() {
            Safety::Safe
        } else {
            Safety::NeedsApproval
        },
        reversible: true,
        auto: same_account && to.over_line.is_none(),
        plan: FixPlan::SwitchLogin {
            session_id: r.id,
            host: r.host_alias.clone(),
            tmux_name: r.tmux_name.clone(),
            profile: profile.to_string(),
        },
    }
}

const CONTROLLER: &str = " This is Control's own session, and fleet never types into it: open it \
                          and answer the prompt yourself.";

/// Control's own sign-in menu: `operator_account` switches Control's login
/// (it pre-trusts the profile and honours a pinned login); this fix would
/// do neither.
const OPERATOR_LOGIN: &str = " This is Control's own session, so fleet offers no login switch \
                              here: Control's own account switching moves it to a signed-in \
                              login (never away from a pinned one), or sign in on the host.";

/// `stuck.ai`: a session the decision model read as stuck that no pane
/// rule knows (see the module doc). `None` for any other session.
fn ai_finding(cx: &ScanCx, r: &SessionRow) -> Option<Finding> {
    if !super::apply::ai_stuck(r)
        || !cx
            .health
            .iter()
            .any(|h| h.alias == r.host_alias && h.reachable)
    {
        return None;
    }
    let is = |x: &Option<(String, String)>| {
        x.as_ref()
            .is_some_and(|(h, t)| h == &r.host_alias && t == &r.tmux_name)
    };
    let steered = is(&cx.operator) || is(&cx.controller);
    let n = name(r);
    let host = r.host_alias.as_str();
    let triage = cx
        .ai_triage
        .iter()
        .find(|t| t.session_id == r.id && t.turn_seq == r.turn_seq);
    let mut evidence = vec![format!(
        "the AI read of the end of {}'s last turn on {host} says it is stuck; no rule \
         of fleet's recognises that screen",
        r.tmux_name
    )];
    let pct = |c: Option<f64>| {
        c.map(|c| format!(" ({:.0}% sure)", c * 100.0))
            .unwrap_or_default()
    };
    let (advice, fix) = match triage {
        None => (
            " Open it and look at the screen: fleet has no fix of its own for it.".to_string(),
            None,
        ),
        Some(t) => {
            evidence.push(format!(
                "the AI's suggested step{}: {}",
                pct(t.confidence),
                t.answer
            ));
            match t.answer.as_str() {
                "enter" => (
                    " The AI suggests pressing Enter. Look at the screen before you do: \
                     text typed but not sent would go with it, and Enter answers whatever \
                     is highlighted. Fleet does not press it for you."
                        .to_string(),
                    None,
                ),
                "recreate" => (
                    " The AI reads Claude Code itself as crashed or wedged, and suggests \
                     restarting the session on its own conversation."
                        .to_string(),
                    Some(Fix {
                        summary: format!("Restart {n} on its conversation (AI suggestion)"),
                        changes: vec![
                            "Ends the session's pane and starts Claude Code again in the same \
                             place, resuming the same conversation."
                                .to_string(),
                            "Anything typed into the pane but not sent is lost.".to_string(),
                        ],
                        safety: Safety::NeedsApproval,
                        reversible: false,
                        auto: false,
                        plan: FixPlan::AiRecreate {
                            session_id: r.id,
                            turn_seq: r.turn_seq,
                            run_id: t.run_id,
                        },
                    }),
                ),
                "wait" => (
                    " The AI reads it as retrying or recovering by itself: give it a few \
                     minutes before stepping in."
                        .to_string(),
                    None,
                ),
                _ => (
                    " The AI reads it as waiting on a person: open it and answer.".to_string(),
                    None,
                ),
            }
        }
    };
    // Said for every answer, not only one with a fix: the advice tells a
    // person what to press, and here fleet never presses anything.
    let (advice, fix) = if steered {
        (format!("{advice}{CONTROLLER}"), None)
    } else {
        (advice, fix)
    };
    Some(Finding {
        kind: "stuck.ai".into(),
        subject: format!("session:{}", r.id),
        host_alias: Some(host.to_string()),
        severity: Severity::Degraded,
        body: FindingBody {
            title: format!("{n} looks stuck on a screen fleet does not know"),
            explanation: format!(
                "{n} ended its last turn on a screen the AI read as stuck (an error, a crash \
                 or a prompt it cannot leave by itself), and none of fleet's own rules \
                 recognises it.{advice}"
            ),
            evidence,
            fix,
            action: None,
        },
    })
}

pub fn scan(cx: &ScanCx) -> Vec<Finding> {
    let mut out = Vec::new();
    for r in &cx.sessions {
        if r.status != "running" || crate::store::has_no_pane(&r.kind) {
            continue;
        }
        let Some(kind) = r.stuck_kind.as_deref() else {
            out.extend(ai_finding(cx, r));
            continue;
        };
        // An unreachable host's pane text is stale: say nothing about it.
        if !cx
            .health
            .iter()
            .any(|h| h.alias == r.host_alias && h.reachable)
        {
            continue;
        }
        // The registered controller or Control's own operator session
        // (which can never be the controller): fleet steers neither.
        let is = |x: &Option<(String, String)>| {
            x.as_ref()
                .is_some_and(|(h, t)| h == &r.host_alias && t == &r.tmux_name)
        };
        let operator = is(&cx.operator);
        let controller = operator || is(&cx.controller);
        let n = name(r);
        let host = r.host_alias.as_str();
        let pb = &cx.playbooks;
        let (severity, title, explanation, fix, action): (
            Severity,
            String,
            String,
            Option<Fix>,
            _,
        ) = match kind {
            "reconnect" => (
                Severity::Degraded,
                format!("{n} lost its connection and is stuck reconnecting"),
                "The session's connection to Claude dropped and it is waiting to retry. \
                     Pressing Enter usually wakes it up; nothing it was doing is lost. Look at \
                     the pane first: if it shows a question or typed text instead, Enter \
                     answers or sends that, so this waits for you."
                    .to_string(),
                Some(press(
                    r,
                    kind,
                    Safety::NeedsApproval,
                    false,
                    "it nudges the reconnect.",
                )),
                None,
            ),
            "trust_prompt" => (
                Severity::Blocking,
                format!("{n} asks whether to trust its folder"),
                "Claude Code will not work in a folder until someone says it trusts the files \
                     there, so the session waits. The fix chooses \"Yes, I trust this folder\" \
                     for you; Enter alone would not do, since the dialog's focused row is \
                     \"No, exit\", which ends the session. Trusting lets Claude Code read and \
                     run what is in that folder, so it waits for you."
                    .to_string(),
                Some(accept_trust(r, kind)),
                None,
            ),
            "auth_menu" => {
                // Control's own sign-out is `operator_account`'s: it moves
                // or re-logs Control and tells it. No switch from here.
                let operator = cx
                    .operator
                    .as_ref()
                    .is_some_and(|(h, t)| h == &r.host_alias && t == &r.tmux_name);
                let other = other_login(cx, r).filter(|_| !operator);
                (
                    Severity::Blocking,
                    format!("{n} needs you to sign in"),
                    match &other {
                        Some(_) => format!(
                            "Claude Code on {host} lost its sign-in and is asking which \
                             account to use. Fleet cannot sign in for you, but another login \
                             on {host} is signed in: the session can carry on under it. Log in \
                             on {host} to keep it on the login it had."
                        ),
                        None => format!(
                            "Claude Code on {host} lost its sign-in and is asking which \
                             account to use. Fleet cannot sign in for you: log in on {host}, \
                             then the session carries on."
                        ),
                    },
                    other.map(|to| switch_login(r, &to)),
                    Some(ClientAction::Login {
                        host: host.to_string(),
                    }),
                )
            }
            "press_enter" => (
                Severity::Degraded,
                format!("{n} is waiting for Enter"),
                if pb.press_enter {
                    "The session shows a \"Press Enter to continue\" prompt. The Press Enter \
                         playbook is on, so fleet presses it by itself; you can also do it now."
                        .to_string()
                } else {
                    "The session shows a \"Press Enter to continue\" prompt and does nothing \
                         until someone presses it. The Press Enter playbook is off, so this \
                         waits for you (turn it on in Settings › Automation to let fleet do it)."
                        .to_string()
                },
                Some(press(
                    r,
                    kind,
                    if pb.press_enter {
                        Safety::Safe
                    } else {
                        Safety::NeedsApproval
                    },
                    false,
                    "it answers the \"Press Enter to continue\" prompt.",
                )),
                None,
            ),
            "oom" => (
                Severity::Blocking,
                format!("{n} ran out of memory"),
                if pb.oom_recreate {
                    "Claude Code in this session crashed for lack of memory. The \
                         out-of-memory playbook is on, so fleet restarts it by itself (within its \
                         limits); you can also do it now."
                        .to_string()
                } else {
                    "Claude Code in this session crashed for lack of memory, so the session \
                         does nothing. Recreating it starts Claude Code again and resumes the same \
                         conversation. The out-of-memory playbook is off, so this waits for you."
                        .to_string()
                },
                Some(Fix {
                    summary: format!("Recreate {n}"),
                    changes: vec![format!(
                        "Starts the session's Claude Code again on {host}, resuming the same \
                             conversation. Whatever was running in the pane is closed."
                    )],
                    safety: if pb.oom_recreate {
                        Safety::Safe
                    } else {
                        Safety::NeedsApproval
                    },
                    reversible: false,
                    auto: false,
                    plan: FixPlan::Recreate { session_id: r.id },
                }),
                None,
            ),
            _ => continue,
        };
        let (explanation, fix) = if operator && kind == "auth_menu" {
            (format!("{explanation}{OPERATOR_LOGIN}"), None)
        } else if controller && fix.is_some() {
            (format!("{explanation}{CONTROLLER}"), None)
        } else {
            (explanation, fix)
        };
        out.push(Finding {
            kind: format!("stuck.{kind}"),
            subject: format!("session:{}", r.id),
            host_alias: Some(host.to_string()),
            severity,
            body: FindingBody {
                title,
                explanation,
                evidence: vec![format!(
                    "the pane of {} on {host} shows `{kind}`",
                    r.tmux_name
                )],
                fix,
                action,
            },
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::health::HostHealthRow;
    use crate::service::playbooks::PlaybookConfig;
    use crate::store::Store;

    fn session(kind: &str) -> SessionRow {
        let s = Store::open_in_memory().unwrap();
        s.insert_host("h1", Some("h1")).unwrap();
        s.upsert_session("work-1", "h1", None, None, 0, 0, "running", None)
            .unwrap();
        let mut r = s.list_all_sessions().unwrap().remove(0);
        r.stuck_kind = Some(kind.into());
        r.stuck_since = Some(50);
        r
    }

    fn cx(kind: &str) -> ScanCx {
        ScanCx {
            now: 100,
            health: vec![HostHealthRow {
                alias: "h1".into(),
                reachable: true,
                ..Default::default()
            }],
            sessions: vec![session(kind)],
            ..Default::default()
        }
    }

    fn only(cx: &ScanCx) -> Finding {
        let mut f = scan(cx);
        assert_eq!(f.len(), 1, "{f:?}");
        f.remove(0)
    }

    fn press(r: &SessionRow, kind: &str) -> FixPlan {
        FixPlan::PressEnter {
            session_id: r.id,
            host: "h1".into(),
            tmux_name: "work-1".into(),
            stuck_kind: kind.into(),
        }
    }

    /// A session J2 read as stuck that no rule knows, idle on turn 7.
    fn ai_cx(answer: Option<&str>) -> ScanCx {
        let mut c = cx("reconnect");
        let r = &mut c.sessions[0];
        r.stuck_kind = None;
        r.turn_outcome = Some("stuck".into());
        r.claude_status = Some("idle".into());
        r.turn_seq = 7;
        let id = r.id;
        c.ai_triage = answer
            .into_iter()
            .map(|a| crate::service::decide::stuck_triage::Triage {
                session_id: id,
                turn_seq: 7,
                answer: a.into(),
                confidence: Some(0.8),
                run_id: 42,
            })
            .collect();
        c
    }

    /// r07-1: autofix speaks about a screen only the AI read as stuck, and
    /// only offers what the AI suggested, always for a person to press.
    #[test]
    fn an_ai_read_stuck_screen_is_a_finding_and_its_fix_waits_for_a_person() {
        let f = only(&ai_cx(None));
        assert_eq!(f.kind, "stuck.ai");
        assert!(f.body.fix.is_none(), "no suggestion, no fix");
        let id = ai_cx(None).sessions[0].id;
        let f = only(&ai_cx(Some("recreate")));
        let fix = f.body.fix.expect("recreate");
        assert_eq!(
            fix.plan,
            FixPlan::AiRecreate {
                session_id: id,
                turn_seq: 7,
                run_id: 42,
            }
        );
        assert_eq!(fix.safety, Safety::NeedsApproval);
        assert!(!fix.auto);
        assert!(f.body.evidence.iter().any(|e| e.contains("80% sure")));
        // r13-1: Enter stays words: the screen read hides an unsent draft.
        for answer in ["enter", "wait", "needs_person"] {
            let f = only(&ai_cx(Some(answer)));
            assert!(f.body.fix.is_none(), "{answer}");
        }
        assert!(only(&ai_cx(Some("enter")))
            .body
            .explanation
            .contains("not sent"));
        // An answer about another turn is not this screen's.
        let mut c = ai_cx(Some("recreate"));
        c.ai_triage[0].turn_seq = 6;
        assert!(only(&c).body.fix.is_none());
    }

    #[test]
    fn the_ai_finding_never_steers_control_and_needs_the_reading() {
        let mut c = ai_cx(Some("enter"));
        c.operator = Some(("h1".into(), "work-1".into()));
        let f = only(&c);
        assert!(f.body.fix.is_none());
        assert!(f.body.explanation.contains("Control"));
        // A rule that knows the screen wins: that is its own finding.
        let mut c = ai_cx(Some("enter"));
        c.sessions[0].stuck_kind = Some("reconnect".into());
        assert_eq!(only(&c).kind, "stuck.reconnect");
        // A working session, or a host nobody can read: nothing.
        let mut c = ai_cx(Some("enter"));
        c.sessions[0].claude_status = Some("working".into());
        assert!(scan(&c).is_empty());
        let mut c = ai_cx(Some("enter"));
        c.health[0].reachable = false;
        assert!(scan(&c).is_empty());
    }

    #[test]
    fn a_session_that_is_not_stuck_is_healthy() {
        let mut c = cx("reconnect");
        c.sessions[0].stuck_kind = None;
        assert!(scan(&c).is_empty());
    }

    #[test]
    fn reconnect_waits_for_approval() {
        let c = cx("reconnect");
        let f = only(&c);
        assert_eq!(f.kind, "stuck.reconnect");
        assert_eq!(f.subject, format!("session:{}", c.sessions[0].id));
        assert_eq!(f.host_alias.as_deref(), Some("h1"));
        let fix = f.body.fix.unwrap();
        assert_eq!(
            (fix.safety, fix.auto),
            (Safety::NeedsApproval, false),
            "a substring match is never enough to press Enter unattended"
        );
        assert_eq!(fix.plan, press(&c.sessions[0], "reconnect"));
    }

    #[test]
    fn a_trust_prompt_waits_for_approval() {
        let c = cx("trust_prompt");
        let f = only(&c);
        assert_eq!(f.kind, "stuck.trust_prompt");
        let fix = f.body.fix.unwrap();
        assert_eq!((fix.safety, fix.auto), (Safety::NeedsApproval, false));
        assert_eq!(fix.plan, press(&c.sessions[0], "trust_prompt"));
        // 2026-11-17: the text promised a preselected "Yes, proceed" that
        // Claude Code 2.1.326 no longer has (its focused row is `No, exit`,
        // so the Enter it described ended the session). It says what the
        // fix really does: choose the yes row, or send nothing.
        let said = format!(
            "{}\n{}\n{}",
            f.body.explanation,
            fix.summary,
            fix.changes.join("\n")
        );
        assert!(!said.contains("preselected"), "{said}");
        assert!(!fix.summary.contains("Press Enter"), "{}", fix.summary);
        assert!(said.contains("Yes, I trust this folder"), "{said}");
        assert!(said.contains("No, exit"), "{said}");
        assert!(
            said.contains("sends nothing"),
            "says what happens with a dialog it cannot read: {said}"
        );
        assert!(said.contains("attached"), "{said}");
    }

    #[test]
    fn an_auth_menu_explains_and_offers_a_login() {
        let f = only(&cx("auth_menu"));
        assert_eq!(f.kind, "stuck.auth_menu");
        assert!(f.body.fix.is_none());
        assert_eq!(
            f.body.action,
            Some(ClientAction::Login { host: "h1".into() })
        );
    }

    /// `cx("auth_menu")` with a host row: its own login on account `a`, and
    /// the given profiles as `(name, account, setup token)`.
    fn auth_cx(profiles: &[(&str, &str, bool)]) -> ScanCx {
        use crate::store::HostProfileRow;
        let mut c = cx("auth_menu");
        let s = Store::open_in_memory().unwrap();
        s.insert_host("h1", Some("h1")).unwrap();
        let mut h = s.list_hosts().unwrap().remove(0);
        h.account_uuid = Some("a".into());
        h.claude_profiles = Some(
            profiles
                .iter()
                .map(|(name, account, token)| HostProfileRow {
                    name: (*name).into(),
                    account_uuid: Some((*account).into()),
                    email: None,
                    credential: token.then(|| "setup_token".to_string()),
                })
                .collect(),
        );
        c.hosts = vec![h];
        c
    }

    fn switch_to(c: &ScanCx) -> Option<(String, Safety, bool)> {
        only(c).body.fix.map(|f| match f.plan {
            FixPlan::SwitchLogin {
                session_id,
                host,
                tmux_name,
                profile,
            } => {
                assert_eq!(session_id, c.sessions[0].id);
                assert_eq!((host.as_str(), tmux_name.as_str()), ("h1", "work-1"));
                (profile, f.safety, f.auto)
            }
            other => panic!("{other:?}"),
        })
    }

    #[test]
    fn an_auth_menu_moves_onto_another_login_of_its_own_account_by_itself() {
        // 2026-12-09, apollo: the host's own login was signed out and two
        // sessions on it sat at "Select login method" for a day, while a
        // setup-token profile of the same account was signed in beside it.
        let c = auth_cx(&[
            ("other", "b", true),
            ("mine", "a", false),
            ("tok", "a", true),
        ]);
        assert_eq!(
            switch_to(&c),
            Some(("tok".into(), Safety::Safe, true)),
            "its own account first, a setup token before a /login"
        );
        // The login a person can still do stays offered beside the fix.
        assert_eq!(
            only(&c).body.action,
            Some(ClientAction::Login { host: "h1".into() })
        );
    }

    #[test]
    fn an_auth_menu_moves_onto_another_account_only_when_someone_says_so() {
        let c = auth_cx(&[("other", "b", true)]);
        assert_eq!(
            switch_to(&c),
            Some(("other".into(), Safety::NeedsApproval, false)),
            "another account pays from then on: a person decides"
        );
    }

    #[test]
    fn an_auth_menu_never_moves_onto_a_signed_out_login_or_its_own() {
        use crate::store::SignedOutLogin;
        let mut c = auth_cx(&[("mine", "a", false), ("tok", "a", true)]);
        c.hosts[0].signed_out_logins = vec![SignedOutLogin {
            profile: Some("tok".into()),
            since: 1,
            checked_at: 1,
        }];
        assert_eq!(switch_to(&c).map(|s| s.0).as_deref(), Some("mine"));
        // A session on a profile leaves that profile: the host's own login
        // (`""`) is as good as any other.
        c.sessions[0].claude_profile = Some("mine".into());
        assert_eq!(switch_to(&c).map(|s| s.0).as_deref(), Some(""));
        c.hosts[0].signed_out_logins.push(SignedOutLogin {
            profile: None,
            since: 1,
            checked_at: 1,
        });
        assert_eq!(switch_to(&c), None, "nowhere signed in to go");
    }

    /// Review w12-4: a login `restart_session` would refuse is never the
    /// pick, a login past the line comes after one under it and waits for
    /// a person, and Control's own session is `operator_account`'s.
    #[test]
    fn an_auth_menu_skips_barred_logins_and_ranks_a_spent_one_last() {
        let mut c = auth_cx(&[("client", "b", false), ("spare", "c", false)]);
        let sid = c.sessions[0].id;
        c.barred_accounts = vec![(sid, vec!["b".into()])];
        assert_eq!(switch_to(&c).map(|s| s.0).as_deref(), Some("spare"));
        c.barred_accounts = vec![(sid, vec!["b".into(), "c".into()])];
        assert_eq!(switch_to(&c), None);

        let mut c = auth_cx(&[("tok", "a", true), ("spare", "c", false)]);
        c.over_line_accounts = vec![("a".into(), 97.0)];
        assert_eq!(
            switch_to(&c),
            Some(("spare".into(), Safety::NeedsApproval, false)),
            "under the line first"
        );
        let c2 = {
            let mut c = auth_cx(&[("tok", "a", true)]);
            c.over_line_accounts = vec![("a".into(), 97.0)];
            c
        };
        assert_eq!(
            switch_to(&c2),
            Some(("tok".into(), Safety::NeedsApproval, false)),
            "its own account past the line: a person decides"
        );
        let fix = only(&c2).body.fix.unwrap();
        assert!(fix.changes[0].contains("97%"), "{:?}", fix.changes);

        let mut c = auth_cx(&[("tok", "a", true)]);
        c.operator = Some(("h1".into(), c.sessions[0].tmux_name.clone()));
        assert!(only(&c).body.fix.is_none(), "Control's own session");
    }

    /// Review w05-7: an API-key login is not "another account": it bills
    /// per token, and the fix says so.
    #[test]
    fn a_switch_onto_an_api_key_says_it_is_billed_per_token() {
        let key = format!("{}k1", crate::service::add_account::API_KEY_ACCOUNT_PREFIX);
        let c = auth_cx(&[("api", key.as_str(), false)]);
        let fix = only(&c).body.fix.unwrap();
        assert!(
            fix.changes[0].contains("billed per token"),
            "{:?}",
            fix.changes
        );
    }

    #[test]
    fn the_controller_at_an_auth_menu_is_never_switched() {
        let mut c = auth_cx(&[("tok", "a", true)]);
        c.controller = Some(("h1".into(), "work-1".into()));
        assert!(only(&c).body.fix.is_none());
    }

    #[test]
    fn press_enter_follows_its_playbook_toggle() {
        let mut c = cx("press_enter");
        let fix = only(&c).body.fix.unwrap();
        assert_eq!((fix.safety, fix.auto), (Safety::NeedsApproval, false));
        c.playbooks = PlaybookConfig {
            press_enter: true,
            ..Default::default()
        };
        let fix = only(&c).body.fix.unwrap();
        assert_eq!(
            (fix.safety, fix.auto),
            (Safety::Safe, false),
            "the playbook runs it, not autofix"
        );
        assert_eq!(fix.plan, press(&c.sessions[0], "press_enter"));
    }

    #[test]
    fn oom_follows_its_playbook_toggle_and_recreates() {
        let mut c = cx("oom");
        let fix = only(&c).body.fix.unwrap();
        assert_eq!(fix.safety, Safety::NeedsApproval);
        assert_eq!(
            fix.plan,
            FixPlan::Recreate {
                session_id: c.sessions[0].id
            }
        );
        c.playbooks.oom_recreate = true;
        let fix = only(&c).body.fix.unwrap();
        assert_eq!((fix.safety, fix.auto), (Safety::Safe, false));
    }

    #[test]
    fn the_controller_is_explained_but_never_sent_keys() {
        for kind in ["reconnect", "trust_prompt", "press_enter", "oom"] {
            let mut c = cx(kind);
            c.controller = Some(("h1".into(), "work-1".into()));
            let f = only(&c);
            assert!(f.body.fix.is_none(), "{kind}");
            assert!(f.body.explanation.contains("Control"), "{kind}");
        }
    }

    /// r05-3: Control's own operator session can never be the registered
    /// controller, so the detector knows it by itself: explained, no fix.
    #[test]
    fn the_operator_session_is_explained_but_never_sent_keys() {
        for kind in ["reconnect", "trust_prompt", "press_enter", "oom"] {
            let mut c = cx(kind);
            c.operator = Some(("h1".into(), "work-1".into()));
            c.playbooks = PlaybookConfig {
                press_enter: true,
                oom_recreate: true,
                ..Default::default()
            };
            let f = only(&c);
            assert!(f.body.fix.is_none(), "{kind}");
            assert!(f.body.explanation.contains("Control"), "{kind}");
            // Another session on the host is still offered its fix.
            c.operator = Some(("h1".into(), "ux-agent".into()));
            assert!(only(&c).body.fix.is_some(), "{kind}");
        }
    }

    /// r05-7: Control at the sign-in menu gets no login switch from autofix
    /// (`operator_account` owns that: it pre-trusts and honours the pin),
    /// though another login of its account is signed in. The sign-in action
    /// and the explanation stay.
    #[test]
    fn the_operator_at_an_auth_menu_is_offered_no_login_switch() {
        let mut c = auth_cx(&[("tok", "a", false)]);
        assert!(switch_to(&c).is_some(), "an ordinary session is offered it");
        c.operator = Some(("h1".into(), "work-1".into()));
        let f = only(&c);
        assert!(f.body.fix.is_none());
        assert!(f.body.action.is_some(), "signing in is still offered");
        assert!(
            f.body
                .explanation
                .contains("Control's own account switching"),
            "{}",
            f.body.explanation
        );
    }

    #[test]
    fn stopped_paneless_or_unreachable_sessions_are_not_judged() {
        let mut c = cx("reconnect");
        c.sessions[0].status = "stopped".into();
        assert!(scan(&c).is_empty(), "not running");
        let mut c = cx("reconnect");
        c.sessions[0].kind = "bg".into();
        assert!(scan(&c).is_empty(), "no pane");
        let mut c = cx("reconnect");
        c.health[0].reachable = false;
        assert!(
            scan(&c).is_empty(),
            "host unreachable: the pane text is stale"
        );
    }

    #[test]
    fn an_unknown_stuck_kind_is_ignored() {
        assert!(scan(&cx("something_new")).is_empty());
    }
}
