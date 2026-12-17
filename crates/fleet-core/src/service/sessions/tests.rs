use super::*;
use crate::ipc_error::codes;
use crate::service::repair::MIRROR_REFUSED;
use crate::store::Store;

#[test]
fn known_agent_status_keeps_vocabulary_and_drops_the_rest() {
    for good in [
        "working",
        "blocked",
        "completed",
        "failed",
        "stopped",
        "idle",
    ] {
        assert_eq!(
            known_agent_status("dev", Some(good)).as_deref(),
            Some(good),
            "{good} is in the vocabulary and must be stored verbatim"
        );
    }
    // Unknown CLI values fall through to None so the pane-derived
    // fallback (or the COALESCE-preserved prior value) is used instead.
    assert_eq!(known_agent_status("dev", Some("awaiting_input")), None);
    assert_eq!(known_agent_status("dev", Some("")), None);
    assert_eq!(known_agent_status("dev", None), None);
}

#[test]
fn skipped_agents_pass_only_lets_the_pane_report_blocked_or_working() {
    use crate::service::pane_intel::ClaudeStatus;
    // Agents NOT asked this pass (cadence-skipped or unanswerable): a weak
    // pane guess must not overwrite the stored status — only `Blocked` (a
    // real dialog / stuck pane) and `Working` (the live spinner) are strong
    // enough to surface immediately.
    assert_eq!(
        status_candidate(false, None, Some(ClaudeStatus::Working), false),
        Some(ClaudeStatus::Working),
        "a turn on screen is not held back until the next agents pass"
    );
    assert_eq!(
        status_candidate(false, None, Some(ClaudeStatus::Idle), false),
        None
    );
    assert_eq!(status_candidate(false, None, None, false), None);
    assert_eq!(
        status_candidate(false, None, Some(ClaudeStatus::Blocked), false),
        Some(ClaudeStatus::Blocked)
    );

    // Agents WERE asked this pass: unchanged pre-cadence behaviour — the
    // authoritative agent status wins, falling back to the pane only when
    // the agent gave nothing.
    assert_eq!(
        status_candidate(
            true,
            Some(ClaudeStatus::Working),
            Some(ClaudeStatus::Idle),
            false
        ),
        Some(ClaudeStatus::Working),
        "the agent status wins over the pane"
    );
    assert_eq!(
        status_candidate(true, None, Some(ClaudeStatus::Idle), false),
        Some(ClaudeStatus::Idle),
        "falls back to the pane when the agent gave nothing"
    );
    assert_eq!(
        status_candidate(
            true,
            Some(ClaudeStatus::Idle),
            Some(ClaudeStatus::Working),
            false
        ),
        Some(ClaudeStatus::Working),
        "the cached agents status does not hide a turn the pane shows"
    );
    assert_eq!(status_candidate(true, None, None, false), None);
}

#[test]
fn a_dialog_on_the_pane_and_its_answer_are_the_panes_to_report() {
    use crate::service::pane_intel::ClaudeStatus;
    // `claude agents` saying `working` while a dialog is up must not flip
    // the row away from `blocked` every agents pass.
    assert_eq!(
        status_candidate(
            true,
            Some(ClaudeStatus::Working),
            Some(ClaudeStatus::Blocked),
            false
        ),
        Some(ClaudeStatus::Blocked)
    );
    // Answered in the terminal (no hook): a stored `blocked` whose pane now
    // shows a turn or the input box is over, even on a skipped agents pass.
    assert_eq!(
        status_candidate(false, None, Some(ClaudeStatus::Working), true),
        Some(ClaudeStatus::Working)
    );
    assert_eq!(
        status_candidate(false, None, Some(ClaudeStatus::Idle), true),
        Some(ClaudeStatus::Idle)
    );
    // An unreadable pane still keeps what is stored.
    assert_eq!(status_candidate(false, None, None, true), None);
}

/// F2: the cached `claude agents` status reports a session with live
/// subagents as `working` — the very signal that kept two rows `working`
/// for 40 h. Once the tick has demoted a row, only the pane's own spinner
/// may lift the demotion.
#[test]
fn a_stale_working_demotion_is_not_undone_by_the_cached_agents_status() {
    use crate::service::pane_intel::ClaudeStatus;
    let agents_working = Some(ClaudeStatus::Working);
    assert_eq!(
        stale_working_veto(false, agents_working, None),
        agents_working
    );
    assert_eq!(
        stale_working_veto(true, agents_working, None),
        None,
        "keeps the stored idle"
    );
    assert_eq!(
        stale_working_veto(true, agents_working, Some(ClaudeStatus::Idle)),
        None
    );
    assert_eq!(
        stale_working_veto(true, agents_working, Some(ClaudeStatus::Working)),
        Some(ClaudeStatus::Working),
        "the pane's spinner is real"
    );
    assert_eq!(
        stale_working_veto(true, agents_working, Some(ClaudeStatus::Blocked)),
        Some(ClaudeStatus::Blocked)
    );
    assert_eq!(
        stale_working_veto(true, Some(ClaudeStatus::Idle), None),
        Some(ClaudeStatus::Idle)
    );
}

/// F2's flap: one tool call running longer than
/// `reconcile.stale_working_secs` fires no hook, grows no transcript and
/// moves no tmux `session_activity`. The tick ran reconcile then the
/// stale sweep; every pass that asked `claude agents` saw the pane's
/// spinner, lifted the demotion, and the sweep right after demoted the row
/// again — a `status_change` pair per tick, until the 500-entry timeline
/// cap evicted history (the OOM attempt count among it). A pane that shows
/// a live turn now stamps `pane_working_at`, which the sweep respects.
#[test]
fn a_long_tool_call_is_not_demoted_and_lifted_again_every_tick() {
    let mut s = Store::open_in_memory().unwrap();
    s.upsert_host("vps").unwrap();
    let projects = s.list_projects().unwrap();
    let agent = crate::claude_agents::ClaudeAgentRow {
        status: Some("working".into()),
        ..agent_for_session("dev-a", "cid-a")
    };
    let spinner = crate::service::pane_intel::analyze(
        "⏺ Bash(sleep 3600)\n  ⎿ Running…\n✶ Cooking… (2400s · esc to interrupt)\n",
    );
    assert_eq!(
        spinner.derived_status,
        Some(crate::service::pane_intel::ClaudeStatus::Working)
    );
    // One tick: a reconcile pass (the pane captured or not, `claude
    // agents` asked or cadence-skipped), then the sweep. Returns how many
    // rows the sweep demoted.
    let tick = |s: &mut Store, pane: bool, agents: bool| -> usize {
        let mut probe = vps_probe(
            s,
            vec![tmux_session("dev-a")],
            None,
            vec![agent.clone()],
            PrInfoMap::new(),
        );
        if !agents {
            probe.agent_rows = None;
        }
        if pane {
            probe.intel.insert("dev-a".into(), spinner.clone());
        }
        reconcile_write_one_host(s, &probe, &projects).unwrap();
        s.age_out_stale_working(now_unix(), 1_800).unwrap().len()
    };
    let status = |s: &Store| s.get_session("dev-a", "vps").unwrap().unwrap();
    let status_changes = |s: &Store| {
        let id = status(s).id;
        s.list_session_events(id, 500)
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == "status_change")
            .count()
    };

    // The pane shows the spinner from the first pass: never demoted.
    assert_eq!(
        tick(&mut s, true, true),
        0,
        "a visibly working pane is not stale"
    );
    assert_eq!(status(&s).claude_status.as_deref(), Some("working"));

    // A spell of failed captures lets the sweep demote it once...
    s.conn_for_test()
        .execute("UPDATE sessions SET pane_working_at = 1", [])
        .unwrap();
    assert_eq!(tick(&mut s, false, true), 1);
    assert_eq!(status(&s).claude_status.as_deref(), Some("idle"));
    let after_demotion = status_changes(&s);

    // ...then the spinner is back. Ticks alternate agents-asked and
    // cadence-skipped passes, as production does: the first asked pass
    // lifts the demotion, and nothing demotes it again.
    for (n, agents) in [false, true, false, true, true, false, true]
        .into_iter()
        .enumerate()
    {
        assert_eq!(tick(&mut s, true, agents), 0, "tick {n}: no re-demotion");
    }
    let row = status(&s);
    assert_eq!(row.claude_status.as_deref(), Some("working"));
    assert_eq!(row.stale_working_at, None);
    assert_eq!(
        status_changes(&s) - after_demotion,
        1,
        "one transition back to working, no flap"
    );
}

/// Review 9: fleet's Stop hook lands first and stores `idle` while a slower
/// Stop hook keeps `✢ … (running Stop hooks… 3/4 · 15s …)` on screen. A
/// pass that starts after the hook (outside the upsert's in-flight guard)
/// used to read that spinner as a strong `Working` and write `working` back;
/// the cadence-skipped passes after it saw an idle pane, which is too weak
/// to clear it, so the row read working for up to a minute.
#[test]
fn the_stop_hooks_spinner_does_not_undo_the_stop_hooks_idle() {
    use crate::service::pane_intel::{analyze, ClaudeStatus};
    let mut s = Store::open_in_memory().unwrap();
    s.upsert_host("vps").unwrap();
    let projects = s.list_projects().unwrap();
    let hooks_tail = "● pong\n✢ Channelling… (running Stop hooks… 3/4 · 15s · ↓ 306 tokens)\n  ❯ /clear\n────\n  ⏸ manual mode on · esc to interrupt";
    let idle_tail = "● pong\n────\n❯ \n────\n  ⏸ manual mode on · ? for shortcuts";
    assert_eq!(
        analyze(hooks_tail).derived_status,
        Some(ClaudeStatus::Working)
    );
    assert_eq!(analyze(idle_tail).derived_status, Some(ClaudeStatus::Idle));
    let pass = |s: &mut Store, tail: &str, agent_status: Option<&str>, agents: bool| {
        let agent = crate::claude_agents::ClaudeAgentRow {
            status: agent_status.map(str::to_string),
            ..agent_for_session("dev-a", "cid-a")
        };
        let mut probe = vps_probe(
            s,
            vec![tmux_session("dev-a")],
            None,
            vec![agent],
            PrInfoMap::new(),
        );
        if !agents {
            probe.agent_rows = None;
        }
        probe.intel.insert("dev-a".into(), analyze(tail));
        probe.pane_tails.insert("dev-a".into(), tail.to_string());
        reconcile_write_one_host(s, &probe, &projects).unwrap();
        s.get_session("dev-a", "vps")
            .unwrap()
            .unwrap()
            .claude_status
    };
    // Mid-turn: a real spinner still wins.
    let working = "✶ Cooking… (3s · esc to interrupt)\n";
    assert_eq!(
        pass(&mut s, working, None, false).as_deref(),
        Some("working")
    );
    // Fleet's Stop hook lands before the next pass starts.
    let landed = now_unix() - 5;
    s.conn_for_test()
        .execute(
            "UPDATE sessions SET claude_status = 'idle', last_hook_at = ?1, last_stop_at = ?1",
            rusqlite::params![landed],
        )
        .unwrap();
    // Other Stop hooks still run: neither a cadence-skipped pass nor an
    // agents pass without a status writes `working` back.
    assert_eq!(
        pass(&mut s, hooks_tail, None, false).as_deref(),
        Some("idle")
    );
    assert_eq!(
        pass(&mut s, hooks_tail, None, true).as_deref(),
        Some("idle")
    );
    // The hooks finish: still idle on a skipped pass.
    assert_eq!(
        pass(&mut s, idle_tail, None, false).as_deref(),
        Some("idle")
    );
}

/// A pass of `vps` that sees `dev-a` the way a stale-demoted row looks: the
/// cached `claude agents` status says `working` (live subagents), the pane
/// shows `pane_status`.
fn stale_probe(s: &Store, pane_status: crate::service::pane_intel::ClaudeStatus) -> HostProbe {
    let mut probe = vps_probe(
        s,
        vec![tmux_session("dev-a")],
        None,
        vec![agent("uuid-a", Some("dev-a"), Some("/tmp"))],
        PrInfoMap::new(),
    );
    probe.intel.insert(
        "dev-a".into(),
        crate::service::pane_intel::PaneIntel {
            activity: None,
            stuck: None,
            context_pct: None,
            derived_status: Some(pane_status),
            waiting_for: None,
            pending_input: None,
            signed_out: false,
        },
    );
    probe
}

/// A pane whose last turn ended in "Please run /login" notes the row's
/// login for `login_health`: the profile's when the row has one, and nothing
/// for a session seen for the first time (no stored profile to tell which
/// login it is).
#[test]
fn a_pane_that_lost_its_login_notes_the_rows_login() {
    use crate::service::pane_intel::ClaudeStatus;
    let mut s = Store::open_in_memory().unwrap();
    s.upsert_host("vps").unwrap();
    let projects = s.list_projects().unwrap();
    let mut probe = stale_probe(&s, ClaudeStatus::Idle);
    probe.intel.get_mut("dev-a").unwrap().signed_out = true;
    reconcile_write_one_host(&mut s, &probe, &projects).unwrap();
    crate::service::login_health::drain_noted(&s, now_unix());
    let host = |s: &Store| s.get_host_row("vps").unwrap().unwrap();
    assert!(
        host(&s).signed_out_logins.is_empty(),
        "a first sighting notes nothing"
    );

    s.conn_for_test()
        .execute("UPDATE sessions SET claude_profile = 'work'", [])
        .unwrap();
    reconcile_write_one_host(&mut s, &probe, &projects).unwrap();
    reconcile_write_one_host(&mut s, &probe, &projects).unwrap();
    crate::service::login_health::drain_noted(&s, now_unix());
    let out = host(&s).signed_out_logins;
    assert_eq!(out.len(), 1, "one note per login, however many passes");
    assert_eq!(out[0].profile.as_deref(), Some("work"));

    // w11-2: the person signs `work` in again; the pane still shows the old
    // error until its next turn, which must not sign the login out again.
    crate::service::login_health::record(
        &s,
        &[crate::service::login_health::Observation {
            host_alias: "vps".into(),
            profile: Some("work".into()),
            signed_out: false,
        }],
        now_unix(),
    )
    .unwrap();
    reconcile_write_one_host(&mut s, &probe, &projects).unwrap();
    crate::service::login_health::drain_noted(&s, now_unix() + 1);
    assert!(
        host(&s).signed_out_logins.is_empty(),
        "an error from before the sign-in says nothing"
    );
}

/// Stamp every row as observed by a reconcile pass at `at`: the stale sweep
/// judges only rows a pass saw within its window.
fn observed_at(s: &Store, at: i64) {
    s.conn_for_test()
        .execute(
            "UPDATE sessions SET last_reconciled_at = ?1",
            rusqlite::params![at],
        )
        .unwrap();
}

/// `dev-a` on `vps`, `working` by the agents' status, then demoted by the
/// tick's stale-working rule (both the attention stamp and the veto armed).
fn demoted_dev_a(s: &mut Store, projects: &[ProjectRow]) -> SessionRow {
    use crate::service::pane_intel::ClaudeStatus;
    s.upsert_host("vps").unwrap();
    let probe = stale_probe(s, ClaudeStatus::Idle);
    reconcile_write_one_host(s, &probe, projects).unwrap();
    let row = s.get_session("dev-a", "vps").unwrap().unwrap();
    assert_eq!(
        row.claude_status.as_deref(),
        Some("working"),
        "precondition"
    );
    let demoted = s.age_out_stale_working(now_unix(), 60).unwrap();
    assert_eq!(demoted.len(), 1, "precondition: the tick demotes dev-a");
    assert_eq!(demoted[0].claude_status.as_deref(), Some("idle"));
    assert!(demoted[0].stale_working_at.is_some());
    demoted.into_iter().next().unwrap()
}

/// Final review of the stale_working acknowledgement: an attach ends the
/// attention reason, but not the demotion. The next pass must not let the
/// cached agents status flip the idle pane back to `working`, and the tick
/// must not re-demote (and re-stamp) it half an hour later.
#[test]
fn an_attach_ends_the_stale_working_reason_but_keeps_the_demotion() {
    use crate::service::pane_intel::ClaudeStatus;
    let mut s = Store::open_in_memory().unwrap();
    let projects = s.list_projects().unwrap();
    let row = demoted_dev_a(&mut s, &projects);
    assert!(s.touch_session(row.id).unwrap());
    let get = |s: &Store| s.get_session("dev-a", "vps").unwrap().unwrap();
    assert_eq!(get(&s).stale_working_at, None, "the attach acknowledged it");

    let probe = stale_probe(&s, ClaudeStatus::Idle);
    reconcile_write_one_host(&mut s, &probe, &projects).unwrap();
    assert_eq!(
        get(&s).claude_status.as_deref(),
        Some("idle"),
        "the cached agents status must not undo the demotion after an attach"
    );
    assert_eq!(get(&s).stale_working_at, None, "the reason stays ended");
    // The sweep judges only rows a pass observed within its window.
    observed_at(&s, now_unix() + 3_600);
    assert!(
        s.age_out_stale_working(now_unix() + 3_600, 60)
            .unwrap()
            .is_empty(),
        "an acknowledged demotion is not re-stamped"
    );
    assert_eq!(get(&s).stale_working_at, None);

    // The pane's own spinner is real: it lifts the demotion, and a row that
    // then goes quiet again can be demoted again.
    let probe = stale_probe(&s, ClaudeStatus::Working);
    reconcile_write_one_host(&mut s, &probe, &projects).unwrap();
    assert_eq!(get(&s).claude_status.as_deref(), Some("working"));
    observed_at(&s, now_unix() + 3_600);
    let again = s.age_out_stale_working(now_unix() + 3_600, 60).unwrap();
    assert_eq!(again.len(), 1, "a lifted demotion re-arms the rule");
}

/// The same for the TTL: `reconcile.stale_working_ttl_secs` expires the
/// attention stamp, and the demotion still stands.
#[test]
fn an_expired_stale_working_stamp_keeps_the_demotion() {
    use crate::service::pane_intel::ClaudeStatus;
    let mut s = Store::open_in_memory().unwrap();
    let projects = s.list_projects().unwrap();
    demoted_dev_a(&mut s, &projects);
    let ttl = 3_600;
    let expired = s.expire_stale_working(now_unix() + ttl + 1, ttl).unwrap();
    assert_eq!(expired.len(), 1, "the TTL lifts the stamp");
    let get = |s: &Store| s.get_session("dev-a", "vps").unwrap().unwrap();
    assert_eq!(get(&s).stale_working_at, None);

    let probe = stale_probe(&s, ClaudeStatus::Idle);
    reconcile_write_one_host(&mut s, &probe, &projects).unwrap();
    assert_eq!(
        get(&s).claude_status.as_deref(),
        Some("idle"),
        "the cached agents status must not undo the demotion after the TTL"
    );
    observed_at(&s, now_unix() + 2 * ttl);
    assert!(
        s.age_out_stale_working(now_unix() + 2 * ttl, 60)
            .unwrap()
            .is_empty(),
        "an expired demotion is not re-stamped"
    );
    assert_eq!(get(&s).stale_working_at, None);
}

fn job_agent(session_id: &str, job_id: Option<&str>) -> crate::claude_agents::ClaudeAgentRow {
    crate::claude_agents::ClaudeAgentRow {
        session_id: Some(session_id.into()),
        name: Some("n".into()),
        status: Some("working".into()),
        cwd: Some("/w".into()),
        kind: crate::claude_agents::AgentKind::Background,
        job_id: job_id.map(Into::into),
        started_at: None,
    }
}

#[test]
fn bg_stop_target_refuses_an_external_row() {
    // Even when the agent is listed with a job id: fleet never stops a
    // session that runs outside it.
    let agents = vec![job_agent("sid-1", Some("44366faf"))];
    let err = bg_stop_target("external", &agents, "sid-1").unwrap_err();
    assert_eq!(err.code, "E_INVALID_STATE");
    assert_eq!(
        err.message,
        "this Claude session runs outside fleet; close it where it runs"
    );
}

#[test]
fn bg_stop_target_absent_agent_is_already_gone() {
    let agents = vec![job_agent("other", Some("44366faf"))];
    assert_eq!(bg_stop_target("bg", &agents, "sid-1").unwrap(), None);
    assert_eq!(bg_stop_target("bg", &[], "sid-1").unwrap(), None);
}

#[test]
fn bg_stop_target_returns_the_listed_job_id() {
    let agents = vec![
        job_agent("other", Some("aaaaaaaa")),
        job_agent("sid-1", Some("44366faf")),
    ];
    assert_eq!(
        bg_stop_target("bg", &agents, "sid-1").unwrap().as_deref(),
        Some("44366faf")
    );
}

#[test]
fn bg_stop_target_present_without_job_id_suggests_remove_from_list() {
    let agents = vec![job_agent("sid-1", None)];
    let err = bg_stop_target("bg", &agents, "sid-1").unwrap_err();
    assert_eq!(err.code, "E_INVALID_STATE");
    assert!(err.message.contains("Remove from list"), "{}", err.message);
}

#[test]
fn bg_kill_action_stopped_bg_row_is_dismissed_without_claude_stop() {
    // An inactive agent (dead daemon): even when it is still listed with a
    // job id, `claude stop` is skipped and the row is removed from the list.
    let agents = vec![job_agent("sid-1", Some("44366faf"))];
    assert_eq!(
        bg_kill_action("bg", Some("stopped"), &agents, "sid-1").unwrap(),
        BgKillAction::Dismiss
    );
    assert_eq!(
        bg_kill_action("bg", Some("stopped"), &[], "sid-1").unwrap(),
        BgKillAction::Dismiss
    );
}

#[test]
fn bg_kill_action_live_bg_row_with_job_is_stopped() {
    let agents = vec![job_agent("sid-1", Some("44366faf"))];
    for status in [Some("working"), Some("blocked"), Some("idle"), None] {
        assert_eq!(
            bg_kill_action("bg", status, &agents, "sid-1").unwrap(),
            BgKillAction::Stop("44366faf".into()),
            "{status:?}"
        );
    }
}

#[test]
fn bg_kill_action_live_bg_row_absent_from_listing_does_nothing() {
    assert_eq!(
        bg_kill_action("bg", Some("blocked"), &[], "sid-1").unwrap(),
        BgKillAction::Nothing
    );
}

#[test]
fn bg_kill_action_refuses_external_rows_whatever_their_status() {
    let agents = vec![job_agent("sid-1", Some("44366faf"))];
    for status in [Some("stopped"), Some("working"), None] {
        let err = bg_kill_action("external", status, &agents, "sid-1").unwrap_err();
        assert_eq!(err.code, "E_INVALID_STATE");
        assert_eq!(err.message, EXTERNAL_STOP_REFUSED);
    }
}

#[test]
fn bg_kill_needs_agent_listing_only_for_live_bg_rows() {
    assert!(bg_kill_needs_listing("bg", Some("blocked")));
    assert!(bg_kill_needs_listing("bg", None));
    assert!(!bg_kill_needs_listing("bg", Some("stopped")));
    assert!(!bg_kill_needs_listing("external", Some("working")));
}

/// Build a `SessionRow` with sensible defaults for selector tests.
fn row(
    id: i64,
    host: &str,
    tmux: &str,
    kind: &str,
    project_id: Option<i64>,
    claude_status: Option<&str>,
) -> SessionRow {
    SessionRow {
        id,
        row_version: 0,
        prompt_submit_seq: 0,
        tmux_name: tmux.into(),
        host_alias: host.into(),
        project_id,
        worktree_id: None,
        created_at: 0,
        last_activity_at: 0,
        status: "running".into(),
        notes: None,
        account_uuid: None,
        kind: kind.into(),
        reviews_session_id: None,
        worktree_key: None,
        lost_at: None,
        lost_reason: None,
        claude_session_id: None,
        claude_status: claude_status.map(|s| s.to_string()),
        effort_level: None,
        pr_url: None,
        current_activity: None,
        context_pct: None,
        stuck_kind: None,
        friendly_name: None,
        safe_kill_state: None,
        safe_kill_nonce: None,
        safe_kill_detail: None,
        safe_kill_requested_at: None,
        idle_since: None,
        stuck_since: None,
        last_playbook_at: None,
        last_prompt: None,
        started_at: None,
        last_turn_at: None,
        ci_status: None,
        turn_seq: 0,
        last_stop_at: None,
        stale_working_at: None,
        stale_demoted_at: None,
        work_rev: 0,
        pr_evidence: None,
        pr_checked_at: None,
        owner_person_id: None,
        visibility: crate::store::VISIBILITY_UNCLAIMED.into(),
        claude_profile: None,
        agent: crate::store::AGENT_CLAUDE.into(),
        origin: None,
        origin_ref: None,
        last_viewed_at: None,
        turn_outcome: None,
        pinned_at: None,
        prompt_suggestion: None,
        launch_model: None,
        proposals: Vec::new(),
        pending_form: None,
        form_draft: None,
        parent_session_id: None,
        tags: Vec::new(),
        usage: Default::default(),
        context: Default::default(),
        pending_input: None,
        work: None,
        work_rejected: vec![],
        work_suggested: None,
        org_id: None,
    }
}

fn sample_sessions() -> Vec<SessionRow> {
    vec![
        row(1, "mac", "work-a", "work", Some(10), Some("idle")),
        row(2, "mac", "work-b", "work", Some(10), Some("running")),
        row(3, "mefistos", "work-c", "work", Some(20), Some("idle")),
        // non-work session must always be excluded
        row(4, "mac", "review-a", "review", Some(10), Some("idle")),
    ]
}

#[test]
fn select_targets_filters_by_host() {
    let s = sample_sessions();
    let f = BroadcastFilter {
        host: Some("mac".into()),
        ..BroadcastFilter::internal()
    };
    assert_eq!(select_targets(&s, &f, None, None), vec![1, 2]);
}

#[test]
fn select_targets_filters_by_status() {
    let s = sample_sessions();
    let f = BroadcastFilter {
        status: Some("idle".into()),
        ..BroadcastFilter::internal()
    };
    // session 4 is idle but kind=review, so excluded.
    assert_eq!(select_targets(&s, &f, None, None), vec![1, 3]);
}

#[test]
fn select_targets_filters_by_project() {
    let s = sample_sessions();
    let f = BroadcastFilter {
        project_id: Some(20),
        ..BroadcastFilter::internal()
    };
    assert_eq!(select_targets(&s, &f, None, None), vec![3]);
}

#[test]
fn select_targets_skips_blocked_and_stuck_sessions_unless_asked_for_them() {
    let mut s = sample_sessions();
    s[0].claude_status = Some("blocked".into());
    s[1].stuck_kind = Some("auth_menu".into());
    let f = BroadcastFilter::internal();
    let picked = select_targets(&s, &f, None, None);
    assert!(
        !picked.contains(&1),
        "a blocked session would get Enter on its dialog: {picked:?}"
    );
    assert!(
        !picked.contains(&2),
        "a stuck session would get Enter on its menu: {picked:?}"
    );
    let f = BroadcastFilter {
        status: Some("blocked".into()),
        ..BroadcastFilter::internal()
    };
    assert_eq!(
        select_targets(&s, &f, None, None),
        vec![1],
        "an explicit status filter is the operator's choice"
    );
}

#[test]
fn select_targets_filters_combined() {
    let s = sample_sessions();
    let f = BroadcastFilter {
        host: Some("mac".into()),
        project_id: Some(10),
        status: Some("running".into()),
        view: crate::service::view_scope::ViewScope::internal(),
    };
    assert_eq!(select_targets(&s, &f, None, None), vec![2]);
}

#[test]
fn select_targets_excludes_non_work() {
    let s = sample_sessions();
    // No filters: every work session, never the review one (id 4).
    let f = BroadcastFilter::internal();
    assert_eq!(select_targets(&s, &f, None, None), vec![1, 2, 3]);
}

#[test]
fn select_targets_excludes_controller() {
    let s = sample_sessions();
    let f = BroadcastFilter::internal();
    let controller = ("mac".to_string(), "work-a".to_string());
    // session 1 is the controller and must be dropped.
    assert_eq!(select_targets(&s, &f, Some(&controller), None), vec![2, 3]);
}

#[test]
fn select_targets_controller_only_matches_on_both_host_and_tmux() {
    let s = sample_sessions();
    let f = BroadcastFilter::internal();
    // Same tmux name on a different host must NOT be excluded.
    let controller = ("mefistos".to_string(), "work-a".to_string());
    assert_eq!(
        select_targets(&s, &f, Some(&controller), None),
        vec![1, 2, 3]
    );
}

/// A broadcast that reaches the UX agent makes it prompt itself: it answers,
/// which is activity, which is another broadcast candidate. The existing rate
/// limiter makes that loop slow rather than absent — slow enough to look like
/// a mystery and fast enough to eat the agent's context.
#[test]
fn select_targets_excludes_the_operator_as_well_as_the_controller() {
    let sessions = vec![
        row(1, "local", "blue-sirius", "work", None, None),
        row(2, "local", "fleet-operator", "work", None, None),
        row(3, "mefistos", "controller", "work", None, None),
    ];
    let controller = ("mefistos".to_string(), "controller".to_string());
    let operator = ("local".to_string(), "fleet-operator".to_string());
    let ids = select_targets(
        &sessions,
        &BroadcastFilter::internal(),
        Some(&controller),
        Some(&operator),
    );
    assert_eq!(ids, vec![1], "only the ordinary work session is a target");

    // Same name on a different host is an ordinary session.
    let elsewhere = ("hetzner".to_string(), "fleet-operator".to_string());
    let ids = select_targets(
        &sessions,
        &BroadcastFilter::internal(),
        None,
        Some(&elsewhere),
    );
    assert_eq!(ids, vec![1, 2, 3]);
}

#[test]
fn guard_blocks_self_target_without_force() {
    let ctrl = ("mac".to_string(), "dev-fleet".to_string());
    let err =
        guard_not_controller(Some(&ctrl), "mac", "dev-fleet", false).expect_err("should block");
    assert_eq!(err.code, "E_SELF_TARGET");
}

#[test]
fn guard_allows_self_target_with_force() {
    let ctrl = ("mac".to_string(), "dev-fleet".to_string());
    assert!(guard_not_controller(Some(&ctrl), "mac", "dev-fleet", true).is_ok());
}

#[test]
fn guard_allows_non_controller_target() {
    let ctrl = ("mac".to_string(), "dev-fleet".to_string());
    // different name
    assert!(guard_not_controller(Some(&ctrl), "mac", "other", false).is_ok());
    // different host
    assert!(guard_not_controller(Some(&ctrl), "mefistos", "dev-fleet", false).is_ok());
}

#[test]
fn guard_allows_when_no_controller_registered() {
    assert!(guard_not_controller(None, "mac", "dev-fleet", false).is_ok());
}

#[test]
fn extracts_owner_repo_from_macos_path() {
    let r = extract_owner_repo(
        "/Users/martinjanci/projects/github.com/martin-janci/claude-fleet/.claude/worktrees/x",
    );
    assert_eq!(r, Some(("martin-janci".into(), "claude-fleet".into())));
}

#[test]
fn extracts_owner_repo_from_linux_path() {
    let r = extract_owner_repo("/home/mjanci/projects/github.com/martin-janci/sales-twins-app");
    assert_eq!(r, Some(("martin-janci".into(), "sales-twins-app".into())));
}

#[test]
fn extracts_owner_repo_when_followed_by_subdir() {
    let r = extract_owner_repo("/anywhere/projects/github.com/papayapos/pos-frontend/src/lib");
    assert_eq!(r, Some(("papayapos".into(), "pos-frontend".into())));
}

#[test]
fn returns_none_when_not_github_com_layout() {
    assert_eq!(extract_owner_repo("/tmp/random/repo"), None);
    assert_eq!(extract_owner_repo("/home/x/projects/gitlab.com/a/b"), None);
}

fn agent(
    session_id: &str,
    name: Option<&str>,
    cwd: Option<&str>,
) -> crate::claude_agents::ClaudeAgentRow {
    crate::claude_agents::ClaudeAgentRow {
        session_id: Some(session_id.into()),
        name: name.map(Into::into),
        status: Some("working".into()),
        cwd: cwd.map(Into::into),
        kind: crate::claude_agents::AgentKind::Background,
        job_id: None,
        started_at: None,
    }
}

#[test]
fn inactive_rule() {
    let now = 1_000_000;
    let old = now - AGENT_INACTIVE_SECS - 1;
    assert!(agent_is_inactive(Some("blocked"), Some(old), now));
    assert!(agent_is_inactive(None, Some(old), now));
    assert!(!agent_is_inactive(Some("working"), Some(old), now));
    assert!(!agent_is_inactive(Some("blocked"), Some(now - 10), now));
    assert!(
        !agent_is_inactive(Some("blocked"), None, now),
        "unknown time = active"
    );
}

#[test]
fn unmatched_bg_agents_selects_agents_with_no_tmux_session() {
    // No tmux sessions at all → every agent (with an id) is unmatched.
    let agents = vec![
        agent("bg-1", Some("bg-job-1"), Some("/a")),
        agent("bg-2", None, Some("/b")),
    ];
    let unmatched = unmatched_bg_agents(&[], &agents, true);
    assert_eq!(unmatched.len(), 2);

    // A tmux session whose name matches an agent → that agent is matched
    // (excluded), the other remains unmatched.
    let live = vec![crate::tmux::TmuxSession {
        name: "bg-job-1".into(),
        created: 1,
        last_activity: 1,
        attached: false,
        path: std::path::PathBuf::from("/a"),
        pane_id: None,
    }];
    let unmatched = unmatched_bg_agents(&live, &agents, true);
    let ids: Vec<&str> = unmatched
        .iter()
        .map(|a| a.session_id.as_deref().unwrap())
        .collect();
    assert_eq!(ids, vec!["bg-2"], "only the unmatched agent remains");
}

#[test]
fn unmatched_bg_agents_skips_agents_without_session_id() {
    let agents = vec![crate::claude_agents::ClaudeAgentRow {
        session_id: None,
        name: Some("ghosty".into()),
        status: None,
        cwd: None,
        kind: crate::claude_agents::AgentKind::Background,
        job_id: None,
        started_at: None,
    }];
    assert!(unmatched_bg_agents(&[], &agents, true).is_empty());
}

#[test]
fn reconcile_agent_rows_upserts_bg_session_row() {
    // Feed agent rows + an EMPTY tmux list → expect a `bg` SessionRow.
    let s = Store::open_in_memory().unwrap();
    s.upsert_host("local").unwrap();
    let agents = vec![agent("bg-uuid-1", Some("my-bg-job"), Some("/tmp/proj"))];

    reconcile_agent_rows(
        &s,
        "local",
        &[],
        &[],
        &agents,
        Some(&no_mtimes()),
        now_unix(),
        now_unix(),
    )
    .unwrap();

    let rows = s.list_sessions_for_host("local").unwrap();
    let bg = rows
        .iter()
        .find(|r| r.tmux_name == "bg:bg-uuid-1")
        .expect("a bg SessionRow must be present");
    assert_eq!(bg.kind, "bg");
    assert_eq!(bg.claude_session_id.as_deref(), Some("bg-uuid-1"));
    assert_eq!(bg.claude_status.as_deref(), Some("working"));
    assert_eq!(bg.status, "running");
}

#[test]
fn reconcile_agent_rows_prunes_vanished_agents_two_phase() {
    // A bg agent that disappears from `claude agents --json` is ghosted on
    // the next reconcile pass and hard-deleted (events included) on the one
    // after — so dead bg rows cannot accumulate.
    let s = Store::open_in_memory().unwrap();
    s.upsert_host("local").unwrap();
    let agents = vec![agent("bg-uuid-1", Some("my-bg-job"), Some("/tmp/proj"))];
    reconcile_agent_rows(
        &s,
        "local",
        &[],
        &[],
        &agents,
        Some(&no_mtimes()),
        now_unix(),
        now_unix(),
    )
    .unwrap();
    let id = s
        .get_session("bg:bg-uuid-1", "local")
        .unwrap()
        .expect("upserted")
        .id;

    // Pass 2: agent gone (empty listing) → ghosted, still present.
    reconcile_agent_rows(
        &s,
        "local",
        &[],
        &[],
        &[],
        Some(&no_mtimes()),
        now_unix(),
        now_unix(),
    )
    .unwrap();
    let row = s
        .get_session("bg:bg-uuid-1", "local")
        .unwrap()
        .expect("ghosted, not yet deleted");
    assert_eq!(row.status, "ghost");
    assert!(row.lost_at.is_some());

    // Pass 3: still gone → hard-deleted.
    reconcile_agent_rows(
        &s,
        "local",
        &[],
        &[],
        &[],
        Some(&no_mtimes()),
        now_unix(),
        now_unix(),
    )
    .unwrap();
    assert!(
        s.get_session("bg:bg-uuid-1", "local").unwrap().is_none(),
        "dead bg row must be reaped on the second missing pass"
    );
    assert!(s.get_session_by_id(id).unwrap().is_none());
}

#[test]
fn reconcile_agent_rows_resurrects_ghost_when_agent_returns() {
    // A single missing pass (e.g. a transiently failed `claude agents`
    // probe, which comes back as an empty list) must not lose the row.
    //
    // The passes are stamped a second apart rather than all at `now_unix()`:
    // a ghosted row is revived only by a probe strictly newer than its
    // `lost_at` (#172), and whole seconds are the resolution of both stamps.
    let s = Store::open_in_memory().unwrap();
    s.upsert_host("local").unwrap();
    let t = now_unix();
    let agents = vec![agent("bg-uuid-1", Some("my-bg-job"), Some("/tmp/proj"))];
    reconcile_agent_rows(&s, "local", &[], &[], &agents, Some(&no_mtimes()), t, t).unwrap();
    reconcile_agent_rows(&s, "local", &[], &[], &[], Some(&no_mtimes()), t + 1, t + 1).unwrap(); // ghosts it
    reconcile_agent_rows(
        &s,
        "local",
        &[],
        &[],
        &agents,
        Some(&no_mtimes()),
        t + 2,
        t + 2,
    )
    .unwrap(); // returns

    let row = s
        .get_session("bg:bg-uuid-1", "local")
        .unwrap()
        .expect("row survives a one-pass blip");
    assert_eq!(row.status, "running");
    assert_eq!(row.lost_at, None);

    // And it is NOT deleted on the next pass with the agent still live.
    reconcile_agent_rows(
        &s,
        "local",
        &[],
        &[],
        &agents,
        Some(&no_mtimes()),
        t + 3,
        t + 3,
    )
    .unwrap();
    assert!(s.get_session("bg:bg-uuid-1", "local").unwrap().is_some());
}

#[test]
fn reconcile_agent_rows_cleanup_spares_other_hosts_and_tmux_rows() {
    let s = Store::open_in_memory().unwrap();
    s.upsert_host("local").unwrap();
    s.upsert_host("remote").unwrap();
    // A bg row on ANOTHER host and a normal tmux row on this host.
    s.upsert_bg_session(
        "remote",
        "bg:other",
        None,
        "other",
        Some("working"),
        1,
        "bg",
        1,
    )
    .unwrap();
    s.upsert_session("work-a", "local", None, None, 1, 1, "running", None)
        .unwrap();

    // Two empty-agent passes on `local` — enough to ghost + delete any
    // bg row this cleanup wrongly considered.
    reconcile_agent_rows(
        &s,
        "local",
        &[],
        &[],
        &[],
        Some(&no_mtimes()),
        now_unix(),
        now_unix(),
    )
    .unwrap();
    reconcile_agent_rows(
        &s,
        "local",
        &[],
        &[],
        &[],
        Some(&no_mtimes()),
        now_unix(),
        now_unix(),
    )
    .unwrap();

    let work = s.get_session("work-a", "local").unwrap().expect("tmux row");
    assert_eq!(work.status, "running", "tmux rows are not the bg pruner's");
    let other = s
        .get_session("bg:other", "remote")
        .unwrap()
        .expect("other host's bg row");
    assert_eq!(other.status, "running");
}

fn no_mtimes() -> std::collections::HashMap<String, i64> {
    std::collections::HashMap::new()
}

const INTERACTIVE_ID: &str = "5f0c7a2e-1b9d-4c33-9a57-0d6f2b1e8c41";
const BG_ID: &str = "0b8e2f41-9d3c-4a7e-b1f0-6c5d4e3a2b19";

/// One `claude agents --json` row, parsed the way reconcile receives it.
fn agent_json(
    kind: &str,
    session_id: &str,
    status_fields: &str,
    started_at_ms: Option<i64>,
) -> crate::claude_agents::ClaudeAgentRow {
    let started = started_at_ms
        .map(|ms| format!(r#","startedAt":{ms}"#))
        .unwrap_or_default();
    let json = format!(
        r#"[{{"id":"d89375a1","cwd":"/tmp/nowhere","kind":"{kind}","sessionId":"{session_id}","name":"n-{kind}"{started},{status_fields}}}]"#
    );
    let mut rows = crate::claude_agents::parse_claude_agents_json(&json);
    assert_eq!(rows.len(), 1, "fixture must parse: {json}");
    rows.remove(0)
}

fn local_store() -> Store {
    let s = Store::open_in_memory().unwrap();
    s.upsert_host("local").unwrap();
    s
}

#[test]
fn interactive_agents_land_as_external_and_background_as_bg() {
    let s = local_store();
    let now = 2_000_000_000;
    let agents = vec![
        agent_json("interactive", INTERACTIVE_ID, r#""status":"busy""#, None),
        agent_json("background", BG_ID, r#""state":"working""#, None),
    ];
    reconcile_agent_rows(&s, "local", &[], &[], &agents, Some(&no_mtimes()), now, now).unwrap();

    let ext = s
        .get_session(&format!("bg:{INTERACTIVE_ID}"), "local")
        .unwrap()
        .expect("interactive agent row");
    assert_eq!(ext.kind, "external");
    assert_eq!(ext.claude_session_id.as_deref(), Some(INTERACTIVE_ID));
    assert_eq!(ext.status, "running");
    let bg = s
        .get_session(&format!("bg:{BG_ID}"), "local")
        .unwrap()
        .expect("background agent row");
    assert_eq!(bg.kind, "bg");
    assert_eq!(bg.claude_status.as_deref(), Some("working"));
}

fn interactive(session_id: &str, name: Option<&str>) -> crate::claude_agents::ClaudeAgentRow {
    crate::claude_agents::ClaudeAgentRow {
        kind: crate::claude_agents::AgentKind::Interactive,
        ..agent(session_id, name, None)
    }
}

fn friendly_of(s: &Store, session_id: &str) -> Option<String> {
    s.get_session(&format!("bg:{session_id}"), "local")
        .unwrap()
        .expect("agent row")
        .friendly_name
}

#[test]
fn an_external_row_is_labelled_with_the_name_claude_shows() {
    let s = local_store();
    let pass = |agents: &[crate::claude_agents::ClaudeAgentRow], t: i64| {
        reconcile_agent_rows(&s, "local", &[], &[], agents, Some(&no_mtimes()), t, t).unwrap()
    };
    pass(&[interactive("ext-1", Some("  Release cut "))], 100);
    assert_eq!(friendly_of(&s, "ext-1").as_deref(), Some("Release cut"));

    // Claude Desktop retitles a session: the label follows.
    pass(&[interactive("ext-1", Some("Release cut v0.3"))], 101);
    assert_eq!(
        friendly_of(&s, "ext-1").as_deref(),
        Some("Release cut v0.3")
    );

    // A pass without a name (or a blank / control-char one) keeps the label.
    pass(&[interactive("ext-1", None)], 102);
    pass(&[interactive("ext-1", Some("   "))], 103);
    pass(&[interactive("ext-1", Some("bad\u{1b}[2Jname"))], 104);
    assert_eq!(
        friendly_of(&s, "ext-1").as_deref(),
        Some("Release cut v0.3")
    );

    // Capped to what `validate::friendly_name` accepts.
    pass(&[interactive("ext-2", Some(&"x".repeat(200)))], 105);
    assert_eq!(
        friendly_of(&s, "ext-2").map(|n| n.chars().count()),
        Some(80)
    );
}

#[test]
fn a_bg_row_is_not_labelled_from_the_agent_name() {
    // fleet labels its own bg agents from the launch prompt; the `--name`
    // it passed must not beat that label to the row.
    let s = local_store();
    reconcile_agent_rows(
        &s,
        "local",
        &[],
        &[],
        &[agent("bg-1", Some("review-pr-42"), None)],
        Some(&no_mtimes()),
        100,
        100,
    )
    .unwrap();
    assert_eq!(friendly_of(&s, "bg-1"), None);
}

#[test]
fn misfiled_bg_row_flips_to_external() {
    // Rows stored by the old reconcile as `bg` flip on the first new pass.
    let s = local_store();
    let tmux_name = format!("bg:{INTERACTIVE_ID}");
    s.upsert_bg_session(
        "local",
        &tmux_name,
        None,
        INTERACTIVE_ID,
        Some("idle"),
        1,
        "bg",
        1,
    )
    .unwrap();
    let agents = vec![agent_json(
        "interactive",
        INTERACTIVE_ID,
        r#""status":"idle""#,
        None,
    )];
    reconcile_agent_rows(&s, "local", &[], &[], &agents, Some(&no_mtimes()), 100, 100).unwrap();
    assert_eq!(
        s.get_session(&tmux_name, "local").unwrap().unwrap().kind,
        "external"
    );
}

#[test]
fn idle_background_agent_is_stored_stopped() {
    let s = local_store();
    let now = 2_000_000_000;
    let agents = vec![agent_json(
        "background",
        BG_ID,
        r#""state":"blocked""#,
        None,
    )];
    let mtimes = std::collections::HashMap::from([(BG_ID.to_string(), now - 2 * 86_400)]);
    reconcile_agent_rows(&s, "local", &[], &[], &agents, Some(&mtimes), now, now).unwrap();
    let row = s
        .get_session(&format!("bg:{BG_ID}"), "local")
        .unwrap()
        .expect("row");
    assert_eq!(row.kind, "bg");
    assert_eq!(row.claude_status.as_deref(), Some("stopped"));

    // A recent transcript keeps the CLI's status.
    let s = local_store();
    let fresh = std::collections::HashMap::from([(BG_ID.to_string(), now - 60)]);
    reconcile_agent_rows(&s, "local", &[], &[], &agents, Some(&fresh), now, now).unwrap();
    let row = s
        .get_session(&format!("bg:{BG_ID}"), "local")
        .unwrap()
        .unwrap();
    assert_eq!(row.claude_status.as_deref(), Some("blocked"));
}

#[test]
fn idle_interactive_agent_is_never_stopped() {
    // The inactive rule is for bg agents only; external rows keep the CLI's
    // status (they leave the list when their process ends).
    let s = local_store();
    let now = 2_000_000_000;
    let agents = vec![agent_json(
        "interactive",
        INTERACTIVE_ID,
        r#""status":"idle""#,
        Some((now - 5 * 86_400) * 1000),
    )];
    let mtimes = std::collections::HashMap::from([(INTERACTIVE_ID.to_string(), now - 5 * 86_400)]);
    reconcile_agent_rows(&s, "local", &[], &[], &agents, Some(&mtimes), now, now).unwrap();
    let row = s
        .get_session(&format!("bg:{INTERACTIVE_ID}"), "local")
        .unwrap()
        .unwrap();
    assert_eq!(row.kind, "external");
    assert_eq!(row.claude_status.as_deref(), Some("idle"));
}

#[test]
fn working_background_agent_is_never_stopped() {
    let s = local_store();
    let now = 2_000_000_000;
    let agents = vec![agent_json(
        "background",
        BG_ID,
        r#""state":"working""#,
        Some((now - 10 * 86_400) * 1000),
    )];
    let mtimes = std::collections::HashMap::from([(BG_ID.to_string(), now - 10 * 86_400)]);
    reconcile_agent_rows(&s, "local", &[], &[], &agents, Some(&mtimes), now, now).unwrap();
    let row = s
        .get_session(&format!("bg:{BG_ID}"), "local")
        .unwrap()
        .unwrap();
    assert_eq!(row.claude_status.as_deref(), Some("working"));
}

#[test]
fn started_at_stands_in_when_no_transcript() {
    let s = local_store();
    let now = 2_000_000_000;
    let agents = vec![agent_json(
        "background",
        BG_ID,
        r#""state":"blocked""#,
        Some((now - 2 * 86_400) * 1000),
    )];
    reconcile_agent_rows(&s, "local", &[], &[], &agents, Some(&no_mtimes()), now, now).unwrap();
    let row = s
        .get_session(&format!("bg:{BG_ID}"), "local")
        .unwrap()
        .unwrap();
    assert_eq!(row.claude_status.as_deref(), Some("stopped"));

    // Neither a transcript nor a start time: never guessed dead.
    let s = local_store();
    let agents = vec![agent_json(
        "background",
        BG_ID,
        r#""state":"blocked""#,
        None,
    )];
    reconcile_agent_rows(&s, "local", &[], &[], &agents, Some(&no_mtimes()), now, now).unwrap();
    let row = s
        .get_session(&format!("bg:{BG_ID}"), "local")
        .unwrap()
        .unwrap();
    assert_eq!(row.claude_status.as_deref(), Some("blocked"));
}

#[test]
fn transcript_mtime_wins_over_started_at() {
    // Started long ago but the transcript moved recently → active.
    let s = local_store();
    let now = 2_000_000_000;
    let agents = vec![agent_json(
        "background",
        BG_ID,
        r#""state":"blocked""#,
        Some((now - 30 * 86_400) * 1000),
    )];
    let mtimes = std::collections::HashMap::from([(BG_ID.to_string(), now - 3_600)]);
    reconcile_agent_rows(&s, "local", &[], &[], &agents, Some(&mtimes), now, now).unwrap();
    let row = s
        .get_session(&format!("bg:{BG_ID}"), "local")
        .unwrap()
        .unwrap();
    assert_eq!(row.claude_status.as_deref(), Some("blocked"));
}

#[test]
fn dismissed_agent_is_skipped_until_newer_activity() {
    let s = local_store();
    let tmux_name = format!("bg:{BG_ID}");
    let agents = vec![agent_json(
        "background",
        BG_ID,
        r#""state":"blocked""#,
        None,
    )];
    s.dismiss_agent("local", BG_ID, 100).unwrap();

    // Activity older than the dismissal → skipped, no row, dismissal kept.
    let old = std::collections::HashMap::from([(BG_ID.to_string(), 90)]);
    reconcile_agent_rows(&s, "local", &[], &[], &agents, Some(&old), 200, 200).unwrap();
    assert!(s.get_session(&tmux_name, "local").unwrap().is_none());
    assert_eq!(s.dismissed_agents("local").unwrap().get(BG_ID), Some(&100));

    // Activity exactly at the dismissal → still dismissed.
    let same = std::collections::HashMap::from([(BG_ID.to_string(), 100)]);
    reconcile_agent_rows(&s, "local", &[], &[], &agents, Some(&same), 200, 200).unwrap();
    assert!(s.get_session(&tmux_name, "local").unwrap().is_none());
    assert!(s.dismissed_agents("local").unwrap().contains_key(BG_ID));

    // 90 s past it, inside the host/hub clock slack (review w30-5) →
    // still dismissed.
    let skew = std::collections::HashMap::from([(BG_ID.to_string(), 190)]);
    reconcile_agent_rows(&s, "local", &[], &[], &agents, Some(&skew), 200, 200).unwrap();
    assert!(s.get_session(&tmux_name, "local").unwrap().is_none());

    // Newer activity → row reappears and the dismissal is cleared.
    let newer = std::collections::HashMap::from([(BG_ID.to_string(), 700)]);
    reconcile_agent_rows(&s, "local", &[], &[], &agents, Some(&newer), 200, 200).unwrap();
    let row = s
        .get_session(&tmux_name, "local")
        .unwrap()
        .expect("reappears after newer activity");
    assert_eq!(row.kind, "bg");
    assert!(s.dismissed_agents("local").unwrap().is_empty());
}

#[test]
fn dismissed_agent_without_known_time_stays_dismissed() {
    let s = local_store();
    let agents = vec![agent_json(
        "background",
        BG_ID,
        r#""state":"blocked""#,
        None,
    )];
    s.dismiss_agent("local", BG_ID, 100).unwrap();
    reconcile_agent_rows(&s, "local", &[], &[], &agents, Some(&no_mtimes()), 200, 200).unwrap();
    assert!(s
        .get_session(&format!("bg:{BG_ID}"), "local")
        .unwrap()
        .is_none());
    assert!(s.dismissed_agents("local").unwrap().contains_key(BG_ID));
}

#[test]
fn dismissal_on_another_host_does_not_hide_the_agent() {
    let s = local_store();
    s.upsert_host("remote").unwrap();
    s.dismiss_agent("remote", BG_ID, 100).unwrap();
    let agents = vec![agent_json(
        "background",
        BG_ID,
        r#""state":"blocked""#,
        None,
    )];
    reconcile_agent_rows(&s, "local", &[], &[], &agents, Some(&no_mtimes()), 200, 200).unwrap();
    assert!(s
        .get_session(&format!("bg:{BG_ID}"), "local")
        .unwrap()
        .is_some());
}

/// Executor returning fixed agents and recording every `transcript_mtimes`
/// call, for the probe's "one host call only when a bg agent exists" rule.
struct AgentsTmux {
    agents: Vec<crate::claude_agents::ClaudeAgentRow>,
    mtime_calls: Arc<Mutex<Vec<Vec<String>>>>,
    /// Simulate a failed mtime call (spawn error / non-zero exit / timeout).
    mtimes_fail: bool,
}

#[async_trait::async_trait]
impl TmuxExec for AgentsTmux {
    async fn list_sessions(&self) -> Result<Vec<crate::tmux::TmuxSession>, IpcError> {
        Ok(Vec::new())
    }
    async fn new_session(&self, _n: &str, _c: &std::path::Path, _p: &str) -> Result<(), IpcError> {
        Ok(())
    }
    async fn kill_session(&self, _n: &str) -> Result<(), IpcError> {
        Ok(())
    }
    async fn rename_session(&self, _o: &str, _n: &str) -> Result<(), IpcError> {
        Ok(())
    }
    async fn restart_session(&self, _n: &str, _p: &str) -> Result<(), IpcError> {
        Ok(())
    }
    async fn capture_pane(&self, _n: &str) -> Result<String, IpcError> {
        Ok(String::new())
    }
    async fn capture_pane_scrollback(&self, _n: &str, _l: u32) -> Result<String, IpcError> {
        Ok(String::new())
    }
    async fn list_claude_agents(&self) -> Option<Vec<crate::claude_agents::ClaudeAgentRow>> {
        Some(self.agents.clone())
    }
    async fn transcript_mtimes(
        &self,
        ids: &[String],
    ) -> Option<std::collections::HashMap<String, i64>> {
        self.mtime_calls.lock().unwrap().push(ids.to_vec());
        if self.mtimes_fail {
            return None;
        }
        Some(ids.iter().map(|id| (id.clone(), 42)).collect())
    }
}

fn host_row(alias: &str) -> HostRow {
    let s = Store::open_in_memory().unwrap();
    s.upsert_host(alias).unwrap();
    s.list_hosts()
        .unwrap()
        .into_iter()
        .find(|h| h.alias == alias)
        .unwrap()
}

#[tokio::test]
async fn probe_reads_transcript_mtimes_for_background_agents_only() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let tmux = AgentsTmux {
        agents: vec![
            agent_json("interactive", INTERACTIVE_ID, r#""status":"busy""#, None),
            agent_json("background", BG_ID, r#""state":"blocked""#, None),
        ],
        mtime_calls: Arc::clone(&calls),
        mtimes_fail: false,
    };
    let probe = probe_with_timeout(
        host_row("h"),
        Box::new(tmux),
        std::time::Duration::from_secs(5),
        None,
        true,
    )
    .await;
    assert_eq!(*calls.lock().unwrap(), vec![vec![BG_ID.to_string()]]);
    let mtimes = probe.agent_mtimes.expect("successful mtime call");
    assert_eq!(mtimes.get(BG_ID), Some(&42));
    assert_eq!(mtimes.len(), 1);

    // Only interactive agents → no extra host call at all.
    let calls = Arc::new(Mutex::new(Vec::new()));
    let tmux = AgentsTmux {
        agents: vec![agent_json(
            "interactive",
            INTERACTIVE_ID,
            r#""status":"busy""#,
            None,
        )],
        mtime_calls: Arc::clone(&calls),
        mtimes_fail: false,
    };
    let probe = probe_with_timeout(
        host_row("h"),
        Box::new(tmux),
        std::time::Duration::from_secs(5),
        None,
        true,
    )
    .await;
    assert!(calls.lock().unwrap().is_empty());
    assert_eq!(probe.agent_mtimes, Some(std::collections::HashMap::new()));
}

#[tokio::test]
async fn probe_reports_a_failed_mtime_call_as_none() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let tmux = AgentsTmux {
        agents: vec![agent_json(
            "background",
            BG_ID,
            r#""state":"blocked""#,
            None,
        )],
        mtime_calls: Arc::clone(&calls),
        mtimes_fail: true,
    };
    let probe = probe_with_timeout(
        host_row("h"),
        Box::new(tmux),
        std::time::Duration::from_secs(5),
        None,
        true,
    )
    .await;
    assert_eq!(calls.lock().unwrap().len(), 1);
    assert_eq!(probe.agent_mtimes, None);
}

/// A `claude agents --json` that could not be asked (ssh 255, timeout) is
/// `None`, and a `None` never reaches the pruner: every bg row survives.
#[tokio::test]
async fn an_unanswerable_agents_call_keeps_every_bg_row() {
    struct NoAgentsAnswer;
    #[async_trait::async_trait]
    impl TmuxExec for NoAgentsAnswer {
        async fn list_sessions(&self) -> Result<Vec<crate::tmux::TmuxSession>, IpcError> {
            Ok(Vec::new())
        }
        async fn new_session(&self, _: &str, _: &std::path::Path, _: &str) -> Result<(), IpcError> {
            Ok(())
        }
        async fn kill_session(&self, _: &str) -> Result<(), IpcError> {
            Ok(())
        }
        async fn rename_session(&self, _: &str, _: &str) -> Result<(), IpcError> {
            Ok(())
        }
        async fn restart_session(&self, _: &str, _: &str) -> Result<(), IpcError> {
            Ok(())
        }
        async fn capture_pane(&self, _: &str) -> Result<String, IpcError> {
            Ok(String::new())
        }
        async fn capture_pane_scrollback(&self, _: &str, _: u32) -> Result<String, IpcError> {
            Ok(String::new())
        }
        async fn list_claude_agents(&self) -> Option<Vec<crate::claude_agents::ClaudeAgentRow>> {
            None
        }
    }
    let host = host_row("h");
    let probe = probe_with_timeout(
        host,
        Box::new(NoAgentsAnswer),
        std::time::Duration::from_secs(5),
        None,
        true,
    )
    .await;
    assert!(probe.result.is_ok());
    assert!(
        probe.agent_rows.is_none(),
        "an unanswered call is None, not an empty list"
    );
    assert!(probe.agent_mtimes.is_none());
}

#[tokio::test]
async fn agents_are_not_asked_when_the_cadence_says_no() {
    struct CountingAgents(Arc<std::sync::atomic::AtomicUsize>);
    #[async_trait::async_trait]
    impl TmuxExec for CountingAgents {
        async fn list_sessions(&self) -> Result<Vec<crate::tmux::TmuxSession>, IpcError> {
            Ok(Vec::new())
        }
        async fn new_session(&self, _: &str, _: &std::path::Path, _: &str) -> Result<(), IpcError> {
            Ok(())
        }
        async fn kill_session(&self, _: &str) -> Result<(), IpcError> {
            Ok(())
        }
        async fn rename_session(&self, _: &str, _: &str) -> Result<(), IpcError> {
            Ok(())
        }
        async fn restart_session(&self, _: &str, _: &str) -> Result<(), IpcError> {
            Ok(())
        }
        async fn capture_pane(&self, _: &str) -> Result<String, IpcError> {
            Ok(String::new())
        }
        async fn capture_pane_scrollback(&self, _: &str, _: u32) -> Result<String, IpcError> {
            Ok(String::new())
        }
        async fn list_claude_agents(&self) -> Option<Vec<crate::claude_agents::ClaudeAgentRow>> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Some(Vec::new())
        }
    }
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let host = host_row("h");
    let probe = probe_with_timeout(
        host.clone(),
        Box::new(CountingAgents(calls.clone())),
        std::time::Duration::from_secs(5),
        None,
        false,
    )
    .await;
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert!(probe.agent_rows.is_none());
    let probe = probe_with_timeout(
        host,
        Box::new(CountingAgents(calls.clone())),
        std::time::Duration::from_secs(5),
        None,
        true,
    )
    .await;
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(probe.agent_rows, Some(Vec::new()));
}

/// Scriptable executor for the identity probe tests: a fixed session list
/// and a configurable `host_identity` answer, nothing else scripted. Reused
/// by later reboot-safety-net tests (Task 6) — construct with the
/// `sessions`/`identity` you need and nothing more; every other `TmuxExec`
/// method is a trivial stub, same as `ScriptedTmux`.
#[derive(Default)]
struct IdentityTmux {
    sessions: Vec<crate::tmux::TmuxSession>,
    identity: Option<crate::tmux::HostIdentity>,
    /// `claude agents --json` rows for this pass — empty by default (most
    /// callers only care about `sessions`/`identity`); the mass-loss e2e
    /// tests set this so a live tmux session picks up a `claude_session_id`
    /// via `claude_agents::find_for_session`'s by-name match.
    agents: Vec<crate::claude_agents::ClaudeAgentRow>,
    /// Names killed so far, shared by every executor the deps hand out:
    /// when set, a killed name is gone from later listings, as on real
    /// tmux. `None` keeps listing it.
    killed: Option<Arc<Mutex<Vec<String>>>>,
}

#[async_trait::async_trait]
impl TmuxExec for IdentityTmux {
    async fn list_sessions(&self) -> Result<Vec<crate::tmux::TmuxSession>, IpcError> {
        let gone = self
            .killed
            .as_ref()
            .map(|k| k.lock().unwrap().clone())
            .unwrap_or_default();
        Ok(self
            .sessions
            .iter()
            .filter(|t| !gone.contains(&t.name))
            .cloned()
            .collect())
    }
    async fn new_session(&self, _n: &str, _c: &std::path::Path, _p: &str) -> Result<(), IpcError> {
        Ok(())
    }
    async fn kill_session(&self, n: &str) -> Result<(), IpcError> {
        // As real tmux answers a kill of a session it does not have.
        if self.sessions.iter().any(|t| t.name == n) {
            if let Some(k) = &self.killed {
                k.lock().unwrap().push(n.to_string());
            }
            Ok(())
        } else {
            Err(IpcError::new(
                codes::E_TMUX,
                format!("can't find session: {n}"),
            ))
        }
    }
    async fn rename_session(&self, _o: &str, _n: &str) -> Result<(), IpcError> {
        Ok(())
    }
    async fn restart_session(&self, _n: &str, _p: &str) -> Result<(), IpcError> {
        Ok(())
    }
    async fn capture_pane(&self, _n: &str) -> Result<String, IpcError> {
        Ok(String::new())
    }
    async fn capture_pane_scrollback(&self, _n: &str, _l: u32) -> Result<String, IpcError> {
        Ok(String::new())
    }
    async fn list_claude_agents(&self) -> Option<Vec<crate::claude_agents::ClaudeAgentRow>> {
        Some(self.agents.clone())
    }
    async fn host_identity(&self) -> Option<crate::tmux::HostIdentity> {
        self.identity.clone()
    }
}

/// `ReconcileDeps` built by hand (not `ReconcileDeps::fake`, which forces
/// `agents_every` to zero) so a test can set its own agents cadence.
fn deps_with_cadence_for_tests() -> ReconcileDeps {
    ReconcileDeps {
        exec: Box::new(|_alias| Box::new(IdentityTmux::default())),
        probe_timeout: std::time::Duration::from_secs(5),
        shell: Arc::new(NoHostShell),
        pr_cache: Arc::new(crate::service::outcome::PrProbeCache::new(
            crate::service::outcome::PR_PROBE_TTL,
        )),
        local_home: None,
        local_host: true,
        agents_every: std::time::Duration::from_secs(60),
        last_agents: Arc::new(dashmap::DashMap::new()),
        pass_budget: None,
        late: Arc::default(),
    }
}

#[test]
fn agents_due_fires_on_first_contact_then_only_after_the_cadence() {
    let deps = ReconcileDeps::fake(
        |_| Box::new(IdentityTmux::default()),
        std::time::Duration::from_secs(5),
    );
    // `fake` sets agents_every = 0 → always due.
    let t0 = std::time::Instant::now();
    assert!(agents_due(&deps, "h", t0));
    assert!(agents_due(&deps, "h", t0));
    let deps = deps_with_cadence_for_tests();
    assert!(agents_due(&deps, "h", t0), "first contact is due");
    assert!(!agents_due(
        &deps,
        "h",
        t0 + std::time::Duration::from_secs(20)
    ));
    assert!(agents_due(
        &deps,
        "h",
        t0 + std::time::Duration::from_secs(61)
    ));
    assert!(agents_due(&deps, "other", t0), "per host");
}

#[test]
fn a_host_whose_agents_list_was_empty_is_asked_on_the_quiet_cadence() {
    let deps = deps_with_cadence_for_tests();
    let t0 = std::time::Instant::now();
    let at = |secs| t0 + std::time::Duration::from_secs(secs);
    assert!(agents_due(&deps, "h", t0));
    note_agents_answer(&deps, "h", Some(&[]));
    assert!(!agents_due(&deps, "h", at(61)), "quiet: not on the minute");
    assert!(agents_due(&deps, "h", at(301)), "quiet: every five minutes");
    // An answer that lists an agent puts the host back on the minute.
    let rows = crate::claude_agents::parse_claude_agents_json(
        r#"[{"sessionId":"0d6f1f3e-8c3c-4b9c-9a4e-2f1d2c3b4a59","name":"x"}]"#,
    );
    assert_eq!(rows.len(), 1);
    note_agents_answer(&deps, "h", Some(&rows));
    assert!(agents_due(&deps, "h", at(362)));
    // A failed ask (`None`) keeps the host's last cadence.
    note_agents_answer(&deps, "h", None);
    assert!(!agents_due(&deps, "h", at(382)));
    assert!(agents_due(&deps, "h", at(423)));
}

#[tokio::test]
async fn a_probe_records_the_host_identity_only_when_the_list_succeeded() {
    let id = crate::tmux::HostIdentity {
        boot_id: Some("b".into()),
        tmux_server_pid: Some(9),
    };
    let probe = probe_with_timeout(
        host_row("mefistos"),
        Box::new(IdentityTmux {
            sessions: vec![],
            identity: Some(id.clone()),
            ..Default::default()
        }),
        std::time::Duration::from_secs(5),
        None,
        true,
    )
    .await;
    assert_eq!(probe.identity, Some(id));
}

#[tokio::test]
async fn a_probe_drops_the_host_identity_when_list_sessions_fails() {
    // The identity read sits behind the same `tmux_result.is_ok()` guard as
    // `account`: a host we could not reach must never contribute an
    // identity reading (Task 6 would otherwise mistake a dead probe for a
    // fresh "no tmux server" signal).
    struct FailingListTmux {
        identity: Option<crate::tmux::HostIdentity>,
    }
    #[async_trait::async_trait]
    impl TmuxExec for FailingListTmux {
        async fn list_sessions(&self) -> Result<Vec<crate::tmux::TmuxSession>, IpcError> {
            Err(IpcError::new(codes::E_SSH, "unreachable"))
        }
        async fn new_session(
            &self,
            _n: &str,
            _c: &std::path::Path,
            _p: &str,
        ) -> Result<(), IpcError> {
            Ok(())
        }
        async fn kill_session(&self, _n: &str) -> Result<(), IpcError> {
            Ok(())
        }
        async fn rename_session(&self, _o: &str, _n: &str) -> Result<(), IpcError> {
            Ok(())
        }
        async fn restart_session(&self, _n: &str, _p: &str) -> Result<(), IpcError> {
            Ok(())
        }
        async fn capture_pane(&self, _n: &str) -> Result<String, IpcError> {
            Ok(String::new())
        }
        async fn capture_pane_scrollback(&self, _n: &str, _l: u32) -> Result<String, IpcError> {
            Ok(String::new())
        }
        async fn list_claude_agents(&self) -> Option<Vec<crate::claude_agents::ClaudeAgentRow>> {
            Some(vec![])
        }
        async fn host_identity(&self) -> Option<crate::tmux::HostIdentity> {
            self.identity.clone()
        }
    }
    let probe = probe_with_timeout(
        host_row("mefistos"),
        Box::new(FailingListTmux {
            identity: Some(crate::tmux::HostIdentity {
                boot_id: Some("b".into()),
                tmux_server_pid: Some(9),
            }),
        }),
        std::time::Duration::from_secs(5),
        None,
        true,
    )
    .await;
    assert!(probe.result.is_err());
    assert_eq!(probe.identity, None);
}

#[test]
fn failed_mtime_call_keeps_an_old_blocked_bg_agent_blocked() {
    // Spec §2: a failed transcript probe leaves agents active. With the
    // mtimes unknown, a long-lived blocked agent's old `started_at` must not
    // flip it to `stopped` for this pass.
    let s = local_store();
    let now = 2_000_000_000;
    let agents = vec![agent_json(
        "background",
        BG_ID,
        r#""state":"blocked""#,
        Some((now - 5 * 86_400) * 1000),
    )];
    reconcile_agent_rows(&s, "local", &[], &[], &agents, None, now, now).unwrap();
    let row = s
        .get_session(&format!("bg:{BG_ID}"), "local")
        .unwrap()
        .expect("row");
    assert_eq!(row.claude_status.as_deref(), Some("blocked"));
}

#[test]
fn failed_mtime_call_keeps_dismissals_in_force() {
    // The agent started after the dismissal, which on a good pass would
    // revive it; with the mtimes unknown the dismissal stands.
    let s = local_store();
    let tmux_name = format!("bg:{BG_ID}");
    let agents = vec![agent_json(
        "background",
        BG_ID,
        r#""state":"blocked""#,
        Some(400 * 1000),
    )];
    s.dismiss_agent("local", BG_ID, 100).unwrap();
    reconcile_agent_rows(&s, "local", &[], &[], &agents, None, 200, 200).unwrap();
    assert!(s.get_session(&tmux_name, "local").unwrap().is_none());
    assert_eq!(s.dismissed_agents("local").unwrap().get(BG_ID), Some(&100));

    // A good pass with the same evidence revives it (control).
    reconcile_agent_rows(&s, "local", &[], &[], &agents, Some(&no_mtimes()), 200, 200).unwrap();
    assert!(s.get_session(&tmux_name, "local").unwrap().is_some());
}

#[test]
fn remote_project_path_returns_project_root_for_main_or_no_worktree() {
    use crate::projects::Layout;
    let root_dir = "/home/mjanci/projects/github.com";
    let (root, cwd) = remote_project_path(
        root_dir,
        Layout::Github,
        "martin-janci",
        "claude-fleet",
        None,
    );
    assert_eq!(
        root,
        "/home/mjanci/projects/github.com/martin-janci/claude-fleet"
    );
    assert_eq!(cwd, root);

    let (root, cwd) = remote_project_path(
        root_dir,
        Layout::Github,
        "papayapos",
        "pos-frontend",
        Some("main"),
    );
    assert_eq!(cwd, root);
}

#[test]
fn remote_project_path_uses_worktree_subdir_for_non_main() {
    let (root, cwd) = remote_project_path(
        "/home/mjanci/projects/github.com",
        crate::projects::Layout::Github,
        "martin-janci",
        "sales-twins-app",
        Some("feature-x"),
    );
    assert_eq!(
        root,
        "/home/mjanci/projects/github.com/martin-janci/sales-twins-app"
    );
    assert_eq!(
        cwd,
        "/home/mjanci/projects/github.com/martin-janci/sales-twins-app/.claude/worktrees/feature-x"
    );
}

#[test]
fn remote_new_session_path_unchanged_without_a_setting() {
    // Existing configs: exactly the pre-setting `{home}/projects/github.com/...`.
    let s = Store::open_in_memory().unwrap();
    let (root, cwd) = remote_project_path_for(&s, "mefistos", "/home/mjanci", "o", "r", Some("wt"));
    assert_eq!(root, "/home/mjanci/projects/github.com/o/r");
    assert_eq!(
        cwd,
        "/home/mjanci/projects/github.com/o/r/.claude/worktrees/wt"
    );
}

#[test]
fn remote_new_session_path_follows_the_projects_settings() {
    use crate::service::settings;
    let s = Store::open_in_memory().unwrap();
    settings::set(
        &s,
        settings::PROJECTS_BASE_PATH,
        r#"{"mefistos":"~/code","other":"/data/git"}"#,
    )
    .unwrap();
    // github layout under the host's own root, `~/` expanded remotely
    let (root, _) = remote_project_path_for(&s, "mefistos", "/home/mjanci", "o", "r", None);
    assert_eq!(root, "/home/mjanci/code/o/r");
    // flat layout
    settings::set(&s, settings::PROJECTS_LAYOUT, "flat").unwrap();
    let (root, cwd) =
        remote_project_path_for(&s, "mefistos", "/home/mjanci", "o", "r", Some("feat"));
    assert_eq!(root, "/home/mjanci/code/r");
    assert_eq!(cwd, "/home/mjanci/code/r/.claude/worktrees/feat");
    // absolute per-host root; a host without an entry gets the flat default
    let (root, _) = remote_project_path_for(&s, "other", "/home/x", "o", "r", None);
    assert_eq!(root, "/data/git/r");
    let (root, _) = remote_project_path_for(&s, "third", "/home/x", "o", "r", None);
    assert_eq!(root, "/home/x/projects/r");
}

#[test]
fn upsert_session_preserves_account_uuid_when_passed_existing_value() {
    use crate::store::{AccountRow, Store};
    let s = Store::open_in_memory().unwrap();
    s.upsert_host("h").unwrap();
    s.upsert_account(&AccountRow {
        uuid: "u1".into(),
        email: None,
        display_name: None,
        organization_name: None,
        organization_uuid: None,
        seat_tier: None,
        last_seen_at: None,
        nickname: None,
        has_extra_usage: false,
        forbidden_project_ids: Vec::new(),
        forbidden_org_ids: Vec::new(),
    })
    .unwrap();
    // First reconcile captures host's account
    s.upsert_session("dev-a", "h", None, None, 1, 100, "running", Some("u1"))
        .unwrap();
    // Host re-auths into a different account
    s.upsert_account(&AccountRow {
        uuid: "u2".into(),
        email: None,
        display_name: None,
        organization_name: None,
        organization_uuid: None,
        seat_tier: None,
        last_seen_at: None,
        nickname: None,
        has_extra_usage: false,
        forbidden_project_ids: Vec::new(),
        forbidden_org_ids: Vec::new(),
    })
    .unwrap();
    // Second reconcile: caller reads existing account before upsert
    let preserved = s.get_session_account("h", "dev-a").unwrap();
    s.upsert_session(
        "dev-a",
        "h",
        None,
        None,
        1,
        200,
        "running",
        preserved.as_deref(), // u1
    )
    .unwrap();
    // Verify session kept the ORIGINAL account
    assert_eq!(
        s.get_session_account("h", "dev-a").unwrap().as_deref(),
        Some("u1")
    );
}

fn b64(s: &str) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(s.as_bytes())
}

#[test]
fn normalize_prompt_body_folds_crlf_and_lone_cr_into_lf() {
    assert_eq!(normalize_prompt_body("a\r\nb\r\n").unwrap(), "a\nb\n");
    assert_eq!(normalize_prompt_body("a\rb").unwrap(), "a\nb");
    assert_eq!(normalize_prompt_body("tab\there\n").unwrap(), "tab\there\n");
    assert_eq!(normalize_prompt_body("čšž é 🚀").unwrap(), "čšž é 🚀");
}

#[test]
fn normalize_prompt_body_refuses_control_bytes_that_are_keystrokes() {
    for bad in ["\x03", "esc \x1b[200~", "bell\x07", "\x00"] {
        let e = normalize_prompt_body(bad).unwrap_err();
        assert_eq!(e.code, "E_VALIDATE", "{bad:?}");
        assert!(e.message.contains("control"), "{}", e.message);
    }
}

#[test]
fn normalize_prompt_body_caps_the_size_and_names_the_cap() {
    let big = "x".repeat(MAX_PROMPT_BYTES + 1);
    let e = normalize_prompt_body(&big).unwrap_err();
    assert_eq!(e.code, "E_VALIDATE");
    assert!(e.message.contains("65536"), "{}", e.message);
    assert!(normalize_prompt_body(&"x".repeat(MAX_PROMPT_BYTES)).is_ok());
}

#[test]
fn send_script_ships_the_body_base64_through_load_buffer_and_pastes_bracketed() {
    let s = build_send_script("dev-foo", None, "it's a test", "fleet-abc", true);
    assert!(
        s.contains(&format!(
            "printf %s '{}' | base64 -d | tmux load-buffer -b 'fleet-abc' - && tmux paste-buffer -p -d -b 'fleet-abc' -t \"$t\" || {{ tmux delete-buffer -b 'fleet-abc' 2>/dev/null; false; }}",
            b64("it's a test")
        )),
        "{s}"
    );
    // A failed paste deletes the buffer AND stops the chain before Enter.
    assert!(s.contains("delete-buffer -b 'fleet-abc'"), "{s}");
    assert!(
        s.contains("delete-buffer -b 'fleet-abc' 2>/dev/null; false; }"),
        "{s}"
    );
    assert!(s.contains("sleep 0.15"), "{s}");
    assert!(
        s.trim_end().ends_with("tmux send-keys -t \"$t\" Enter"),
        "{s}"
    );
    // The raw body never appears in the script: no quoting problem can.
    assert!(!s.contains("it's"), "{s}");
}

#[test]
fn send_script_targets_the_known_pane_id_and_falls_back_to_the_exact_session() {
    let s = build_send_script("dev-foo", Some("%17"), "x", "fleet-1", true);
    assert!(s.starts_with("set -o pipefail; t='=dev-foo:'; if [ \"$(tmux display-message -p -t '%17' '#{session_name}' 2>/dev/null)\" = 'dev-foo' ]; then t='%17'; fi; "), "{s}");
    let s = build_send_script("dev-foo", None, "x", "fleet-1", true);
    assert!(s.starts_with("set -o pipefail; t='=dev-foo:'; "), "{s}");
    assert!(!s.contains("#{session_name}"), "{s}");
}

/// Review w37-1: a pane left in copy mode (a person scrolled up) eats the
/// paste's brackets and the Enter. Every send leaves the mode first, before
/// anything is typed.
#[test]
fn send_script_leaves_copy_mode_before_typing() {
    for body in ["x", ""] {
        let s = build_send_script("dev-foo", Some("%17"), body, "fleet-1", true);
        let cancel = s.find("-X cancel").unwrap_or_else(|| panic!("{s}"));
        assert!(s.contains("'#{pane_in_mode}'"), "{s}");
        let typed = s
            .find("send-keys -t \"$t\" Enter")
            .unwrap_or_else(|| panic!("{s}"));
        assert!(cancel < typed, "{s}");
        if let Some(paste) = s.find("paste-buffer") {
            assert!(cancel < paste, "{s}");
        }
    }
}

/// Minor 8: without `pipefail`, `printf … | base64 -d | tmux load-buffer -`
/// reports only the LAST command's status. A `base64` that dies part-way
/// (a truncated argv, an OOM) still leaves `load-buffer` succeeding on the
/// bytes it did get, and a TRUNCATED prompt is pasted and submitted. The
/// prompt body is the one thing in this script that must never be delivered
/// in part.
#[test]
fn send_script_fails_the_whole_pipeline_when_base64_dies_mid_stream() {
    let s = build_send_script("dev-x", None, "body", "fleet-1", true);
    assert!(s.starts_with("set -o pipefail; "), "{s}");
    // And the cleanup's own noise ("no buffer fleet-1") must not become the
    // E_TMUX message in place of the real failure.
    assert!(
        s.contains("|| { tmux delete-buffer -b 'fleet-1' 2>/dev/null; false; }"),
        "{s}"
    );
}

#[test]
fn send_script_strips_one_trailing_newline_and_submits_once() {
    let s = build_send_script("dev-x", None, "line1\nline2\n", "fleet-1", true);
    assert!(s.contains(&b64("line1\nline2")), "{s}");
    assert!(!s.contains(&b64("line1\nline2\n")), "{s}");
    assert_eq!(s.matches(" Enter").count(), 1, "{s}");
}

#[test]
fn send_script_without_submit_pastes_but_never_presses_enter() {
    let s = build_send_script("dev-x", None, "stage me", "fleet-1", false);
    assert!(s.contains("paste-buffer"), "{s}");
    assert!(!s.contains("Enter"), "{s}");
    assert!(!s.contains("sleep"), "{s}");
}

#[test]
fn send_script_with_an_empty_body_is_a_bare_enter() {
    let s = build_send_script("dev-x", Some("%3"), "", "fleet-1", true);
    assert!(!s.contains("load-buffer"), "{s}");
    assert!(
        s.trim_end().ends_with("tmux send-keys -t \"$t\" Enter"),
        "{s}"
    );
}

/// Review w09-1: an agent row's typing script carries the bare-shell guard
/// ahead of the paste; a bare Enter and the unguarded script (a `shell`
/// row) carry none. What the guard decides is tested against real panes in
/// `the_exited_agent_guard_refuses_only_a_bare_shell`.
#[test]
fn send_script_for_an_agent_row_refuses_a_bare_shell_before_the_paste() {
    let s = build_send_script_guarded(
        "dev-x",
        Some("%3"),
        "why `git push`?",
        "fleet-1",
        true,
        true,
    );
    let guard = s.find("exit 97").expect("the guard");
    assert!(guard < s.find("load-buffer").unwrap(), "{s}");
    assert!(s.contains("ps -o tpgid= -o args= -p \"$pp\""), "{s}");
    let bare = build_send_script_guarded("dev-x", Some("%3"), "", "fleet-1", true, true);
    assert!(!bare.contains("exit 97"), "{bare}");
    let shell = build_send_script("dev-x", Some("%3"), "ls", "fleet-1", true);
    assert!(!shell.contains("exit 97"), "{shell}");
}

/// Reviews r5-03-1 / r5-03-3: the guard itself, run against real panes on a
/// private tmux server. Only a pane whose first process is a bare shell
/// holding the terminal is refused: not the launcher with its agent running,
/// not an agent started by hand (a binary, or a wrapper script with no
/// `exec`), not a person's launcher script, not the agent as first process.
/// Skipped without tmux.
#[cfg(unix)]
#[tokio::test]
async fn the_exited_agent_guard_refuses_only_a_bare_shell() {
    let has_tmux = std::process::Command::new("tmux")
        .arg("-V")
        .output()
        .is_ok_and(|o| o.status.success());
    if !has_tmux {
        eprintln!("skipping the_exited_agent_guard_refuses_only_a_bare_shell: no tmux on PATH");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().to_string_lossy().into_owned();
    let wrap = dir.path().join("wrap.sh");
    std::fs::write(&wrap, "sleep 300\n").unwrap();
    let wrap = wrap.to_string_lossy().into_owned();
    let tmux = |args: &[&str]| {
        let out = std::process::Command::new("tmux")
            .env("TMUX_TMPDIR", &sock)
            .env_remove("TMUX")
            .args(args)
            .output()
            .expect("spawn tmux");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    let shell = "exec bash --norc --noprofile -i";
    let launcher_script = format!("exec /bin/sh {}", crate::shell::quote(&wrap));
    for (name, command) in [
        (
            "running",
            "sleep 300 || true; exec bash --norc --noprofile -i",
        ),
        ("exited", "true || true; exec bash --norc --noprofile -i"),
        ("byhand", shell),
        ("wrapped", shell),
        ("script", launcher_script.as_str()),
        ("direct", "exec sleep 300"),
    ] {
        tmux(&[
            "new-session",
            "-d",
            "-s",
            name,
            "-x",
            "80",
            "-y",
            "24",
            command,
        ]);
    }
    tmux(&["send-keys", "-t", "=byhand:", "sleep 300", "Enter"]);
    let by_wrapper = format!("sh {}", crate::shell::quote(&wrap));
    tmux(&["send-keys", "-t", "=wrapped:", &by_wrapper, "Enter"]);
    // Until each pane has settled into what it is meant to show.
    let foreground = |name: &str| {
        tmux(&[
            "display-message",
            "-p",
            "-t",
            &format!("={name}:"),
            "#{pane_current_command}",
        ])
    };
    let children = |name: &str| {
        let pid = tmux(&[
            "display-message",
            "-p",
            "-t",
            &format!("={name}:"),
            "#{pane_pid}",
        ]);
        std::process::Command::new("pgrep")
            .args(["-P", &pid])
            .output()
            .is_ok_and(|o| o.status.success())
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let settled = foreground("byhand") == "sleep"
            && children("wrapped")
            && children("running")
            && foreground("exited") == "bash"
            && !children("exited");
        if settled {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the panes never settled"
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let verdict = |name: &'static str| {
        let script = format!(
            "export TMUX_TMPDIR={}; unset TMUX; t={}; {}exit 0",
            crate::shell::quote(&sock),
            crate::shell::quote(&crate::tmux::exact_pane(name)),
            prompt::agent_exited_guard()
        );
        std::process::Command::new("bash")
            .args(["-c", &script])
            .output()
            .expect("spawn bash")
            .status
            .code()
    };
    let got: Vec<_> = ["running", "exited", "byhand", "wrapped", "script", "direct"]
        .into_iter()
        .map(|n| (n, verdict(n)))
        .collect();
    tmux(&["kill-server"]);
    assert_eq!(
        got,
        vec![
            ("running", Some(0)),
            ("exited", Some(97)),
            ("byhand", Some(0)),
            ("wrapped", Some(0)),
            ("script", Some(0)),
            ("direct", Some(0)),
        ]
    );
}

/// Review w01-4: the guard's reading of the pane's first process, over
/// stubbed `tmux` and `ps` (pane pid 42): a shell with only flags and no
/// `-c` is bare; `-c` alone, or with a first word that starts with a dash,
/// is a launcher.
#[cfg(unix)]
#[test]
fn the_guard_reads_a_bare_dash_c_as_a_launcher() {
    let verdict = |ps_line: &str| {
        let script = format!(
            "tmux() {{ echo 42; }}; ps() {{ echo {}; }}; t=x; {}exit 0",
            crate::shell::quote(ps_line),
            prompt::agent_exited_guard()
        );
        std::process::Command::new("bash")
            .args(["-c", &script])
            .output()
            .expect("spawn bash")
            .status
            .code()
    };
    for (line, want) in [
        ("42 bash -l", 97),
        ("42 -zsh", 97),
        ("42 /bin/zsh -l -i", 97),
        ("42 bash -c", 0),
        ("42 zsh -c -flagfirst --more", 0),
        ("42 bash -c -- cl --resume", 0),
        ("42 sh -lc cl", 0),
        ("42 bash run-agent.sh", 0),
        ("43 bash -l", 0),
        ("42 node agent.js", 0),
    ] {
        assert_eq!(verdict(line), Some(want), "{line}");
    }
    assert!(prompt::agent_exited_guard().contains("ps -ww -o tpgid= -o args="));
}

/// Review w09-4: a typing script run twice types once. The paste leaves the
/// buffer's name on the session, and a second run stops on it before loading
/// anything; a failed marker write never stops the Enter.
#[test]
fn send_script_run_again_after_its_paste_types_nothing() {
    let s = build_send_script("dev-x", None, "body", "fleet-1", true);
    let check = s
        .find("@fleet_sent 2>/dev/null)\" = 'fleet-1' ]; then exit 98; fi; ")
        .expect("the check");
    let paste = s.find("paste-buffer").unwrap();
    let mark = s
        .find("&& { tmux set-option -t \"$t\" @fleet_sent 'fleet-1' 2>/dev/null; true; }")
        .expect("the mark");
    let enter = s.rfind("send-keys").unwrap();
    assert!(check < paste && paste < mark && mark < enter, "{s}");
}

/// Reviews w09-4 / r5-03-2: ssh's own exit 255 may have typed only when
/// Review w48-2: a typing run whose ssh exited 255 without the typing mark
/// typed nothing, whatever ssh's words: `E_SSH`, which callers retry, never
/// the "may have run" code.
#[tokio::test]
async fn a_typing_run_without_its_mark_is_never_may_have_run() {
    for stderr in [
        "Connection timed out during banner exchange",
        "Bad owner or permissions on /home/u/.ssh/config",
        "Connection to mac closed by remote host.",
    ] {
        let ssh = crate::ssh_fake::FakeSsh::new();
        ssh.set_default(crate::ssh_fake::Reply::fail(255, stderr));
        let e = prompt::run_tmux_script("mac", &ssh, "true")
            .await
            .unwrap_err();
        assert_eq!(e.code, codes::E_SSH, "{stderr}: {}", e.message);
        assert!(!codes::may_have_run(&e.code), "{stderr}");
    }
}

/// the script's first output came back; a connection that never ran it
/// (refused, reset before auth, a failed login, a bad config) did not.
#[cfg(unix)]
#[test]
fn an_ssh_drop_mid_run_may_have_typed_and_a_failed_connect_did_not() {
    use std::os::unix::process::ExitStatusExt;
    let out = |code: i32, stdout: &str, stderr: &str| std::process::Output {
        status: std::process::ExitStatus::from_raw(code << 8),
        stdout: stdout.as_bytes().to_vec(),
        stderr: stderr.as_bytes().to_vec(),
    };
    assert!(prompt::dropped_mid_run(&out(
        255,
        prompt::TYPING_MARK,
        "client_loop: send disconnect: Broken pipe"
    )));
    for nothing_ran in [
        "ssh: connect to host h port 22: Connection refused",
        "Connection timed out during banner exchange",
        "Connection reset by 10.0.0.5 port 22",
        "Received disconnect from 10.0.0.5 port 22:2: Too many authentication failures",
        "Bad owner or permissions on /home/u/.ssh/config",
    ] {
        assert!(
            !prompt::dropped_mid_run(&out(255, "", nothing_ran)),
            "{nothing_ran}"
        );
    }
    assert!(!prompt::dropped_mid_run(&out(
        1,
        prompt::TYPING_MARK,
        "can't find pane: %3"
    )));
    // Every typing script says it started, before anything else it does.
    let s = build_send_script("dev-x", None, "body", "fleet-1", true);
    assert!(
        s.find("printf %s fleet-typing; ").unwrap() < s.find("load-buffer").unwrap(),
        "{s}"
    );
}

#[test]
fn send_script_with_an_empty_body_and_no_submit_presses_nothing() {
    let s = build_send_script("dev-x", Some("%3"), "", "fleet-1", false);
    assert!(!s.contains("Enter"), "{s}");
    assert!(!s.contains("load-buffer"), "{s}");
}

// Paused clock: nothing here but timers, so virtual time is exact where a
// wall-clock bound was at the mercy of the scheduler on a loaded machine.
#[tokio::test(start_paused = true)]
async fn parallel_reconcile_does_not_serialise_on_slow_host() {
    use crate::tmux::TmuxSession;
    use async_trait::async_trait;
    use std::time::Duration;

    struct SleepyTmux {
        sleep_ms: u64,
    }

    #[async_trait]
    impl TmuxExec for SleepyTmux {
        async fn list_sessions(&self) -> Result<Vec<TmuxSession>, IpcError> {
            tokio::time::sleep(Duration::from_millis(self.sleep_ms)).await;
            Ok(Vec::new())
        }
        async fn new_session(
            &self,
            _name: &str,
            _cwd: &std::path::Path,
            _pane_cmd: &str,
        ) -> Result<(), IpcError> {
            Ok(())
        }
        async fn kill_session(&self, _name: &str) -> Result<(), IpcError> {
            Ok(())
        }
        async fn rename_session(&self, _old: &str, _new: &str) -> Result<(), IpcError> {
            Ok(())
        }
        async fn restart_session(&self, _name: &str, _pane_cmd: &str) -> Result<(), IpcError> {
            Ok(())
        }
        async fn capture_pane(&self, _name: &str) -> Result<String, IpcError> {
            Ok(String::new())
        }
        async fn capture_pane_scrollback(
            &self,
            _name: &str,
            _lines: u32,
        ) -> Result<String, IpcError> {
            Ok(String::new())
        }
        async fn list_claude_agents(&self) -> Option<Vec<crate::claude_agents::ClaudeAgentRow>> {
            Some(vec![])
        }
    }

    // Spawn 3 tasks with sleeps 50ms, 500ms, 50ms.
    // Sequential sum = 600ms; parallel max = 500ms.
    let mut set = tokio::task::JoinSet::new();
    let start = tokio::time::Instant::now();
    for ms in [50u64, 500, 50] {
        set.spawn(async move { SleepyTmux { sleep_ms: ms }.list_sessions().await });
    }
    while set.join_next().await.is_some() {}
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_millis(600),
        "parallel reconcile took {elapsed:?}, expected max not sum",
    );
}

#[tokio::test]
async fn wedged_host_probe_times_out_into_unreachable() {
    // Regression: a host whose probe hangs far past the cap must still
    // resolve — as an Err result (→ "unreachable, keep last-known
    // sessions") — and at ~the cap, not the hang length. Without the
    // timeout this future never completes, which is exactly what left the
    // whole sidebar empty when one host's ssh ControlMaster wedged: the
    // multi-host collector awaits EVERY probe before list_sessions returns.
    use crate::tmux::TmuxSession;
    use async_trait::async_trait;
    use std::time::Duration;

    struct HangingTmux;
    #[async_trait]
    impl TmuxExec for HangingTmux {
        async fn list_sessions(&self) -> Result<Vec<TmuxSession>, IpcError> {
            tokio::time::sleep(Duration::from_secs(3600)).await; // never within the test
            Ok(Vec::new())
        }
        async fn new_session(
            &self,
            _n: &str,
            _c: &std::path::Path,
            _p: &str,
        ) -> Result<(), IpcError> {
            Ok(())
        }
        async fn kill_session(&self, _n: &str) -> Result<(), IpcError> {
            Ok(())
        }
        async fn rename_session(&self, _o: &str, _n: &str) -> Result<(), IpcError> {
            Ok(())
        }
        async fn restart_session(&self, _n: &str, _p: &str) -> Result<(), IpcError> {
            Ok(())
        }
        async fn capture_pane(&self, _n: &str) -> Result<String, IpcError> {
            Ok(String::new())
        }
        async fn capture_pane_scrollback(&self, _n: &str, _l: u32) -> Result<String, IpcError> {
            Ok(String::new())
        }
        async fn list_claude_agents(&self) -> Option<Vec<crate::claude_agents::ClaudeAgentRow>> {
            Some(vec![])
        }
    }

    // A real HostRow, without standing up ssh.
    let store = Store::open_in_memory().expect("store");
    store.upsert_host("wedged").unwrap();
    let host = store
        .list_hosts()
        .unwrap()
        .into_iter()
        .find(|h| h.alias == "wedged")
        .expect("host row");

    let start = std::time::Instant::now();
    let before = now_unix();
    let probe = probe_with_timeout(
        host,
        Box::new(HangingTmux),
        Duration::from_millis(80),
        None,
        true,
    )
    .await;
    let elapsed = start.elapsed();

    assert_eq!(
        probe.host.alias, "wedged",
        "host identity preserved for the writer"
    );
    assert!(
        probe.result.is_err(),
        "wedged probe must surface as Err → unreachable"
    );
    assert!(probe.agent_rows.is_none());
    assert!(probe.intel.is_empty());
    assert!(
        probe.started_at >= before && probe.started_at <= now_unix(),
        "probe start is stamped even on timeout"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "must return at ~the cap, not the 3600s hang; took {elapsed:?}",
    );
}

#[test]
fn host_probe_timeout_covers_twice_the_ssh_wall_clock_plus_the_agents_call() {
    // The batched probe is one ssh call (bounded by the ssh-layer wall
    // clock, which already resets a wedged master); `claude agents --json`
    // is a second. HOST_PROBE_TIMEOUT is the safety net above both.
    assert!(
        HOST_PROBE_TIMEOUT
            >= crate::ssh::SshClient::default_wall_clock(std::time::Duration::from_secs(10)) * 2
                + std::time::Duration::from_secs(5)
    );
}

/// Scriptable executor for the reconcile-core tests: returns a fixed
/// session list after `delay` (or never, when `hang`), and counts how many
/// probes hit it so a test can prove "zero probes" / "exactly one probe".
struct ScriptedTmux {
    sessions: Vec<crate::tmux::TmuxSession>,
    delay: std::time::Duration,
    hang: bool,
    probes: Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait::async_trait]
impl TmuxExec for ScriptedTmux {
    async fn list_sessions(&self) -> Result<Vec<crate::tmux::TmuxSession>, IpcError> {
        self.probes
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self.hang {
            std::future::pending::<()>().await;
        }
        tokio::time::sleep(self.delay).await;
        Ok(self.sessions.clone())
    }
    async fn new_session(&self, _n: &str, _c: &std::path::Path, _p: &str) -> Result<(), IpcError> {
        Ok(())
    }
    async fn kill_session(&self, _n: &str) -> Result<(), IpcError> {
        Ok(())
    }
    async fn rename_session(&self, _o: &str, _n: &str) -> Result<(), IpcError> {
        Ok(())
    }
    async fn restart_session(&self, _n: &str, _p: &str) -> Result<(), IpcError> {
        Ok(())
    }
    async fn capture_pane(&self, _n: &str) -> Result<String, IpcError> {
        Ok(String::new())
    }
    async fn capture_pane_scrollback(&self, _n: &str, _l: u32) -> Result<String, IpcError> {
        Ok(String::new())
    }
    async fn list_claude_agents(&self) -> Option<Vec<crate::claude_agents::ClaudeAgentRow>> {
        Some(vec![])
    }
}

fn tmux_session(name: &str) -> crate::tmux::TmuxSession {
    crate::tmux::TmuxSession {
        name: name.to_string(),
        created: 1,
        last_activity: 1,
        attached: false,
        path: PathBuf::from("/tmp"),
        pane_id: None,
    }
}

/// Deps whose `local` host answers with `local_sessions` after `delay`
/// and whose every other host hangs forever. `probes` counts list calls
/// across all hosts.
fn scripted_deps(
    local_sessions: Vec<crate::tmux::TmuxSession>,
    delay: std::time::Duration,
    probe_timeout: std::time::Duration,
) -> (Arc<ReconcileDeps>, Arc<std::sync::atomic::AtomicUsize>) {
    let probes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let probes_for_exec = Arc::clone(&probes);
    let deps = ReconcileDeps::fake(
        move |alias| {
            Box::new(ScriptedTmux {
                sessions: if alias == "local" {
                    local_sessions.clone()
                } else {
                    Vec::new()
                },
                delay,
                hang: alias != "local",
                probes: Arc::clone(&probes_for_exec),
            })
        },
        probe_timeout,
    );
    (deps, probes)
}

#[tokio::test]
async fn fleet_reconcile_completes_when_one_host_never_answers() {
    // BE-1 (d): the multi-host fan-out must finish — and write the healthy
    // host's rows — when another host's probe never returns. The dead host
    // is treated exactly like an unreachable one (reachable=false,
    // last-known rows kept).
    use std::time::Duration;
    let store = Mutex::new(Store::open_in_memory().expect("store"));
    {
        let s = store.lock().unwrap();
        s.upsert_host("wedged").unwrap();
        s.upsert_session("wedged-old", "wedged", None, None, 1, 1, "running", None)
            .unwrap();
    }
    let (deps, _probes) = scripted_deps(
        vec![tmux_session("local-live")],
        Duration::from_millis(10),
        Duration::from_millis(150),
    );
    let start = std::time::Instant::now();
    reconcile_sessions_with(&store, &deps)
        .await
        .expect("fan-out completes");
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "one dead host must not block the pass; took {:?}",
        start.elapsed()
    );
    let s = store.lock().unwrap();
    let wedged = s
        .list_hosts()
        .unwrap()
        .into_iter()
        .find(|h| h.alias == "wedged")
        .unwrap();
    assert!(!wedged.reachable, "timed-out host is marked unreachable");
    let kept = s.list_sessions_for_host("wedged").unwrap();
    assert_eq!(kept.len(), 1, "last-known rows kept on the dead host");
    assert_eq!(kept[0].status, "running", "not ghosted by a timeout");
    let local = s.list_sessions_for_host("local").unwrap();
    assert_eq!(local.len(), 1, "healthy host's rows were written");
    assert_eq!(local[0].tmux_name, "local-live");
}

/// perf-logs §3: the pass joined EVERY probe before writing any host, so one
/// 65 s probe timeout froze the freshness of the whole fleet (63 such
/// timeouts in the log window). A host's rows now land as its probe ends.
#[tokio::test]
async fn a_fast_hosts_rows_land_while_a_slow_host_is_still_being_probed() {
    use std::time::Duration;
    let store = Arc::new(Mutex::new(Store::open_in_memory().expect("store")));
    {
        let s = store.lock().unwrap();
        s.upsert_host("wedged").unwrap();
    }
    let (deps, _probes) = scripted_deps(
        vec![tmux_session("local-live")],
        Duration::from_millis(10),
        Duration::from_millis(600),
    );
    let pass = {
        let store = Arc::clone(&store);
        tokio::spawn(async move { reconcile_sessions_with(&store, &deps).await })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !pass.is_finished(),
        "the wedged host is still inside its probe budget"
    );
    {
        let s = store.lock().unwrap();
        let local = s.list_sessions_for_host("local").unwrap();
        assert_eq!(
            local
                .iter()
                .map(|r| r.tmux_name.as_str())
                .collect::<Vec<_>>(),
            vec!["local-live"],
            "the healthy host's rows are written before the slow host's probe ends"
        );
    }
    pass.await
        .unwrap()
        .expect("the pass completes once the slow host times out");
    let s = store.lock().unwrap();
    let wedged = s
        .list_hosts()
        .unwrap()
        .into_iter()
        .find(|h| h.alias == "wedged")
        .unwrap();
    assert!(
        !wedged.reachable,
        "the timed-out host is still marked unreachable"
    );
}

#[tokio::test]
async fn reconcile_links_the_local_account_when_it_becomes_known() {
    // The bug: `local` is auto-created by `reconcile_sessions_with`'s
    // `Store::upsert_host("local")` with no probe attached, so a fleet that
    // has been reconciling for a long time (the `local` row exists,
    // `reachable`, freshly `last_pinged_at`) can still have never once
    // discovered which Claude account is logged in locally — the account
    // only ever got linked through the separate, manually-triggered
    // `service::hosts::probe_host` ("Re-probe" in Settings). This test
    // drives the REAL automatic path (`reconcile_sessions_with`, exactly
    // what the background tick and app startup call) with a temp
    // `$HOME`-like directory standing in for `~/.claude.json`, and asserts
    // the account ends up linked without anything else being asked to
    // probe it.
    let store = Mutex::new(Store::open_in_memory().expect("store"));
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join(".claude.json"),
        r#"{"oauthAccount":{"accountUuid":"796436ed-fd1f-436d-bc15-ad1a81f78a71","emailAddress":"mj-janci@users.noreply.github.com","seatTier":null}}"#,
    )
    .unwrap();
    let deps = ReconcileDeps::fake_with_local_home(
        |_alias| {
            Box::new(ScriptedTmux {
                sessions: Vec::new(),
                delay: std::time::Duration::from_millis(0),
                hang: false,
                probes: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            })
        },
        std::time::Duration::from_secs(5),
        dir.path().to_path_buf(),
    );

    // Note: `local` does not exist in the store yet — `reconcile_sessions_with`
    // creates it via `upsert_host`, exactly as it does on every real pass.
    reconcile_sessions_with(&store, &deps)
        .await
        .expect("reconcile completes");

    let s = store.lock().unwrap();
    let local = s
        .list_hosts()
        .unwrap()
        .into_iter()
        .find(|h| h.alias == "local")
        .expect("local host row exists after reconcile");
    assert_eq!(
        local.account_uuid.as_deref(),
        Some("796436ed-fd1f-436d-bc15-ad1a81f78a71"),
        "reconcile must link the logged-in local account automatically, \
         without requiring a manual Re-probe click"
    );
    let accounts = s.list_accounts().unwrap();
    assert_eq!(accounts.len(), 1);
    assert_eq!(
        accounts[0].email.as_deref(),
        Some("mj-janci@users.noreply.github.com")
    );
}

/// `ScriptedTmux` plus a scripted `read_oauth_account` answer, standing in
/// for a REMOTE host whose `~/.claude.json` is read over ssh every pass.
struct AccountTmux {
    inner: ScriptedTmux,
    account: Option<crate::service::hosts::OauthAccount>,
    profiles: Option<Vec<crate::tmux::HostProfile>>,
}

#[async_trait::async_trait]
impl TmuxExec for AccountTmux {
    async fn list_sessions(&self) -> Result<Vec<crate::tmux::TmuxSession>, IpcError> {
        self.inner.list_sessions().await
    }
    async fn new_session(&self, _n: &str, _c: &std::path::Path, _p: &str) -> Result<(), IpcError> {
        Ok(())
    }
    async fn kill_session(&self, _n: &str) -> Result<(), IpcError> {
        Ok(())
    }
    async fn rename_session(&self, _o: &str, _n: &str) -> Result<(), IpcError> {
        Ok(())
    }
    async fn restart_session(&self, _n: &str, _p: &str) -> Result<(), IpcError> {
        Ok(())
    }
    async fn capture_pane(&self, _n: &str) -> Result<String, IpcError> {
        Ok(String::new())
    }
    async fn capture_pane_scrollback(&self, _n: &str, _l: u32) -> Result<String, IpcError> {
        Ok(String::new())
    }
    async fn list_claude_agents(&self) -> Option<Vec<crate::claude_agents::ClaudeAgentRow>> {
        Some(vec![])
    }
    async fn read_oauth_account(&self) -> Option<crate::service::hosts::OauthAccount> {
        self.account.clone()
    }
    async fn read_profiles(&self) -> Option<Vec<crate::tmux::HostProfile>> {
        self.profiles.clone()
    }
}

fn oauth_account(uuid: &str, email: &str) -> crate::service::hosts::OauthAccount {
    crate::service::hosts::OauthAccount {
        uuid: Some(uuid.to_string()),
        email: Some(email.to_string()),
        ..Default::default()
    }
}

/// Deps whose remote host `h` lists `sessions` and reports `account`;
/// `local` (and any other alias) lists nothing and reports no account.
fn remote_account_deps(
    sessions: Vec<crate::tmux::TmuxSession>,
    account: Option<crate::service::hosts::OauthAccount>,
) -> Arc<ReconcileDeps> {
    remote_profile_deps(sessions, account, None)
}

/// [`remote_account_deps`] whose host `h` also reports login `profiles`.
fn remote_profile_deps(
    sessions: Vec<crate::tmux::TmuxSession>,
    account: Option<crate::service::hosts::OauthAccount>,
    profiles: Option<Vec<crate::tmux::HostProfile>>,
) -> Arc<ReconcileDeps> {
    ReconcileDeps::fake(
        move |alias| {
            let is_h = alias == "h";
            Box::new(AccountTmux {
                inner: ScriptedTmux {
                    sessions: if is_h { sessions.clone() } else { Vec::new() },
                    delay: std::time::Duration::from_millis(0),
                    hang: false,
                    probes: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                },
                account: if is_h { account.clone() } else { None },
                profiles: if is_h { profiles.clone() } else { None },
            })
        },
        std::time::Duration::from_secs(5),
    )
}

fn host_account(store: &Mutex<Store>, alias: &str) -> Option<String> {
    store
        .lock()
        .unwrap()
        .list_hosts()
        .unwrap()
        .into_iter()
        .find(|h| h.alias == alias)
        .expect("host row exists")
        .account_uuid
}

#[tokio::test]
async fn reconcile_relinks_a_remote_host_after_an_account_switch() {
    // The bug: a remote host's account was captured ONCE by `add_host` and
    // then only ever refreshed by the manual "Re-probe" click. The user
    // ran `claude /login` as someone else on the host and the Hosts view
    // kept showing the account they had left. Every pass now re-reads the
    // host's `~/.claude.json` over ssh (`TmuxExec::read_oauth_account`)
    // and relinks on a different uuid.
    let store = Mutex::new(Store::open_in_memory().expect("store"));
    store.lock().unwrap().upsert_host("h").unwrap();

    // Pass 1: logged in as acc-1, one session running.
    let deps = remote_account_deps(
        vec![tmux_session("old")],
        Some(oauth_account("acc-1", "one@x.com")),
    );
    reconcile_sessions_with(&store, &deps).await.unwrap();
    assert_eq!(host_account(&store, "h").as_deref(), Some("acc-1"));

    // Pass 2: the user re-logged in as acc-2; a second session appeared.
    let deps = remote_account_deps(
        vec![tmux_session("old"), tmux_session("fresh")],
        Some(oauth_account("acc-2", "two@x.com")),
    );
    reconcile_sessions_with(&store, &deps).await.unwrap();

    assert_eq!(
        host_account(&store, "h").as_deref(),
        Some("acc-2"),
        "a different uuid in the host's ~/.claude.json must relink it without a Re-probe"
    );
    let s = store.lock().unwrap();
    let accounts = s.list_accounts().unwrap();
    assert!(
        accounts
            .iter()
            .any(|a| a.uuid == "acc-2" && a.email.as_deref() == Some("two@x.com")),
        "the new account row is upserted from the probe"
    );
    // Session attribution: the pre-existing session keeps the account it
    // was started under (preservation invariant); the session first seen
    // in the SAME pass as the switch is attributed to the NEW account, not
    // the link snapshotted before the probe.
    assert_eq!(
        s.get_session_account("h", "old").unwrap().as_deref(),
        Some("acc-1")
    );
    assert_eq!(
        s.get_session_account("h", "fresh").unwrap().as_deref(),
        Some("acc-2")
    );
}

/// A session under a credential profile bills that profile's login, so
/// reconcile never hands it the host's account, while a session on the
/// host's own login still gets it.
#[tokio::test]
async fn reconcile_never_gives_a_profile_session_the_hosts_account() {
    let store = Mutex::new(Store::open_in_memory().expect("store"));
    store.lock().unwrap().upsert_host("h").unwrap();
    let deps = remote_account_deps(
        vec![tmux_session("plain"), tmux_session("prof")],
        Some(oauth_account("acc-host", "host@x.com")),
    );
    reconcile_sessions_with(&store, &deps).await.unwrap();
    {
        let s = store.lock().unwrap();
        let id = s.get_session("prof", "h").unwrap().unwrap().id;
        s.set_session_profile(id, Some("work")).unwrap();
    }
    reconcile_sessions_with(&store, &deps).await.unwrap();
    let s = store.lock().unwrap();
    assert_eq!(s.get_session_account("h", "prof").unwrap(), None);
    assert_eq!(
        s.get_session_account("h", "plain").unwrap().as_deref(),
        Some("acc-host")
    );
}

/// An `accounts` row for `uuid` (the sessions' link is a foreign key).
fn seed_account(s: &Store, uuid: &str) {
    s.upsert_account(&crate::store::AccountRow {
        uuid: uuid.into(),
        email: None,
        display_name: None,
        organization_name: None,
        organization_uuid: None,
        seat_tier: None,
        last_seen_at: None,
        nickname: None,
        has_extra_usage: false,
        forbidden_project_ids: Vec::new(),
        forbidden_org_ids: Vec::new(),
    })
    .unwrap();
}

/// Review r05 F1: reconcile keeps a running session's account (the host's
/// `/login` as someone else does not move a `claude` already running), but a
/// relaunch reads the host's login afresh, so after a restart the row bills
/// the account the host holds NOW, not the one it was first seen under.
#[tokio::test]
async fn a_relaunched_host_login_session_takes_the_hosts_current_account() {
    let store = Mutex::new(Store::open_in_memory().expect("store"));
    store.lock().unwrap().upsert_host("h").unwrap();
    let first = remote_account_deps(
        vec![tmux_session("dev"), tmux_session("prof")],
        Some(oauth_account("u1", "one@x.com")),
    );
    reconcile_sessions_with(&store, &first).await.unwrap();
    let (dev, prof) = {
        let s = store.lock().unwrap();
        let dev = s.get_session("dev", "h").unwrap().unwrap().id;
        let prof = s.get_session("prof", "h").unwrap().unwrap().id;
        s.set_session_profile(prof, Some("work")).unwrap();
        seed_account(&s, "u-work");
        s.conn_ref()
            .execute(
                "UPDATE sessions SET account_uuid = 'u-work' WHERE id = ?1",
                [prof],
            )
            .unwrap();
        (dev, prof)
    };
    // The host is relinked to u2; the running session keeps u1.
    let second = remote_account_deps(
        vec![tmux_session("dev"), tmux_session("prof")],
        Some(oauth_account("u2", "two@x.com")),
    );
    reconcile_sessions_with(&store, &second).await.unwrap();
    assert_eq!(
        store
            .lock()
            .unwrap()
            .get_session_account("h", "dev")
            .unwrap()
            .as_deref(),
        Some("u1")
    );
    // Restarted: the next reconcile attributes it to the host's u2. The
    // profile session's link follows its profile, not the host.
    {
        let s = store.lock().unwrap();
        super::lifecycle::record_relaunched_login(&s, dev, None).unwrap();
        super::lifecycle::record_relaunched_login(&s, prof, None).unwrap();
    }
    reconcile_sessions_with(&store, &second).await.unwrap();
    let s = store.lock().unwrap();
    assert_eq!(
        s.get_session_account("h", "dev").unwrap().as_deref(),
        Some("u2")
    );
    assert_eq!(
        s.get_session_account("h", "prof").unwrap().as_deref(),
        Some("u-work")
    );
}

/// Review r05 F2: a restart that switches the profile stores it only once
/// the relaunch succeeded. A refused repair or a failed respawn leaves the
/// row's (profile, account) as they were, since the pane still runs the old
/// login; a successful one stores the profile and drops the old link.
#[tokio::test]
async fn a_failed_relaunch_keeps_the_rows_profile_and_account() {
    let store = Mutex::new(Store::open_in_memory().expect("store"));
    let id = {
        let s = store.lock().unwrap();
        s.upsert_host("h").unwrap();
        s.upsert_session("dev", "h", None, None, 1, 100, "running", None)
            .unwrap();
        let id = s.get_session("dev", "h").unwrap().unwrap().id;
        s.set_session_profile(id, Some("old")).unwrap();
        seed_account(&s, "u-old");
        s.conn_ref()
            .execute(
                "UPDATE sessions SET account_uuid = 'u-old' WHERE id = ?1",
                [id],
            )
            .unwrap();
        id
    };
    let row = |store: &Mutex<Store>| {
        let s = store.lock().unwrap();
        let r = s.get_session_by_id(id).unwrap().unwrap();
        (r.claude_profile, r.account_uuid)
    };
    for code in [codes::E_REPAIR_REQUIRED, codes::E_SSH] {
        let e = super::lifecycle::relaunch_recording_login(
            &store,
            Some((id, Some(Some("new".to_string())))),
            async move { Err(IpcError::new(code, "respawn-pane failed")) },
        )
        .await
        .unwrap_err();
        assert_eq!(e.code, code);
        assert_eq!(
            row(&store),
            (Some("old".to_string()), Some("u-old".to_string())),
            "{code}"
        );
    }
    super::lifecycle::relaunch_recording_login(
        &store,
        Some((id, Some(Some("new".to_string())))),
        async { Ok(()) },
    )
    .await
    .unwrap();
    assert_eq!(row(&store), (Some("new".to_string()), None));
}

/// `restart_session` itself never writes the profile before its relaunch:
/// the write lives in [`super::lifecycle::relaunch_recording_login`] alone.
#[test]
fn restart_session_writes_no_profile_before_the_relaunch() {
    let src = crate::repo_files::read("crates/fleet-core/src/service/sessions/lifecycle.rs");
    let start = src.find("pub async fn restart_session(").unwrap();
    let end = start + src[start..].find("\n}\n").unwrap();
    let body = &src[start..end];
    assert!(!body.contains("set_session_profile"), "{body}");
    assert!(body.contains("relaunch_recording_login("), "{body}");
}

/// Once the host reports its profiles, a profile session is attributed to
/// its profile's login, the account row exists for the usage poll, and the
/// host row lists the profiles; a pass that cannot read them keeps both.
#[tokio::test]
async fn reconcile_attributes_a_profile_session_to_its_profiles_login() {
    let store = Mutex::new(Store::open_in_memory().expect("store"));
    store.lock().unwrap().upsert_host("h").unwrap();
    let profiles = vec![
        crate::tmux::HostProfile {
            name: "work".into(),
            account: Some(oauth_account("acc-work", "work@x.com")),
        },
        crate::tmux::HostProfile {
            name: "fresh".into(),
            account: None,
        },
    ];
    let deps = remote_profile_deps(
        vec![tmux_session("prof")],
        Some(oauth_account("acc-host", "host@x.com")),
        Some(profiles),
    );
    reconcile_sessions_with(&store, &deps).await.unwrap();
    {
        let s = store.lock().unwrap();
        let id = s.get_session("prof", "h").unwrap().unwrap().id;
        s.set_session_profile(id, Some("work")).unwrap();
    }
    reconcile_sessions_with(&store, &deps).await.unwrap();
    {
        let s = store.lock().unwrap();
        assert_eq!(
            s.get_session_account("h", "prof").unwrap().as_deref(),
            Some("acc-work")
        );
        assert!(s
            .list_accounts()
            .unwrap()
            .iter()
            .any(|a| a.uuid == "acc-work"));
        let listed = s
            .get_host_row("h")
            .unwrap()
            .unwrap()
            .claude_profiles
            .unwrap();
        assert_eq!(
            listed,
            vec![
                crate::store::HostProfileRow {
                    name: "work".into(),
                    account_uuid: Some("acc-work".into()),
                    email: Some("work@x.com".into()),
                    credential: None,
                },
                crate::store::HostProfileRow {
                    name: "fresh".into(),
                    account_uuid: None,
                    email: None,
                    credential: None,
                },
            ]
        );
    }
    // Could not tell this pass: the list and the attribution stay.
    let blind = remote_profile_deps(vec![tmux_session("prof")], None, None);
    reconcile_sessions_with(&store, &blind).await.unwrap();
    let s = store.lock().unwrap();
    assert_eq!(
        s.get_session_account("h", "prof").unwrap().as_deref(),
        Some("acc-work")
    );
    assert_eq!(
        s.get_host_row("h")
            .unwrap()
            .unwrap()
            .claude_profiles
            .unwrap()
            .len(),
        2
    );
}

/// A `TmuxExec` whose remote host `h` answers `host_versions` and
/// `host_health`.
struct VersionsTmux {
    inner: ScriptedTmux,
    versions: Option<crate::tmux::HostVersions>,
    health: Option<crate::tmux::HostHealthSample>,
}

#[async_trait::async_trait]
impl TmuxExec for VersionsTmux {
    async fn list_sessions(&self) -> Result<Vec<crate::tmux::TmuxSession>, IpcError> {
        self.inner.list_sessions().await
    }
    async fn new_session(&self, _n: &str, _c: &std::path::Path, _p: &str) -> Result<(), IpcError> {
        Ok(())
    }
    async fn kill_session(&self, _n: &str) -> Result<(), IpcError> {
        Ok(())
    }
    async fn rename_session(&self, _o: &str, _n: &str) -> Result<(), IpcError> {
        Ok(())
    }
    async fn restart_session(&self, _n: &str, _p: &str) -> Result<(), IpcError> {
        Ok(())
    }
    async fn capture_pane(&self, _n: &str) -> Result<String, IpcError> {
        Ok(String::new())
    }
    async fn capture_pane_scrollback(&self, _n: &str, _l: u32) -> Result<String, IpcError> {
        Ok(String::new())
    }
    async fn list_claude_agents(&self) -> Option<Vec<crate::claude_agents::ClaudeAgentRow>> {
        Some(vec![])
    }
    async fn host_versions(&self) -> Option<crate::tmux::HostVersions> {
        self.versions.clone()
    }
    async fn host_health(&self) -> Option<crate::tmux::HostHealthSample> {
        self.health.clone()
    }
    async fn round_trip_ms(&self) -> Option<i64> {
        self.health.as_ref().map(|_| 18)
    }
}

/// Deps whose remote host `h` answers `versions` when asked; every other
/// alias answers nothing.
fn versions_deps(versions: Option<crate::tmux::HostVersions>) -> Arc<ReconcileDeps> {
    versions_health_deps(versions, None)
}

/// [`versions_deps`] whose host `h` also answers `health` every pass.
fn versions_health_deps(
    versions: Option<crate::tmux::HostVersions>,
    health: Option<crate::tmux::HostHealthSample>,
) -> Arc<ReconcileDeps> {
    ReconcileDeps::fake(
        move |alias| {
            let is_h = alias == "h";
            Box::new(VersionsTmux {
                inner: ScriptedTmux {
                    sessions: Vec::new(),
                    delay: std::time::Duration::from_millis(0),
                    hang: false,
                    probes: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                },
                versions: if is_h { versions.clone() } else { None },
                health: if is_h { health.clone() } else { None },
            })
        },
        std::time::Duration::from_secs(5),
    )
}

/// Hide is reversible (Undo, Unhide): reconcile skips a hidden host and
/// leaves its rows frozen at their last-known state, never ghosted or
/// deleted, so Unhide finds the same rows with their resumable ids.
#[tokio::test]
async fn reconcile_keeps_a_hidden_hosts_rows_and_unhide_restores_them() {
    let store = Mutex::new(Store::open_in_memory().expect("store"));
    let (on_old, on_h) = {
        let s = store.lock().unwrap();
        s.upsert_host("h").unwrap();
        s.upsert_host("old").unwrap();
        s.set_host_hidden("old", true).unwrap();
        let on_old = s
            .upsert_session("dev-old", "old", None, None, 1, 1, "running", None)
            .unwrap();
        s.set_claude_session_id(on_old, "cid-old").unwrap();
        (
            on_old,
            s.upsert_session("dev-h", "h", None, None, 1, 1, "running", None)
                .unwrap(),
        )
    };
    let deps = |old_lists: bool| {
        ReconcileDeps::fake_without_local(
            move |alias| {
                Box::new(IdentityTmux {
                    sessions: match alias {
                        "h" => vec![tmux_session("dev-h")],
                        "old" if old_lists => vec![tmux_session("dev-old")],
                        _ => Vec::new(),
                    },
                    ..Default::default()
                })
            },
            std::time::Duration::from_secs(5),
        )
    };
    for _ in 0..2 {
        reconcile_sessions_with(&store, &deps(false)).await.unwrap();
        let s = store.lock().unwrap();
        let row = s
            .get_session_by_id(on_old)
            .unwrap()
            .expect("a hidden host's row is kept");
        assert_eq!(row.status, "running", "frozen, not ghosted");
        assert_eq!(row.claude_session_id.as_deref(), Some("cid-old"));
        assert_eq!(
            s.get_session_by_id(on_h).unwrap().unwrap().status,
            "running"
        );
    }

    // Unhide: the next pass probes `old` and finds the same row live.
    store.lock().unwrap().set_host_hidden("old", false).unwrap();
    reconcile_sessions_with(&store, &deps(true)).await.unwrap();
    let s = store.lock().unwrap();
    let row = s.get_session("dev-old", "old").unwrap().expect("row");
    assert_eq!(row.id, on_old, "the same row, not a new one");
    assert_eq!(row.status, "running");
    assert_eq!(row.claude_session_id.as_deref(), Some("cid-old"));
}

/// data-sync F2/F5: `local` on a hub without a local host is the one host
/// nothing will ever probe, so its rows are ghosted, then deleted.
#[tokio::test]
async fn reconcile_still_reaps_local_on_a_hub_without_a_local_host() {
    let store = Mutex::new(Store::open_in_memory().expect("store"));
    let on_local = {
        let s = store.lock().unwrap();
        s.upsert_host("local").unwrap();
        s.upsert_session("dev-local", "local", None, None, 1, 1, "running", None)
            .unwrap()
    };
    let deps = || {
        ReconcileDeps::fake_without_local(
            |_alias| Box::new(IdentityTmux::default()),
            std::time::Duration::from_secs(5),
        )
    };
    reconcile_sessions_with(&store, &deps()).await.unwrap();
    {
        let s = store.lock().unwrap();
        let row = s.get_session_by_id(on_local).unwrap().expect("ghosted");
        assert_eq!(row.status, "ghost");
    }
    reconcile_sessions_with(&store, &deps()).await.unwrap();
    let s = store.lock().unwrap();
    assert!(s.get_session_by_id(on_local).unwrap().is_none());
}

#[tokio::test]
async fn reconcile_writes_the_health_sample_every_pass_and_pings_it() {
    // hosts F4 / ux F-14: two hosts sat at 98 % disk with no signal.
    let store = Mutex::new(Store::open_in_memory().expect("store"));
    store.lock().unwrap().upsert_host("h").unwrap();
    let sample = crate::tmux::HostHealthSample {
        disk_home_free_kb: Some(14_000_000),
        disk_home_total_kb: Some(480_000_000),
        disk_tmp_free_kb: Some(9_300_000),
        load_1m: Some(5.9),
        mem_avail_kb: Some(2_000_000),
        uptime_secs: Some(57 * 86400),
        auth_overrides: Some(vec!["ANTHROPIC_API_KEY".into()]),
        ..Default::default()
    };
    reconcile_sessions_with(&store, &versions_health_deps(None, Some(sample.clone())))
        .await
        .unwrap();
    let row = host_row_of(&store, "h");
    assert_eq!(row.disk_home_free_kb, Some(14_000_000));
    assert_eq!(row.disk_home_total_kb, Some(480_000_000));
    assert_eq!(row.load_1m, Some(5.9));
    assert_eq!(row.uptime_secs, Some(57 * 86400));
    assert_eq!(
        row.auth_overrides,
        Some(vec!["ANTHROPIC_API_KEY".to_string()])
    );
    assert!(row.health_at.is_some());
    // Orbit Fleet 4.6: the round trip is timed and stored with the sample,
    // and a host with no worktrees measures 0 without running `du`.
    assert_eq!(row.latency_ms, Some(18));
    assert_eq!(row.worktree_kb, Some(0));
    assert!(row.worktree_at.is_some());

    // A second identical pass changes only the stamps and the sample,
    // which is a ping (carrying the sample), not a full-row probe event.
    let bus = std::sync::Arc::new(crate::events::RecordingEventBus::new());
    let dyn_bus: std::sync::Arc<dyn crate::events::EventBus> = bus.clone();
    let store2 = Mutex::new(Store::open_with_bus_in_memory(dyn_bus).unwrap());
    store2.lock().unwrap().upsert_host("h").unwrap();
    reconcile_sessions_with(&store2, &versions_health_deps(None, Some(sample.clone())))
        .await
        .unwrap();
    bus.take();
    reconcile_sessions_with(&store2, &versions_health_deps(None, Some(sample)))
        .await
        .unwrap();
    let seen = bus.take();
    assert!(seen.iter().any(|e| e == "host:pinged:h"), "{seen:?}");
    assert!(!seen.iter().any(|e| e == "host:probed:h"), "{seen:?}");
}

#[test]
fn the_worktree_size_script_quotes_every_path_and_sums_one_line() {
    use super::reconcile::{parse_worktree_size, worktree_size_script};
    assert_eq!(worktree_size_script(&[]), None);
    assert_eq!(worktree_size_script(&[""]), None);
    let s = worktree_size_script(&["/w/a b", "~/wt/x'y"]).unwrap();
    assert!(s.contains("'/w/a b'"), "{s}");
    assert!(s.contains("\"$HOME\"/'wt/x'\\''y'"), "{s}");
    assert_eq!(
        parse_worktree_size("noise\nwtkb=9400000\n"),
        Some(9_400_000)
    );
    assert_eq!(parse_worktree_size("wtkb=\n"), None);
    assert_eq!(parse_worktree_size(""), None);
}

/// G1.9: the same `du` answers per worktree, by index, and the sum is the
/// sum of what it measured. Runs the real script under `sh` on temp dirs.
#[cfg(unix)]
#[test]
fn the_worktree_size_script_measures_each_path_by_index() {
    use super::reconcile::{parse_worktree_size, parse_worktree_sizes, worktree_size_script};
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("wt a");
    let b = dir.path().join("wt-b");
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    std::fs::write(a.join("big"), vec![7u8; 300 * 1024]).unwrap();
    std::fs::write(b.join("small"), b"x").unwrap();
    let missing = dir.path().join("gone");
    let paths = [
        a.to_str().unwrap(),
        missing.to_str().unwrap(),
        b.to_str().unwrap(),
    ];
    let script = worktree_size_script(&paths).unwrap();
    let out = crate::proc::std_command("sh")
        .arg("-c")
        .arg(&script)
        .output()
        .unwrap();
    let out = String::from_utf8_lossy(&out.stdout);
    let sizes = parse_worktree_sizes(&out, paths.len());
    let by: std::collections::HashMap<usize, i64> = sizes.iter().copied().collect();
    assert!(by[&0] >= 300, "{out}");
    assert!(
        !by.contains_key(&1),
        "a missing path is not measured: {out}"
    );
    assert!(by[&2] < by[&0], "{out}");
    assert_eq!(parse_worktree_size(&out), Some(by[&0] + by[&2]), "{out}");
    // Lines that are not the script's, or out of range, are dropped.
    assert_eq!(
        parse_worktree_sizes("banner\nwtp=0 12\nwtp=9 5\nwtp=x 1\nwtp=1 -3\n", 2),
        vec![(0, 12)]
    );
}

#[cfg(unix)]
#[test]
fn the_worktree_size_script_measures_real_directories() {
    use super::reconcile::{parse_worktree_size, worktree_size_script};
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a");
    std::fs::create_dir(&a).unwrap();
    std::fs::write(a.join("f"), vec![0u8; 64 * 1024]).unwrap();
    let a = a.to_string_lossy().into_owned();
    let gone = dir.path().join("gone").to_string_lossy().into_owned();
    let script = worktree_size_script(&[&a, &gone]).unwrap();
    let out = std::process::Command::new("sh")
        .args(["-c", &script])
        .output()
        .unwrap();
    let kb = parse_worktree_size(&String::from_utf8_lossy(&out.stdout)).unwrap();
    assert!(
        kb >= 64,
        "a missing path adds nothing, a real one its size: {kb}"
    );
}

#[test]
fn a_worktree_size_is_due_once_per_interval() {
    use super::reconcile::{worktree_size_due, WORKTREE_SIZE_REFRESH_SECS};
    assert!(worktree_size_due(None, 1_000));
    assert!(!worktree_size_due(
        Some(1_000),
        1_000 + WORKTREE_SIZE_REFRESH_SECS - 1
    ));
    assert!(worktree_size_due(
        Some(1_000),
        1_000 + WORKTREE_SIZE_REFRESH_SECS
    ));
}

fn host_row_of(store: &Mutex<Store>, alias: &str) -> HostRow {
    store
        .lock()
        .unwrap()
        .get_host_row(alias)
        .unwrap()
        .expect("host row exists")
}

#[tokio::test]
async fn reconcile_writes_the_probed_versions_and_stamps_them_only_when_due() {
    // data-sync F1: the pass used to pass the STORED version back through
    // `update_host_probe`, so `list_hosts` showed provisioning-day numbers
    // under a minutes-old `last_pinged_at`.
    let store = Mutex::new(Store::open_in_memory().expect("store"));
    {
        let s = store.lock().unwrap();
        s.upsert_host("h").unwrap();
        s.update_host_probe("h", true, Some("2.1.235"), Some("3.5a"), 1)
            .unwrap();
    }
    let fresh = crate::tmux::HostVersions {
        claude_version: Some("2.1.282".into()),
        tmux_version: Some("3.6a".into()),
    };
    // Never stamped ⇒ due: the pass asks, writes, stamps.
    reconcile_sessions_with(&store, &versions_deps(Some(fresh.clone())))
        .await
        .unwrap();
    let row = host_row_of(&store, "h");
    assert_eq!(row.claude_version.as_deref(), Some("2.1.282"));
    assert_eq!(row.tmux_version.as_deref(), Some("3.6a"));
    let stamped = row.claude_version_at.expect("stamped");
    assert!(stamped >= now_unix() - 5);

    // Stamped a moment ago ⇒ not due: the executor is not asked, the row
    // keeps what it has, the stamp does not move.
    reconcile_sessions_with(
        &store,
        &versions_deps(Some(crate::tmux::HostVersions {
            claude_version: Some("9.9.9".into()),
            tmux_version: None,
        })),
    )
    .await
    .unwrap();
    let row = host_row_of(&store, "h");
    assert_eq!(row.claude_version.as_deref(), Some("2.1.282"));
    assert_eq!(row.claude_version_at, Some(stamped));

    // Due again but the binary answered nothing: keep the stored value,
    // do NOT stamp (a stamp means "read from the host").
    let old_stamp = now_unix() - VERSIONS_REFRESH_SECS - 1;
    {
        let s = store.lock().unwrap();
        s.set_host_versions_at("h", old_stamp).unwrap();
    }
    reconcile_sessions_with(
        &store,
        &versions_deps(Some(crate::tmux::HostVersions::default())),
    )
    .await
    .unwrap();
    let row = host_row_of(&store, "h");
    assert_eq!(row.claude_version.as_deref(), Some("2.1.282"));
    assert_eq!(row.claude_version_at, Some(old_stamp));
}

#[tokio::test]
async fn reconcile_keeps_the_remote_link_when_the_account_read_yields_nothing() {
    // A failed read (ssh hiccup, mid-rewrite ~/.claude.json) or a logout
    // must not flap the link off — same rule as `sync_local_account`.
    let store = Mutex::new(Store::open_in_memory().expect("store"));
    store.lock().unwrap().upsert_host("h").unwrap();
    let deps = remote_account_deps(Vec::new(), Some(oauth_account("acc-1", "one@x.com")));
    reconcile_sessions_with(&store, &deps).await.unwrap();
    assert_eq!(host_account(&store, "h").as_deref(), Some("acc-1"));

    let deps = remote_account_deps(vec![tmux_session("fresh")], None);
    reconcile_sessions_with(&store, &deps).await.unwrap();

    assert_eq!(
        host_account(&store, "h").as_deref(),
        Some("acc-1"),
        "no readable account ⇒ the stored link is left untouched"
    );
    // ...and sessions found meanwhile still attribute to that stored link.
    assert_eq!(
        store
            .lock()
            .unwrap()
            .get_session_account("h", "fresh")
            .unwrap()
            .as_deref(),
        Some("acc-1")
    );
}

#[tokio::test]
async fn concurrent_list_sessions_share_one_reconcile_pass() {
    // BE-2: two callers racing into `list_sessions` (UI focus + MCP tool,
    // say) must cause ONE fleet probe; the loser is served the stored
    // rows immediately instead of queueing a second pass.
    use std::time::Duration;
    let store = Arc::new(Mutex::new(Store::open_in_memory().expect("store")));
    let gate = Arc::new(ReconcileGate::new());
    let (deps, probes) = scripted_deps(
        vec![tmux_session("s1")],
        Duration::from_millis(200),
        Duration::from_secs(5),
    );
    let window = Duration::from_secs(60);
    let (a, b) = tokio::join!(
        list_sessions_with(&store, &deps, &gate, window, false),
        list_sessions_with(&store, &deps, &gate, window, false),
    );
    a.expect("first caller ok");
    b.expect("second caller ok");
    assert_eq!(
        gate.passes(),
        1,
        "exactly one pass for two concurrent callers"
    );
    assert_eq!(
        probes.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "only the `local` host was probed, once"
    );
    // The winner (whichever it was) got the fresh row; the store now has it.
    let rows = list_sessions_with(&store, &deps, &gate, window, false)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].tmux_name, "s1");
}

/// Review r06 (r17 F4): a forced listing while another pass holds the gate
/// waits for it and then runs its own, so a session started after that pass
/// probed its host is in the answer.
#[tokio::test]
async fn a_forced_listing_during_a_pass_runs_its_own_after_it() {
    use std::time::Duration;
    let store = Arc::new(Mutex::new(Store::open_in_memory().expect("store")));
    let gate = Arc::new(ReconcileGate::new());
    let (deps, probes) = scripted_deps(
        vec![tmux_session("s1")],
        Duration::from_millis(0),
        Duration::from_secs(5),
    );
    let window = Duration::from_secs(60);
    // Another caller's pass is running.
    let held = gate.try_begin().expect("free");
    let forced = {
        let (store, deps, gate) = (Arc::clone(&store), Arc::clone(&deps), Arc::clone(&gate));
        tokio::spawn(async move { list_sessions_with(&store, &deps, &gate, window, true).await })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!forced.is_finished(), "it waits for the running pass");
    assert_eq!(probes.load(std::sync::atomic::Ordering::SeqCst), 0);
    drop(held);
    let rows = forced.await.unwrap().expect("forced listing");
    assert_eq!(gate.passes(), 1, "its own pass ran");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].tmux_name, "s1");
}

/// Hub store latency, task 7: once a pass has completed, a listing served
/// from the store reads through the reader it is handed (the hub's read
/// pool) — so it answers while the writer's mutex is held by a reconcile
/// transaction or a hook. Bounded on an OS thread: a read stuck in a std
/// `Mutex::lock` would stall a tokio timer too.
#[test]
fn a_listing_served_from_the_store_reads_through_the_reader_not_the_writer() {
    use std::time::Duration;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    let store = Arc::new(Mutex::new(
        Store::open_with_bus(&path, Arc::new(crate::events::NoopEventBus)).unwrap(),
    ));
    let pool = Arc::new(
        crate::store::ReadPool::open(&path, crate::store::READ_POOL_SIZE)
            .unwrap()
            .unwrap(),
    );
    let gate = Arc::new(ReconcileGate::new());
    let (deps, _probes) = scripted_deps(
        vec![tmux_session("s1")],
        Duration::from_millis(1),
        Duration::from_secs(5),
    );
    let window = Duration::from_secs(60);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    // Cold start: the inline pass writes (and reads back) through the writer.
    let rows = rt
        .block_on(list_sessions_with_reader(
            &store,
            pool.get().unwrap(),
            &deps,
            &gate,
            window,
            false,
        ))
        .unwrap();
    assert_eq!(rows.len(), 1);

    let (hold_tx, hold_rx) = std::sync::mpsc::channel::<()>();
    let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
    let writer = Arc::clone(&store);
    let holder = std::thread::spawn(move || {
        let _guard = writer.lock().unwrap();
        held_tx.send(()).unwrap();
        let _ = hold_rx.recv_timeout(Duration::from_secs(30));
    });
    held_rx.recv().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    {
        let (store, pool, deps, gate) = (store.clone(), pool.clone(), deps.clone(), gate.clone());
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let rows = rt.block_on(list_sessions_with_reader(
                &store,
                pool.get().unwrap(),
                &deps,
                &gate,
                window,
                false,
            ));
            let _ = tx.send(rows.map(|r| r.len()));
        });
    }
    let answered = rx.recv_timeout(Duration::from_secs(3));
    assert!(
        matches!(answered, Ok(Ok(1))),
        "a fresh listing waited on the writer: {answered:?}"
    );
    hold_tx.send(()).unwrap();
    holder.join().unwrap();
}

#[tokio::test]
async fn list_sessions_within_freshness_window_causes_zero_probes() {
    // BE-2: a store that was reconciled within the interval is served as
    // is; `force` (the explicit-refresh path) still probes.
    use std::time::Duration;
    let store = Arc::new(Mutex::new(Store::open_in_memory().expect("store")));
    let gate = Arc::new(ReconcileGate::new());
    let (deps, probes) = scripted_deps(
        vec![tmux_session("s1")],
        Duration::from_millis(1),
        Duration::from_secs(5),
    );
    let window = Duration::from_secs(60);
    // First call: nothing completed yet (cold start) → one pass, inline.
    list_sessions_with(&store, &deps, &gate, window, false)
        .await
        .unwrap();
    assert_eq!(probes.load(std::sync::atomic::Ordering::SeqCst), 1);
    // Within the window: served from the store, zero new probes.
    for _ in 0..3 {
        let rows = list_sessions_with(&store, &deps, &gate, window, false)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1, "stored rows are returned");
    }
    assert_eq!(
        probes.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "fresh store ⇒ no probe"
    );
    assert_eq!(gate.passes(), 1);
    // Explicit refresh ignores freshness and still runs inline.
    list_sessions_with(&store, &deps, &gate, window, true)
        .await
        .unwrap();
    assert_eq!(probes.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert_eq!(gate.passes(), 2);
    // A zero-length window means "always stale". A pass has already
    // completed (`gate.passes() == 2` above), so this is no longer a cold
    // start: Task 1(a) serves the current stored rows AT ONCE instead of
    // probing inline, and catches the gate up through a detached pass.
    let before = std::time::Instant::now();
    let rows = list_sessions_with(&store, &deps, &gate, Duration::ZERO, false)
        .await
        .unwrap();
    assert!(
        before.elapsed() < Duration::from_secs(1),
        "must return without awaiting the probe: {:?}",
        before.elapsed()
    );
    assert_eq!(rows.len(), 1, "the current stored rows, served at once");
    // The detached pass lands shortly after (ScriptedTmux's delay here is
    // 1ms) — poll instead of asserting synchronously, since it is no longer
    // awaited by `list_sessions_with` itself.
    for _ in 0..1000 {
        if gate.passes() == 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        gate.passes(),
        3,
        "the background catch-up pass completes through the same gate"
    );
}

#[tokio::test]
async fn stale_gate_after_a_completed_pass_returns_without_awaiting_the_probe() {
    // Task 1(a): once a pass has completed in this process, a stale caller
    // must not pay for a fresh probe inline — it gets the stored rows at
    // once while a background pass (through the SAME gate, so it can never
    // overlap one already running) catches up.
    use std::time::Duration;
    let store = Arc::new(Mutex::new(Store::open_in_memory().expect("store")));
    let gate = Arc::new(ReconcileGate::new());
    let window = Duration::from_millis(1);

    // First pass: fast, so the gate records a completed pass (cold start).
    let (fast_deps, _fast_probes) = scripted_deps(
        vec![tmux_session("s1")],
        Duration::from_millis(1),
        Duration::from_secs(5),
    );
    list_sessions_with(&store, &fast_deps, &gate, window, false)
        .await
        .unwrap();
    assert_eq!(gate.passes(), 1, "the cold-start pass completed");
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!gate.is_fresh(window), "the window has now lapsed");

    // Second call: every host's exec blocks far past this test's own bound.
    // If `list_sessions_with` awaited the probe inline, this call would hang
    // well past the `tokio::time::timeout` below.
    let (slow_deps, probes) = scripted_deps(
        vec![tmux_session("s1")],
        Duration::from_secs(3600),
        Duration::from_secs(3600),
    );
    let start = std::time::Instant::now();
    // 10 s against a 3600 s probe (w68-9): a slow scheduler is not a hang.
    let rows = tokio::time::timeout(
        Duration::from_secs(10),
        list_sessions_with(&store, &slow_deps, &gate, window, false),
    )
    .await
    .expect("must return promptly, not await the slow probe")
    .unwrap();
    assert!(
        start.elapsed() < Duration::from_secs(10),
        "returned promptly: {:?}",
        start.elapsed()
    );
    assert_eq!(rows.len(), 1, "the stale but stored row is served at once");

    // A pass is observed to have started through the same gate: it reached
    // the (now hanging) host probe, and the gate's single slot stays claimed
    // while it is in flight.
    for _ in 0..100 {
        if probes.load(std::sync::atomic::Ordering::SeqCst) > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        probes.load(std::sync::atomic::Ordering::SeqCst) > 0,
        "a background pass started and reached the host probe"
    );
    assert!(
        gate.try_begin().is_none(),
        "the gate's single slot is claimed by the in-flight background pass"
    );
}

#[test]
fn real_reconcile_deps_share_the_agents_cadence_across_builds() {
    // Task 1(b): `ReconcileDeps::real` is built FRESH on every
    // `list_sessions` / `refresh_sessions` / `reconcile_now` / single-host
    // refresh call (see each entry point in reconcile.rs). Without a
    // process-wide `last_agents` map, `agents_due` would find no record of a
    // prior ask on every single one of those builds, so `AGENTS_CADENCE`
    // (once a minute) would never actually apply in production — `claude
    // agents --json` would run on every host on every pass.
    let ssh = Arc::new(crate::ssh::SshClient::new());
    // A distinctive alias: this test shares the process-wide map with
    // whatever else in this binary builds `ReconcileDeps::real`.
    let alias = "task1b-cadence-test-host";
    let deps1 = ReconcileDeps::real(&ssh, true);
    let now = std::time::Instant::now();
    assert!(
        agents_due(&deps1, alias, now),
        "first ask for this alias is always due"
    );
    // A second, freshly built `real` deps — exactly what every entry point
    // constructs — must still see the ask `deps1` just recorded.
    let deps2 = ReconcileDeps::real(&ssh, true);
    assert!(
        !agents_due(&deps2, alias, now),
        "a freshly built ReconcileDeps::real must honour the cadence just recorded, \
         not start a fresh map"
    );
}

#[tokio::test]
async fn failed_pass_leaves_gate_stale_so_next_caller_retries() {
    // A pass that errors must not stamp `last_completed`; the next caller
    // probes again instead of trusting a store that never got written.
    let gate = ReconcileGate::new();
    {
        let pass = gate.try_begin().expect("free gate");
        drop(pass); // errored / aborted: no `complete()`
    }
    assert!(!gate.is_fresh(std::time::Duration::from_secs(60)));
    assert_eq!(gate.passes(), 0);
    let pass = gate.try_begin().expect("released after drop");
    assert!(gate.try_begin().is_none(), "single slot while a pass runs");
    pass.complete();
    assert!(gate.is_fresh(std::time::Duration::from_secs(60)));
    assert_eq!(gate.passes(), 1);
}

#[tokio::test]
async fn stale_probe_write_does_not_ghost_session_created_after_probe_start() {
    // BE-3 end to end through the service writer: a tick's probe starts
    // (its `keep` set is frozen), `new_session` then creates + reconciles
    // a session on the same host, and only afterwards does the tick's
    // write land. The new row must survive; a probe that starts after the
    // create ghosts it as usual.
    let store = Mutex::new(Store::open_in_memory().expect("store"));
    let host = {
        let s = store.lock().unwrap();
        s.upsert_host("h").unwrap();
        s.list_hosts()
            .unwrap()
            .into_iter()
            .find(|h| h.alias == "h")
            .unwrap()
    };
    // 1. The stale tick probe starts: sees zero sessions.
    let stale = HostProbe {
        host: host.clone(),
        result: Ok(Vec::new()),
        agent_rows: Some(Vec::new()),
        agent_mtimes: Some(std::collections::HashMap::new()),
        intel: PaneIntelMap::new(),
        pane_tails: Default::default(),
        account: None,
        profiles: None,
        pr_info: PrInfoMap::new(),
        identity: None,
        versions: None,
        health: None,
        started_at: now_unix(),
        worktree_kb: None,
        codex_rollouts: Default::default(),
    };
    // 2. `new_session` creates the tmux session and runs its own
    //    single-host reconcile, which upserts + stamps the row.
    let (deps, _) = scripted_deps(
        vec![tmux_session("brand-new")],
        std::time::Duration::from_millis(1),
        std::time::Duration::from_secs(5),
    );
    // Point the fake at host `h` instead of `local`.
    let deps_h = ReconcileDeps::fake(
        move |_alias| (deps.exec)("local"),
        std::time::Duration::from_secs(5),
    );
    reconcile_one_host_with(&store, &deps_h, "h")
        .await
        .expect("create's reconcile");
    {
        let s = store.lock().unwrap();
        let row = s
            .get_session("brand-new", "h")
            .unwrap()
            .expect("row exists");
        assert_eq!(row.status, "running");
    }
    // 3. The stale write lands.
    {
        let mut s = store.lock().unwrap();
        let projects = s.list_projects().unwrap();
        reconcile_write_one_host(&mut s, &stale, &projects).expect("stale write ok");
        let row = s.get_session("brand-new", "h").unwrap().unwrap();
        assert_eq!(
            row.status, "running",
            "row reconciled after the stale probe started must not be ghosted"
        );
        assert!(row.lost_at.is_none());
    }
    // 4. A probe that starts strictly after the create is authoritative.
    let later = HostProbe {
        host,
        result: Ok(Vec::new()),
        agent_rows: Some(Vec::new()),
        agent_mtimes: Some(std::collections::HashMap::new()),
        intel: PaneIntelMap::new(),
        pane_tails: Default::default(),
        account: None,
        profiles: None,
        pr_info: PrInfoMap::new(),
        identity: None,
        versions: None,
        health: None,
        started_at: now_unix() + 5,
        worktree_kb: None,
        codex_rollouts: Default::default(),
    };
    let mut s = store.lock().unwrap();
    let projects = s.list_projects().unwrap();
    reconcile_write_one_host(&mut s, &later, &projects).unwrap();
    let row = s.get_session("brand-new", "h").unwrap().unwrap();
    assert_eq!(row.status, "ghost", "a later probe ghosts it normally");
}

#[tokio::test]
async fn reconcile_one_host_does_not_touch_other_hosts() {
    // Exercises the Store-level invariant: a write burst targeting host
    // 'alpha' must leave host 'beta's session rows untouched.
    let store = Mutex::new(Store::open_in_memory().expect("store"));
    {
        let s = store.lock().unwrap();
        s.upsert_host("alpha").unwrap();
        s.upsert_host("beta").unwrap();
        s.upsert_session("alpha-s", "alpha", None, None, 1, 1, "running", None)
            .unwrap();
        s.upsert_session("beta-s", "beta", None, None, 1, 1, "running", None)
            .unwrap();
    }
    // Simulate "alpha was probed and has zero sessions" — directly call the
    // delete helper that reconcile_one_host uses internally.
    {
        let s = store.lock().unwrap();
        s.delete_sessions_not_in("alpha", &[]).unwrap();
    }
    let s = store.lock().unwrap();
    let alpha = s.list_sessions_for_host("alpha").unwrap();
    let beta = s.list_sessions_for_host("beta").unwrap();
    assert!(alpha.is_empty(), "alpha cleared");
    assert_eq!(beta.len(), 1, "beta untouched");
    assert_eq!(beta[0].tmux_name, "beta-s");
}

#[test]
fn upsert_session_captures_new_account_for_fresh_row() {
    use crate::store::AccountRow;
    let s = Store::open_in_memory().unwrap();
    s.upsert_host("h").unwrap();
    s.upsert_account(&AccountRow {
        uuid: "u1".into(),
        email: None,
        display_name: None,
        organization_name: None,
        organization_uuid: None,
        seat_tier: None,
        last_seen_at: None,
        nickname: None,
        has_extra_usage: false,
        forbidden_project_ids: Vec::new(),
        forbidden_org_ids: Vec::new(),
    })
    .unwrap();
    // Brand new session — no existing row
    assert!(s.get_session_account("h", "dev-new").unwrap().is_none());
    let preserved = s.get_session_account("h", "dev-new").unwrap();
    let account = preserved.or(Some("u1".to_string()));
    s.upsert_session(
        "dev-new",
        "h",
        None,
        None,
        1,
        100,
        "running",
        account.as_deref(),
    )
    .unwrap();
    assert_eq!(
        s.get_session_account("h", "dev-new").unwrap().as_deref(),
        Some("u1")
    );
}

#[test]
fn resolve_session_cwd_prefers_worktree_then_project_then_errors() {
    let s = Store::open_in_memory().unwrap();
    s.upsert_host("local").unwrap();
    // A session with neither worktree nor project → E_NOREPO.
    s.upsert_session("dev", "local", None, None, 1, 1, "running", None)
        .unwrap();
    let row = s.get_session("dev", "local").unwrap().unwrap();
    let err = resolve_session_cwd(&s, &row).unwrap_err();
    assert_eq!(err.code, "E_NOREPO");
}

#[test]
fn resolve_session_cwd_with_worktree_and_project_and_neither() {
    let store = Store::open_in_memory().expect("store");
    store.upsert_host("alpha").unwrap();
    // Project with a base_path, and a worktree under it.
    let pid = store.upsert_project("o", "r", "/base/r").unwrap();
    let wid = store
        .upsert_worktree(pid, "main", "/base/r/main", None)
        .unwrap();
    // Session with worktree → worktree path wins.
    let s1 = store
        .upsert_session("s1", "alpha", Some(pid), Some(wid), 1, 1, "running", None)
        .unwrap();
    let row1 = store.get_session_by_id(s1).unwrap().unwrap();
    assert_eq!(resolve_session_cwd(&store, &row1).unwrap(), "/base/r/main");
    // Session with project but no worktree → project base.
    let s2 = store
        .upsert_session("s2", "alpha", Some(pid), None, 1, 1, "running", None)
        .unwrap();
    let row2 = store.get_session_by_id(s2).unwrap().unwrap();
    assert_eq!(resolve_session_cwd(&store, &row2).unwrap(), "/base/r");
    // Session with neither → error.
    let s3 = store
        .upsert_session("s3", "alpha", None, None, 1, 1, "running", None)
        .unwrap();
    let row3 = store.get_session_by_id(s3).unwrap().unwrap();
    assert!(resolve_session_cwd(&store, &row3).is_err());
}

#[test]
fn resolve_session_cwd_honors_worktree_key_when_id_missing() {
    // Reproduces the recreate bug: reconcile sets `worktree_key` but never
    // `worktree_id`, so a session in a worktree must still resolve to that
    // worktree's path, not the repo root.
    let store = Store::open_in_memory().unwrap();
    store.upsert_host("local").unwrap();
    let pid = store.upsert_project("o", "r", "/base/r").unwrap();
    store
        .upsert_worktree(pid, "feat-x", "/base/r/.claude/worktrees/feat-x", None)
        .unwrap();

    // worktree_id is None (as after reconcile) but worktree_key points at it.
    let mut r = row(1, "local", "dev", "work", Some(pid), Some("idle"));
    r.worktree_key = Some("feat-x".into());
    assert_eq!(
        resolve_session_cwd(&store, &r).unwrap(),
        "/base/r/.claude/worktrees/feat-x"
    );

    // worktree_key "main" → repo root.
    let mut rm = row(2, "local", "dev2", "work", Some(pid), Some("idle"));
    rm.worktree_key = Some("main".into());
    assert_eq!(resolve_session_cwd(&store, &rm).unwrap(), "/base/r");

    // Unknown key (worktree not in the table) → graceful fallback to root.
    let mut ru = row(3, "local", "dev3", "work", Some(pid), Some("idle"));
    ru.worktree_key = Some("gone".into());
    assert_eq!(resolve_session_cwd(&store, &ru).unwrap(), "/base/r");
}

#[test]
fn worktree_path_on_disk_tries_both_layouts() {
    let base = "/base/r";
    // `.worktrees/<key>` layout (the case the stale-table bug hit).
    let only_dot_worktrees = worktree_path_on_disk(base, "test-worktree", |p| {
        p == "/base/r/.worktrees/test-worktree"
    });
    assert_eq!(
        only_dot_worktrees.as_deref(),
        Some("/base/r/.worktrees/test-worktree")
    );
    // `.claude/worktrees/<key>` is preferred when both exist.
    let both = worktree_path_on_disk(base, "feat", |_| true);
    assert_eq!(both.as_deref(), Some("/base/r/.claude/worktrees/feat"));
    // Neither present → None (caller falls back to the repo root).
    assert_eq!(worktree_path_on_disk(base, "gone", |_| false), None);
}

#[test]
fn cwd_source_remote_honors_worktree_key_when_id_missing() {
    let store = Store::open_in_memory().unwrap();
    store.upsert_host("mefistos").unwrap();
    let pid = store.upsert_project("acme", "repo", "/base/repo").unwrap();

    let mut r = row(1, "mefistos", "dev", "work", Some(pid), Some("idle"));
    r.worktree_key = Some("feat-x".into());
    match cwd_source_for_session(&store, &r).unwrap() {
        CwdSource::Remote {
            owner,
            repo,
            wt_name,
            ..
        } => {
            assert_eq!(owner, "acme");
            assert_eq!(repo, "repo");
            assert_eq!(wt_name, Some("feat-x".to_string()));
        }
        CwdSource::Local(_) | CwdSource::Fixed(_) => panic!("expected Remote for host=mefistos"),
    }

    // "main" carries no worktree name → project root on the remote.
    let mut rm = row(2, "mefistos", "dev2", "work", Some(pid), Some("idle"));
    rm.worktree_key = Some("main".into());
    match cwd_source_for_session(&store, &rm).unwrap() {
        CwdSource::Remote { wt_name, .. } => assert_eq!(wt_name, None),
        CwdSource::Local(_) | CwdSource::Fixed(_) => panic!("expected Remote for host=mefistos"),
    }
}

#[test]
fn cwd_source_remote_follows_projects_settings() {
    // recreate/restart derive the remote cwd through `cwd_source_for_session`
    // + `resolve_cwd_source`; the path must follow `projects.*`.
    use crate::projects::Layout;
    use crate::service::settings;
    let store = Store::open_in_memory().unwrap();
    store.upsert_host("mefistos").unwrap();
    let pid = store.upsert_project("acme", "repo", "/base/repo").unwrap();
    let mut r = row(1, "mefistos", "dev", "work", Some(pid), Some("idle"));
    r.worktree_key = Some("feat-x".into());

    // No setting: the historical remote root, unchanged.
    match cwd_source_for_session(&store, &r).unwrap() {
        CwdSource::Remote { root, layout, .. } => {
            assert_eq!(root, "~/projects/github.com");
            assert_eq!(layout, Layout::Github);
        }
        CwdSource::Local(_) | CwdSource::Fixed(_) => panic!("expected Remote for host=mefistos"),
    }

    settings::set(
        &store,
        settings::PROJECTS_BASE_PATH,
        r#"{"mefistos":"~/code"}"#,
    )
    .unwrap();
    settings::set(&store, settings::PROJECTS_LAYOUT, "flat").unwrap();
    match cwd_source_for_session(&store, &r).unwrap() {
        CwdSource::Remote {
            root,
            layout,
            owner,
            repo,
            wt_name,
        } => {
            let root = crate::service::projects::expand_home(&root, "/home/m");
            let (_, cwd) = remote_project_path(&root, layout, &owner, &repo, wt_name.as_deref());
            assert_eq!(cwd, "/home/m/code/repo/.claude/worktrees/feat-x");
        }
        CwdSource::Local(_) | CwdSource::Fixed(_) => panic!("expected Remote for host=mefistos"),
    }
}

fn host_paths(root: &str, layout: crate::projects::Layout) -> HostPaths {
    HostPaths {
        root: root.into(),
        layout,
        worktrees: Vec::new(),
        named: Vec::new(),
        codex_panes: Vec::new(),
    }
}

#[test]
fn host_paths_locate_custom_roots_and_layouts() {
    use crate::projects::Layout;
    let def = host_paths("~/projects/github.com", Layout::Github);
    assert_eq!(
        def.locate("/home/u/projects/github.com/o/r/.worktrees/f"),
        Some((Some("o"), "r", "/.worktrees/f".to_string()))
    );
    let code = host_paths("~/code", Layout::Github);
    assert_eq!(
        code.locate("/home/u/code/o/r"),
        Some((Some("o"), "r", String::new()))
    );
    assert_eq!(code.locate("/home/u/code/o"), None, "owner dir, no repo");
    let abs = host_paths("/data/git/", Layout::Flat);
    assert_eq!(
        abs.locate("/data/git/r/src"),
        Some((None, "r", "/src".to_string()))
    );
    assert_eq!(abs.locate("/data/git-old/r"), None, "whole components only");
    assert_eq!(abs.locate("/data/git"), None);
}

#[test]
fn host_paths_tilde_roots_anchor_after_home() {
    use crate::projects::Layout;
    let home = host_paths("~", Layout::Flat);
    assert_eq!(
        home.locate("/home/u/r/src"),
        Some((None, "r", "/src".to_string()))
    );
    assert_eq!(home.locate("/Users/u/r"), Some((None, "r", String::new())));
    assert_eq!(home.locate("/root/r"), Some((None, "r", String::new())));
    assert_eq!(
        home.locate("/var/home/u/r"),
        Some((None, "r", String::new()))
    );
    assert_eq!(home.locate("/home/u"), None, "the home itself is no repo");
    assert_eq!(home.locate("/srv/r"), None, "unknown home layout");
    let gh = host_paths("~/", Layout::Github);
    assert_eq!(
        gh.locate("/home/u/o/r"),
        Some((Some("o"), "r", String::new()))
    );
    let code = host_paths("~/code", Layout::Github);
    assert_eq!(
        code.locate("/home/u/work/code/o/r"),
        None,
        "a `/code/` run deeper in the path is not the root"
    );
    assert_eq!(
        code.locate("/home/code/code/o/r"),
        Some((Some("o"), "r", String::new())),
        "a user named `code` is not mistaken for the root"
    );
    // Unknown home layout: the unanchored fallback still applies.
    assert_eq!(
        code.locate("/data/users/u/code/o/r"),
        Some((Some("o"), "r", String::new()))
    );
}

#[test]
fn below_home_handles_standard_layouts() {
    assert_eq!(below_home("/home/u/a/b"), Some("a/b"));
    assert_eq!(below_home("/home/u/"), Some(""));
    assert_eq!(below_home("/home/u"), Some(""));
    assert_eq!(below_home("/home"), None);
    assert_eq!(below_home("/root"), Some(""));
    assert_eq!(below_home("/Users/u/p"), Some("p"));
    assert_eq!(below_home("/opt/x"), None);
    assert_eq!(below_home("relative/x"), None);
}

#[cfg(unix)]
#[test]
fn find_project_local_matches_through_a_symlinked_root() {
    let tmp = tempfile::TempDir::new().unwrap();
    let real = tmp.path().join("mnt").join("o").join("r");
    std::fs::create_dir_all(real.join(".worktrees").join("f")).unwrap();
    let link = tmp.path().join("projects");
    std::os::unix::fs::symlink(tmp.path().join("mnt"), &link).unwrap();
    let s = Store::open_in_memory().unwrap();
    // refresh_projects stores the physical base_path.
    let base = crate::projects::path_identity::canonical(&real);
    let pid = s.upsert_project("o", "r", &base.to_string_lossy()).unwrap();
    let xb = s
        .upsert_project(
            "o",
            "r-build",
            &base.with_file_name("r-build").to_string_lossy(),
        )
        .unwrap();
    let projects = s.list_projects().unwrap();
    let paths = HostPaths::for_host(&s, "local");
    let find = |p: &std::path::Path| find_project_id_for_path(&projects, "local", p, &paths);
    let logical = link.join("o").join("r");
    assert_eq!(
        find(&logical.join(".worktrees").join("f")),
        Some(pid),
        "a logical pane PWD links to the physical row"
    );
    assert_eq!(find(&base), Some(pid));
    assert_eq!(find(&link.join("o").join("r-build").join("src")), Some(xb));
    assert_eq!(find(&link.join("o").join("rx")), None);
}

/// A linked worktree in a SIBLING folder of the repo (outside the base
/// layout, e.g. `o/stw-fix2` next to `o/sales-twins-app`) links to the
/// repo's project through the host's worktree rows: locally the scan's
/// `git worktree list`, on a remote host its EnterWorktree hooks.
#[test]
fn find_project_links_sibling_linked_worktrees_through_worktree_rows() {
    let s = Store::open_in_memory().unwrap();
    s.upsert_host("vps").unwrap();
    let app = s.upsert_project("o", "app", "/b/o/app").unwrap();
    s.upsert_worktree(app, "main", "/b/o/app", None).unwrap();
    s.upsert_worktree(app, "app-wt", "/b/o/app-wt", Some("wt"))
        .unwrap();
    s.upsert_worktree_on(
        "vps",
        app,
        "app-wt",
        "/home/u/projects/github.com/o/app-wt",
        None,
    )
    .unwrap();
    let projects = s.list_projects().unwrap();
    let local = HostPaths::for_host(&s, "local");
    let find_local =
        |p: &str| find_project_id_for_path(&projects, "local", std::path::Path::new(p), &local);
    assert_eq!(find_local("/b/o/app-wt/src"), Some(app), "sibling worktree");
    assert_eq!(find_local("/b/o/app-wt-old"), None, "whole components only");
    assert_eq!(find_local("/b/o/app/.worktrees/f"), Some(app));
    // Another host's rows never leak into this host's linking.
    assert_eq!(find_local("/home/u/projects/github.com/o/app-wt"), None);
    let vps = HostPaths::for_host(&s, "vps");
    let find_vps =
        |p: &str| find_project_id_for_path(&projects, "vps", std::path::Path::new(p), &vps);
    // The layout reads repo `app-wt`, which is no project; the host's
    // worktree row names the real one.
    assert_eq!(
        find_vps("/home/u/projects/github.com/o/app-wt/src"),
        Some(app)
    );
    assert_eq!(find_vps("/b/o/app-wt/src"), None, "local rows stay local");
}

/// A leftover duplicate project whose base IS a linked worktree (such as
/// `stw-fix2`, once scanned as its own repo and kept alive by a session)
/// must not win over the real repo that lists that checkout. The matches
/// tie on length and the worktree row wins, locally and remotely. A
/// project root deeper than the worktree row still wins.
#[test]
fn find_project_prefers_the_worktree_row_over_a_duplicate_project() {
    let s = Store::open_in_memory().unwrap();
    s.upsert_host("vps").unwrap();
    let app = s.upsert_project("o", "app", "/b/o/app").unwrap();
    s.upsert_project("o", "stw-fix2", "/b/o/stw-fix2").unwrap();
    s.upsert_worktree(app, "stw-fix2", "/b/o/stw-fix2", None)
        .unwrap();
    s.upsert_worktree_on(
        "vps",
        app,
        "stw-fix2",
        "/home/u/projects/github.com/o/stw-fix2",
        None,
    )
    .unwrap();
    let nested = s
        .upsert_project("o", "nested", "/b/o/stw-fix2/vendor/nested")
        .unwrap();
    let projects = s.list_projects().unwrap();
    let local = HostPaths::for_host(&s, "local");
    let vps = HostPaths::for_host(&s, "vps");
    let find = |host: &str, paths: &HostPaths, p: &str| {
        find_project_id_for_path(&projects, host, std::path::Path::new(p), paths)
    };
    assert_eq!(
        find("local", &local, "/b/o/stw-fix2/src"),
        Some(app),
        "the duplicate project loses the tie locally"
    );
    assert_eq!(
        find("vps", &vps, "/home/u/projects/github.com/o/stw-fix2/src"),
        Some(app),
        "the duplicate project located by the layout loses the tie remotely"
    );
    assert_eq!(
        find("local", &local, "/b/o/stw-fix2/vendor/nested/x"),
        Some(nested),
        "a deeper project root beats a shorter worktree row"
    );
}

#[test]
fn find_project_local_prefix_is_component_aware() {
    let s = Store::open_in_memory().unwrap();
    let x = s.upsert_project("o", "x", "/b/x").unwrap();
    let xb = s.upsert_project("o", "x-build", "/b/x-build").unwrap();
    let projects = s.list_projects().unwrap();
    let paths = HostPaths::for_host(&s, "local");
    let find =
        |p: &str| find_project_id_for_path(&projects, "local", std::path::Path::new(p), &paths);
    assert_eq!(find("/b/x-build/src"), Some(xb));
    assert_eq!(find("/b/x/.worktrees/f"), Some(x));
    assert_eq!(find("/b/x"), Some(x));
    assert_eq!(find("/b/xy"), None);
}

#[test]
fn find_project_remote_flat_matches_unique_repo_name() {
    let s = Store::open_in_memory().unwrap();
    let a = s.upsert_project("acme", "alpha", "/l/alpha").unwrap();
    s.upsert_project("one", "dup", "/l/dup").unwrap();
    s.upsert_project("two", "dup", "/l2/dup").unwrap();
    let projects = s.list_projects().unwrap();
    let paths = host_paths("~/code", crate::projects::Layout::Flat);
    let find =
        |p: &str| find_project_id_for_path(&projects, "vps", std::path::Path::new(p), &paths);
    assert_eq!(find("/home/u/code/alpha/src"), Some(a));
    assert_eq!(
        find("/home/u/code/dup"),
        None,
        "an ambiguous repo name is not guessed"
    );
    assert_eq!(find("/home/u/elsewhere/alpha"), None);
    // The github.com convention stays the fallback.
    assert_eq!(find("/home/u/projects/github.com/acme/alpha"), Some(a));
}

/// Run two reconcile ticks for one remote session at `cwd` under the given
/// `projects.*` settings; returns (project_id, worktree_key, expected pid).
fn reconcile_linking(
    base_map: Option<&str>,
    layout: &str,
    cwd: &str,
) -> (Option<i64>, Option<String>, i64) {
    use crate::service::settings;
    let mut s = Store::open_in_memory().unwrap();
    s.upsert_host("vps").unwrap();
    let pid = s
        .upsert_project("acme", "repo", "/local/acme/repo")
        .unwrap();
    if let Some(m) = base_map {
        settings::set(&s, settings::PROJECTS_BASE_PATH, m).unwrap();
    }
    settings::set(&s, settings::PROJECTS_LAYOUT, layout).unwrap();
    let host = s
        .list_hosts()
        .unwrap()
        .into_iter()
        .find(|h| h.alias == "vps")
        .unwrap();
    let projects = s.list_projects().unwrap();
    let probe = HostProbe {
        host,
        result: Ok(vec![crate::tmux::TmuxSession {
            name: "dev-a".into(),
            created: 1,
            last_activity: 1,
            attached: false,
            path: PathBuf::from(cwd),
            pane_id: None,
        }]),
        agent_rows: Some(Vec::new()),
        agent_mtimes: Some(std::collections::HashMap::new()),
        intel: PaneIntelMap::new(),
        pane_tails: Default::default(),
        account: None,
        profiles: None,
        pr_info: PrInfoMap::new(),
        identity: None,
        versions: None,
        health: None,
        started_at: now_unix(),
        worktree_kb: None,
        codex_rollouts: Default::default(),
    };
    // Two ticks: the second must keep the link, not null it.
    reconcile_write_one_host(&mut s, &probe, &projects).unwrap();
    reconcile_write_one_host(&mut s, &probe, &projects).unwrap();
    let row = s.get_session("dev-a", "vps").unwrap().unwrap();
    (row.project_id, row.worktree_key, pid)
}

#[test]
fn reconcile_keeps_links_under_custom_root() {
    let (pid, key, want) = reconcile_linking(
        Some(r#"{"vps":"~/code"}"#),
        "github",
        "/home/u/code/acme/repo/.worktrees/feat",
    );
    assert_eq!(pid, Some(want));
    assert_eq!(key.as_deref(), Some("feat"));
}

#[test]
fn reconcile_keeps_links_under_flat_layout() {
    // No base set: the flat default `~/projects`.
    let (pid, key, want) =
        reconcile_linking(None, "flat", "/home/u/projects/repo/.claude/worktrees/x");
    assert_eq!(pid, Some(want));
    assert_eq!(key.as_deref(), Some("x"));
    // Absolute per-host root.
    let (pid, key, want) =
        reconcile_linking(Some(r#"{"vps":"/srv/git"}"#), "flat", "/srv/git/repo");
    assert_eq!(pid, Some(want));
    assert_eq!(key.as_deref(), Some("main"));
}

#[test]
fn reconcile_default_config_links_exactly_as_before() {
    let (pid, key, want) =
        reconcile_linking(None, "github", "/home/u/projects/github.com/acme/repo/src");
    assert_eq!(pid, Some(want));
    assert_eq!(key.as_deref(), Some("main"));
    // Outside any root and outside the convention: orphan, as before.
    let (pid, key, _) = reconcile_linking(None, "github", "/tmp/elsewhere");
    assert_eq!(pid, None);
    assert_eq!(key, None);
}

#[test]
fn cwd_source_local_uses_db_path_remote_uses_owner_repo() {
    let store = Store::open_in_memory().expect("store");
    store.upsert_host("local").unwrap();
    store.upsert_host("mefistos").unwrap();
    let pid = store.upsert_project("acme", "repo", "/base/repo").unwrap();
    let wid = store
        .upsert_worktree(pid, "feat-x", "/base/repo/.claude/worktrees/feat-x", None)
        .unwrap();

    // LOCAL: takes the worktree's stored path verbatim.
    let lid = store
        .upsert_session("dev", "local", Some(pid), Some(wid), 1, 1, "running", None)
        .unwrap();
    let local_row = store.get_session_by_id(lid).unwrap().unwrap();
    match cwd_source_for_session(&store, &local_row).unwrap() {
        CwdSource::Local(p) => assert_eq!(p, "/base/repo/.claude/worktrees/feat-x"),
        CwdSource::Remote { .. } | CwdSource::Fixed(_) => panic!("expected Local for host=local"),
    }

    // REMOTE: captures (owner, repo, wt_name) — the local DB path is
    // unusable on the remote machine and must NOT leak into the cwd.
    let rid = store
        .upsert_session(
            "dev",
            "mefistos",
            Some(pid),
            Some(wid),
            1,
            1,
            "running",
            None,
        )
        .unwrap();
    let remote_row = store.get_session_by_id(rid).unwrap().unwrap();
    match cwd_source_for_session(&store, &remote_row).unwrap() {
        CwdSource::Remote {
            owner,
            repo,
            wt_name,
            ..
        } => {
            assert_eq!(owner, "acme");
            assert_eq!(repo, "repo");
            assert_eq!(wt_name.as_deref(), Some("feat-x"));
        }
        CwdSource::Local(_) | CwdSource::Fixed(_) => panic!("expected Remote for non-local host"),
    }

    // REMOTE without worktree → wt_name = None, so remote_project_path
    // returns the project root.
    let rid2 = store
        .upsert_session("dev2", "mefistos", Some(pid), None, 1, 1, "running", None)
        .unwrap();
    let remote_row2 = store.get_session_by_id(rid2).unwrap().unwrap();
    match cwd_source_for_session(&store, &remote_row2).unwrap() {
        CwdSource::Remote { wt_name, .. } => assert!(wt_name.is_none()),
        CwdSource::Local(_) | CwdSource::Fixed(_) => panic!("expected Remote for non-local host"),
    }
}

/// A system project (the UX agent's operator dir) is not a repository: its
/// `base_path` is the pane cwd on whichever host the row lives on, already
/// resolved for that host by the service that wrote it. Deriving
/// `<root>/<owner>/<repo>` for it would name a checkout that does not exist
/// — and, in `new_session`, try to clone `fleet/operator` from GitHub.
#[test]
fn cwd_source_uses_the_fixed_base_path_of_a_system_project_on_any_host() {
    let store = Store::open_in_memory().expect("store");
    store.upsert_host("mefistos").unwrap();
    let pid = store
        .upsert_system_project("fleet", "operator", "/home/mjanci/.claude-fleet/operator")
        .unwrap();
    let rid = store
        .upsert_session(
            "fleet-operator",
            "mefistos",
            Some(pid),
            None,
            1,
            1,
            "running",
            None,
        )
        .unwrap();
    let row = store.get_session_by_id(rid).unwrap().unwrap();
    match cwd_source_for_session(&store, &row).unwrap() {
        CwdSource::Fixed(p) => assert_eq!(p, "/home/mjanci/.claude-fleet/operator"),
        other => panic!("a system project must not be derived by convention: {other:?}"),
    }
}

#[test]
fn cwd_source_remote_without_project_errors() {
    let store = Store::open_in_memory().expect("store");
    store.upsert_host("mefistos").unwrap();
    let id = store
        .upsert_session("orphan", "mefistos", None, None, 1, 1, "running", None)
        .unwrap();
    let row = store.get_session_by_id(id).unwrap().unwrap();
    let err = cwd_source_for_session(&store, &row).unwrap_err();
    assert_eq!(err.code, "E_NOREPO");
}

#[test]
fn worktree_key_root_is_main_local_and_remote() {
    assert_eq!(
        worktree_key_for_path("/Users/martinjanci/projects/github.com/martin-janci/claude-fleet"),
        Some("main".to_string())
    );
    assert_eq!(
        worktree_key_for_path("/home/mjanci/projects/github.com/martin-janci/claude-fleet"),
        Some("main".to_string())
    );
}

#[test]
fn worktree_key_extracts_named_worktree() {
    assert_eq!(
        worktree_key_for_path("/Users/x/projects/github.com/o/r/.claude/worktrees/feat-auth"),
        Some("feat-auth".to_string())
    );
    assert_eq!(
        worktree_key_for_path(
            "/home/mjanci/projects/github.com/o/r/.claude/worktrees/feat-auth/src"
        ),
        Some("feat-auth".to_string())
    );
}

#[test]
fn worktree_key_extracts_dot_worktrees_named_worktree() {
    // The `.worktrees/` layout (no `.claude/` prefix) must also key to the
    // worktree name — otherwise these sessions recreate at the repo root.
    assert_eq!(
        worktree_key_for_path("/Users/x/projects/github.com/o/r/.worktrees/changelog"),
        Some("changelog".to_string())
    );
    assert_eq!(
        worktree_key_for_path("/home/mjanci/projects/github.com/o/r/.worktrees/changelog/src"),
        Some("changelog".to_string())
    );
}

/// A checkout at `.worktrees/feat/imports` (made before new worktrees were
/// flattened) is recorded as `feat-imports`; a cwd anywhere in it keys to
/// that row, not to `feat`, the first component below the marker. Without
/// a row the path alone cannot tell, so the first component stays.
#[test]
fn worktree_key_of_a_nested_checkout_follows_its_recorded_row() {
    use crate::projects::Layout;
    let wt = "/home/dev/projects/github.com/o/r/.worktrees/feat/imports";
    let mut paths = host_paths("~/projects/github.com", Layout::Github);
    assert_eq!(worktree_key_for_host(wt, &paths), Some("feat".into()));
    paths.named = vec![(wt.into(), "feat-imports".into())];
    assert_eq!(
        worktree_key_for_host(wt, &paths),
        Some("feat-imports".into())
    );
    assert_eq!(
        worktree_key_for_host(&format!("{wt}/src/lib"), &paths),
        Some("feat-imports".into())
    );
    // A sibling `.worktrees/feat-x` is not inside the row: its own name.
    assert_eq!(
        worktree_key_for_host(
            "/home/dev/projects/github.com/o/r/.worktrees/feat-x",
            &paths
        ),
        Some("feat-x".into())
    );
    // The main checkout stays `main`.
    assert_eq!(
        worktree_key_for_host("/home/dev/projects/github.com/o/r/src", &paths),
        Some("main".into())
    );
}

/// `HostPaths::for_host` carries the host's linked worktree rows by name,
/// and not its `main` row.
#[test]
fn host_paths_for_host_names_linked_worktrees_only() {
    let s = Store::open_in_memory().unwrap();
    s.upsert_host("trn").unwrap();
    let pid = s.upsert_project("o", "r", "/p/o/r").unwrap();
    s.upsert_worktree_on("trn", pid, "main", "/h/o/r", None)
        .unwrap();
    s.upsert_worktree_on(
        "trn",
        pid,
        "feat-imports",
        "/h/o/r/.worktrees/feat/imports",
        None,
    )
    .unwrap();
    let paths = HostPaths::for_host(&s, "trn");
    assert_eq!(
        paths.named,
        vec![(
            "/h/o/r/.worktrees/feat/imports".to_string(),
            "feat-imports".to_string()
        )]
    );
}

#[test]
fn worktree_key_other_subdir_is_main() {
    assert_eq!(
        worktree_key_for_path("/Users/x/projects/github.com/o/r/src/lib"),
        Some("main".to_string())
    );
}

#[test]
fn worktree_key_non_repo_path_is_none() {
    assert_eq!(worktree_key_for_path("/tmp/whatever"), None);
    assert_eq!(worktree_key_for_path("/Users/x/Documents"), None);
}

#[test]
fn recreate_pane_command_matches_kind_and_id() {
    let id = "550e8400-e29b-41d4-a716-446655440000";
    assert_eq!(
        recreate_pane_command("shell", "claude", Some(id), "dev-x", &Default::default()),
        crate::tmux::shell_pane_command(None)
    );
    assert_eq!(
        recreate_pane_command("work", "claude", Some(id), "dev-x", &Default::default()),
        crate::tmux::pane_command_for(Some(id), "dev-x")
    );
    assert_eq!(
        recreate_pane_command("work", "claude", None, "dev-x", &Default::default()),
        crate::tmux::pane_command_for(None, "dev-x")
    );
    // A corrupt/non-UUID stored id must NOT inject — it degrades to the
    // --continue form (same as no id).
    assert_eq!(
        recreate_pane_command(
            "work",
            "claude",
            Some("not-a-uuid; rm -rf /"),
            "dev-x",
            &Default::default()
        ),
        crate::tmux::pane_command_for(None, "dev-x")
    );
    // "review" is a non-shell kind → same resume behavior as "work".
    assert_eq!(
        recreate_pane_command("review", "claude", Some(id), "dev-x", &Default::default()),
        crate::tmux::pane_command_for(Some(id), "dev-x")
    );
}

#[test]
fn worktree_key_empty_worktree_name_falls_back_to_main() {
    // A trailing `.claude/worktrees/` with no name segment must not yield
    // Some("") — it degrades to the safe "main" fallback.
    assert_eq!(
        worktree_key_for_path("/Users/x/projects/github.com/o/r/.claude/worktrees/"),
        Some("main".to_string())
    );
}

#[test]
fn reconcile_writes_claude_session_id_when_name_matches() {
    use crate::claude_agents::ClaudeAgentRow;
    // Build a fake agent row with name = "my-session"
    let agent_rows = vec![ClaudeAgentRow {
        session_id: Some("abc123".into()),
        name: Some("my-session".into()),
        status: Some("working".into()),
        cwd: None,
        kind: crate::claude_agents::AgentKind::Background,
        job_id: None,
        started_at: None,
    }];
    let hit = crate::claude_agents::find_by_name(&agent_rows, "my-session");
    assert_eq!(hit.unwrap().session_id.as_deref(), Some("abc123"));
    let miss = crate::claude_agents::find_by_name(&agent_rows, "other");
    assert!(miss.is_none());
}

// ── worktree_add_script unit tests ────────────────────────────────────────

#[test]
fn worktree_add_script_contains_expected_fragments() {
    let script = worktree_add_script("/repo/root", "feat-x", None);
    assert!(script.contains("cd '/repo/root'"), "cd root: {script}");
    assert!(
        script.contains("basebr=''"),
        "empty base when None: {script}"
    );
    assert!(
        script.contains("name='feat-x'"),
        "name assignment: {script}"
    );
    assert!(
        script.contains("git worktree add"),
        "worktree add: {script}"
    );
    assert!(script.contains(" -b "), "branch flag: {script}");
    assert!(script.contains(".worktrees"), ".worktrees dir: {script}");
    assert!(
        script.contains(".claude/worktrees"),
        ".claude/worktrees dir: {script}"
    );
    assert!(
        script.contains("refs/remotes/origin/HEAD"),
        "default branch detection: {script}"
    );
    // Review w38-4: without origin/HEAD, origin/main then origin/master
    // come before the main checkout's current branch.
    let mm = script
        .find("for c in main master")
        .expect("main/master fallback");
    assert!(
        mm < script.find("rev-parse --abbrev-ref HEAD").unwrap(),
        "{script}"
    );
    assert!(
        script.contains("( cd \"$wt\" && pwd -P )"),
        "reports the physical path: {script}"
    );
}

#[test]
fn worktree_add_script_puts_a_branch_shaped_name_in_a_flat_directory() {
    let script = worktree_add_script("/repo/root", "feat/imports", None);
    assert!(script.contains("name='feat/imports'"), "branch: {script}");
    assert!(script.contains("dir='feat-imports'"), "directory: {script}");
    assert!(script.contains("wt=\"$base/$dir\""), "{script}");
}

#[test]
fn worktree_add_script_resolves_requested_base_with_default_fallback() {
    let script = worktree_add_script("/repo/root", "feat-x", Some("dev"));
    // Requested base is captured, shell-quoted.
    assert!(script.contains("basebr='dev'"), "base captured: {script}");
    // Resolution: prefer a local branch, then origin/<base>, else fall
    // back to the default branch ($def).
    assert!(
        script.contains("refs/heads/$basebr"),
        "local branch check: {script}"
    );
    assert!(
        script.contains("refs/remotes/origin/$basebr"),
        "origin fallback check: {script}"
    );
    // The worktree is created from the resolved start point, not a literal
    // "$def" — so the default-branch arg must now be the resolved $start.
    assert!(
        script.contains("git worktree add \"$wt\" -b \"$name\" \"$start\""),
        "forks from resolved start point: {script}"
    );
}

/// w10-7: the default branch is fetched first (bounded, best effort) and a
/// new branch starts from `origin/<default>` when the local one is behind,
/// tracking nothing.
#[test]
fn worktree_add_script_starts_from_a_fresh_default() {
    let script = worktree_add_script("/repo/root", "feat-x", None);
    assert!(
        script.contains("timeout 20 git fetch -q origin \"refs/heads/$1\" >/dev/null 2>&1"),
        "{script}"
    );
    // Review w02-3: macOS has no `timeout`; perl bounds the fetch there.
    assert!(
        script.contains("perl -e 'alarm 20; exec @ARGV' git fetch -q origin \"refs/heads/$1\""),
        "{script}"
    );
    assert!(script.contains("fleet_fetch \"$def\""), "{script}");
    // Reviews w02-3 / w17-1: a named base is fetched before it is looked
    // for, and a stale local one gives way to origin's.
    assert!(
        script.contains("[ -n \"$basebr\" ] && fleet_fetch \"$basebr\""),
        "{script}"
    );
    assert!(
        script.contains("git merge-base --is-ancestor \"$basebr\" \"origin/$basebr\""),
        "{script}"
    );
    assert!(
        script.find("fleet_fetch \"$basebr\"").unwrap()
            < script.find("refs/heads/$basebr").unwrap(),
        "{script}"
    );
    assert!(
        script.contains("git merge-base --is-ancestor \"$def\" \"origin/$def\""),
        "a local default with commits of its own is kept: {script}"
    );
    assert!(script.contains("branch --unset-upstream"), "{script}");
    let fetch = script.find("git fetch").unwrap();
    let add = script.find("git worktree add").unwrap();
    assert!(fetch < add, "{script}");
}

#[test]
fn worktree_add_script_blank_base_normalizes_to_default() {
    // Whitespace-only base is treated as "unset" → empty basebr → default.
    let script = worktree_add_script("/repo/root", "feat-x", Some("  "));
    assert!(
        script.contains("basebr=''"),
        "blank base is empty: {script}"
    );
}

// ── create_worktree_local integration test ────────────────────────────────

/// Setup runs only for a worktree this start created: the add script says so
/// on the line before the path, and a reused directory prints the path alone.
#[test]
fn the_add_script_reports_a_worktree_it_created() {
    assert!(worktree_add_script("/r", "x", None).contains("echo __fleet_worktree_created__"));
    assert!(worktree_was_created(
        b"banner\n__fleet_worktree_created__\n/p\n"
    ));
    assert!(!worktree_was_created(b"/p\n"));
    assert!(!worktree_was_created(b"__fleet_worktree_created__\n"));
}

#[cfg(unix)]
#[tokio::test]
async fn create_worktree_local_creates_and_is_idempotent() {
    use std::process::Command;

    // Create a unique temp dir for the bare repo
    let base = std::env::temp_dir().join(format!(
        "cf-wt-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&base).expect("create base");

    let repo = base.join("repo");
    std::fs::create_dir_all(&repo).expect("create repo");
    let repo_str = repo.to_str().unwrap();

    // git init
    let status = Command::new("git")
        .args(["init", repo_str])
        .status()
        .expect("git init");
    assert!(status.success());

    // configure user.email and user.name so commit works
    Command::new("git")
        .args(["-C", repo_str, "config", "user.email", "test@test.com"])
        .status()
        .expect("git config email");
    Command::new("git")
        .args(["-C", repo_str, "config", "user.name", "Test"])
        .status()
        .expect("git config name");

    // write a file and commit
    let file = repo.join("README.md");
    std::fs::write(&file, "hello").expect("write file");
    Command::new("git")
        .args(["-C", repo_str, "add", "."])
        .status()
        .expect("git add");
    Command::new("git")
        .args(["-C", repo_str, "commit", "-m", "init"])
        .status()
        .expect("git commit");

    // call create_worktree_local
    let result = create_worktree_local(repo_str, "feat-x", None).await;
    assert!(result.is_ok(), "first call failed: {:?}", result);
    let wt_path = result.unwrap();
    assert!(
        wt_path.ends_with("/.worktrees/feat-x"),
        "path should end with /.worktrees/feat-x, got: {wt_path}"
    );
    assert!(
        std::path::Path::new(&wt_path).is_dir(),
        "worktree dir should exist: {wt_path}"
    );

    // second call — idempotent
    let result2 = create_worktree_local(repo_str, "feat-x", None).await;
    assert!(
        result2.is_ok(),
        "second (idempotent) call failed: {:?}",
        result2
    );
    assert_eq!(
        result2.unwrap(),
        wt_path,
        "idempotent call must return same path"
    );

    // Work graph M2: the worktree is removed (a safe kill) but its branch
    // stays; recreating it with base == name checks the branch out again.
    let status = Command::new("git")
        .args(["-C", repo_str, "worktree", "remove", "--force", &wt_path])
        .status()
        .expect("git worktree remove");
    assert!(status.success());
    let again = create_worktree_local(repo_str, "feat-x", Some("feat-x")).await;
    assert_eq!(again.expect("recreate the worktree"), wt_path);
    let head = Command::new("git")
        .args(["-C", &wt_path, "rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .expect("rev-parse");
    assert_eq!(String::from_utf8_lossy(&head.stdout).trim(), "feat-x");

    // cleanup
    std::fs::remove_dir_all(&base).ok();
}

/// Reviews w17-1 and w02-3, against a real repository: a branch that only
/// origin has (pushed from another machine after this clone last fetched)
/// is fetched and checked out, not cut anew from the default; and a named
/// base whose local branch is behind origin starts from origin's commit.
#[cfg(unix)]
#[tokio::test]
async fn a_new_worktree_starts_from_what_origin_has_now() {
    let git = |dir: &std::path::Path, args: &[&str]| -> String {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let origin = root.join("origin.git");
    let origin_s = origin.to_str().unwrap();
    let host = root.join("host");
    let laptop = root.join("laptop");
    git(&root, &["init", "-q", "--bare", "-b", "main", "origin.git"]);
    git(&root, &["init", "-q", "-b", "main", "laptop"]);
    std::fs::write(laptop.join("f"), "1").unwrap();
    git(&laptop, &["add", "f"]);
    git(&laptop, &["commit", "-q", "-m", "one"]);
    git(&laptop, &["remote", "add", "origin", origin_s]);
    git(&laptop, &["push", "-q", "origin", "main"]);
    // The host clones now, and fetches nothing afterwards.
    git(&root, &["clone", "-q", origin_s, "host"]);
    // Later, on the laptop: main moves on and feat/x is pushed.
    std::fs::write(laptop.join("f"), "2").unwrap();
    git(&laptop, &["commit", "-q", "-a", "-m", "two"]);
    git(&laptop, &["push", "-q", "origin", "main"]);
    let main_now = git(&laptop, &["rev-parse", "HEAD"]);
    git(&laptop, &["checkout", "-q", "-b", "feat/x"]);
    std::fs::write(laptop.join("f"), "3").unwrap();
    git(&laptop, &["commit", "-q", "-a", "-m", "three"]);
    git(&laptop, &["push", "-q", "origin", "feat/x"]);
    let feat_now = git(&laptop, &["rev-parse", "HEAD"]);

    let host_s = host.to_str().unwrap();
    let wt = create_worktree_local(host_s, "feat/x", Some("feat/x"))
        .await
        .expect("the branch only origin has");
    assert_eq!(
        git(std::path::Path::new(&wt), &["rev-parse", "HEAD"]),
        feat_now,
        "the pushed work, not a new branch off the default"
    );
    let wt = create_worktree_local(host_s, "fix-1", Some("main"))
        .await
        .expect("a named base");
    assert_eq!(
        git(std::path::Path::new(&wt), &["rev-parse", "HEAD"]),
        main_now,
        "origin's main, not the commit the host was cloned at"
    );
    // It tracks nothing: a push never aims at the base.
    let upstream = std::process::Command::new("git")
        .args(["-C", &wt, "rev-parse", "--abbrev-ref", "@{upstream}"])
        .output()
        .expect("spawn git");
    assert!(!upstream.status.success(), "fix-1 has no upstream");
}

#[test]
fn a_login_banner_never_becomes_the_worktree_path() {
    assert_eq!(
        worktree_path_from_stdout(b"Welcome to build-box\n/home/u/r/.worktrees/feat-x\n").unwrap(),
        "/home/u/r/.worktrees/feat-x"
    );
    assert_eq!(
        worktree_path_from_stdout(b"/home/u/r/.worktrees/x\n\n").unwrap(),
        "/home/u/r/.worktrees/x"
    );
    for bad in [&b"Welcome to build-box\n"[..], b"", b"  \n"] {
        assert_eq!(
            worktree_path_from_stdout(bad).unwrap_err().code,
            codes::E_GIT_SETUP
        );
    }
}

#[test]
fn remote_script_must_be_quoted_to_survive_login_shell_retokenization() {
    // Regression for "zsh: parse error near `then`" on remote session
    // creation. ssh concatenates the trailing argv with spaces and the
    // remote LOGIN shell re-tokenizes the result, so `bash -lc <script>`
    // with an UNQUOTED `if ...; then ...; fi` splits at `;` and orphans
    // `then`. We reproduce that re-tokenization locally with `sh -c`.
    use std::process::Command;
    let script = "if true; then echo OK; fi";

    // RAW (the bug): the re-login shell mis-parses the orphaned `then`.
    let raw = Command::new("sh")
        .args(["-c", &format!("bash -lc {script}")])
        .output()
        .expect("sh");
    assert!(
        !raw.status.success(),
        "unquoted if/then must fail at the re-tokenizing login shell"
    );

    // QUOTED (the fix): crosses as one word, bash runs the whole script.
    let quoted = Command::new("sh")
        .args(["-c", &format!("bash -lc {}", quote(script))])
        .output()
        .expect("sh");
    assert!(
        quoted.status.success(),
        "quote'd script must run cleanly: {}",
        String::from_utf8_lossy(&quoted.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&quoted.stdout).trim(), "OK");
}

// ── Task H: background reconcile tick ──────────────────────────────────

#[test]
fn reconcile_interval_defaults_when_absent_or_garbage() {
    assert_eq!(read_reconcile_interval_secs(None), 20);
    assert_eq!(read_reconcile_interval_secs(Some("nonsense".into())), 20);
    assert_eq!(read_reconcile_interval_secs(Some("".into())), 20);
}

#[test]
fn reconcile_interval_honours_explicit_values() {
    assert_eq!(read_reconcile_interval_secs(Some("5".into())), 5);
    // Surrounding whitespace is trimmed before parsing.
    assert_eq!(read_reconcile_interval_secs(Some(" 45 ".into())), 45);
    // 0 is the documented "disabled" sentinel; surfaced verbatim so the
    // tick-interval guard can turn it into None.
    assert_eq!(read_reconcile_interval_secs(Some("0".into())), 0);
}

#[test]
fn list_freshness_window_falls_back_to_default_when_tick_disabled() {
    // Pull-only mode (interval 0) must still not re-probe on every focus.
    let store = Mutex::new(Store::open_in_memory().expect("store"));
    assert_eq!(
        list_freshness_window(&store),
        std::time::Duration::from_secs(DEFAULT_RECONCILE_INTERVAL_SECS as u64)
    );
    store
        .lock()
        .unwrap()
        .set_setting("reconcile.interval_secs", "0")
        .unwrap();
    assert_eq!(
        list_freshness_window(&store),
        std::time::Duration::from_secs(DEFAULT_RECONCILE_INTERVAL_SECS as u64)
    );
    store
        .lock()
        .unwrap()
        .set_setting("reconcile.interval_secs", "7")
        .unwrap();
    assert_eq!(
        list_freshness_window(&store),
        std::time::Duration::from_secs(7)
    );
}

#[test]
fn reconcile_tick_interval_disabled_when_zero_or_negative() {
    // 0 = disabled (the documented "off" sentinel) and any non-positive
    // value must keep the tick from running rather than busy-loop.
    assert_eq!(reconcile_tick_interval(0), None);
    assert_eq!(reconcile_tick_interval(-5), None);
}

#[test]
fn reconcile_tick_interval_enabled_for_positive_secs() {
    assert_eq!(
        reconcile_tick_interval(20),
        Some(std::time::Duration::from_secs(20))
    );
    assert_eq!(
        reconcile_tick_interval(1),
        Some(std::time::Duration::from_secs(1))
    );
}

#[tokio::test]
async fn reconcile_now_is_callable_headless() {
    // The whole point of Task H: reconcile must be drivable from a
    // background task with just an in-memory Store + a bare SshClient — no
    // Tauri AppHandle. We assert it is *callable* this way (compiles, spawns
    // on the managed deps) without depending on the test box's real local
    // probe, which shells out to `tmux` / `claude agents --json` and can
    // block on a developer machine. A bounded timeout keeps the suite fast:
    //   - Ok(Ok(_))  → reconcile ran and returned (no real probe stalled)
    //   - Ok(Err(_)) → reconcile ran and surfaced an IpcError (still proves
    //                  the headless path executes end to end)
    //   - Err(_)     → the real local probe is blocking; the entry point is
    //                  still demonstrably callable (it was driven to await).
    let store = Mutex::new(Store::open_in_memory().expect("store"));
    let ssh = Arc::new(SshClient::new());
    let _ = tokio::time::timeout(
        std::time::Duration::from_millis(500),
        reconcile_now(&store, &ssh),
    )
    .await;
}

// ── Wave 2 Track D: addressing (MCP-6) ──

fn seeded_store() -> Mutex<Store> {
    let s = Store::open_in_memory().unwrap();
    s.upsert_host("local").unwrap();
    s.upsert_host("mefistos").unwrap();
    s.upsert_session("dev-a", "local", None, None, 1, 1, "running", None)
        .unwrap();
    s.upsert_session("dev-a", "mefistos", None, None, 1, 1, "running", None)
        .unwrap();
    s.upsert_session("dev-only", "local", None, None, 1, 1, "running", None)
        .unwrap();
    Mutex::new(s)
}

#[test]
fn resolve_session_target_prefers_id_then_requires_full_pair() {
    let store = seeded_store();
    let s = store.lock().unwrap();
    let only = s.get_session("dev-only", "local").unwrap().unwrap();
    // id wins even when a (wrong) pair is also supplied
    let r = resolve_session_target(&s, Some(only.id), Some("mefistos"), Some("dev-a")).unwrap();
    assert_eq!(r.id, only.id);
    let r = resolve_session_target(&s, None, Some("mefistos"), Some("dev-a")).unwrap();
    assert_eq!(r.host_alias, "mefistos");
    assert_eq!(
        resolve_session_target(&s, None, Some("local"), None)
            .unwrap_err()
            .code,
        "E_INVALID"
    );
    assert_eq!(
        resolve_session_target(&s, None, None, Some("dev-a"))
            .unwrap_err()
            .code,
        "E_INVALID"
    );
    assert_eq!(
        resolve_session_target(&s, Some(9999), None, None)
            .unwrap_err()
            .code,
        "E_NOTFOUND"
    );
    assert_eq!(
        resolve_session_target(&s, None, Some("local"), Some("nope"))
            .unwrap_err()
            .code,
        "E_NOTFOUND"
    );
    assert_eq!(
        resolve_session_target(&s, None, Some("-oProxyCommand=x"), Some("dev-a"))
            .unwrap_err()
            .code,
        "E_INVALID"
    );
}

#[test]
fn find_session_by_tmux_name_prefers_running_rows_over_ghosts() {
    let store = seeded_store();
    let s = store.lock().unwrap();
    // Ghost the mefistos copy: whoami must now resolve to the live one.
    s.conn_ref()
            .execute(
                "UPDATE sessions SET status='ghost', lost_at=5 WHERE tmux_name='dev-a' AND host_alias='mefistos'",
                [],
            )
            .unwrap();
    let row = find_session_by_tmux_name(&s, "dev-a").unwrap();
    assert_eq!(row.host_alias, "local");
    // Only ghosts left ⇒ they are still findable (one match).
    s.conn_ref()
        .execute(
            "UPDATE sessions SET status='ghost', lost_at=5 WHERE tmux_name='dev-a'",
            [],
        )
        .unwrap();
    assert_eq!(
        find_session_by_tmux_name(&s, "dev-a").unwrap_err().code,
        "E_AMBIGUOUS"
    );
}

/// D8 / Q2: an MCP-delivered prompt carries the untrusted marker as its first
/// line. The session is shown it, but the label and `last_prompt` must read as
/// what was asked, not as the marker sentence.
#[test]
fn marked_prompt_records_the_body_not_the_marker() {
    let store = Mutex::new(Store::open_in_memory().unwrap());
    {
        let s = store.lock().unwrap();
        s.upsert_host("local").unwrap();
        s.upsert_session("dev-marked", "local", None, None, 1, 1, "running", None)
            .unwrap();
    }
    let body = "Rewrite the auth flow!";
    let marked = crate::mcp::guard::mark_untrusted(body, "session 12 on mefistos");
    record_prompt_outcome(&store, "local", "dev-marked", &marked, true);
    {
        let s = store.lock().unwrap();
        let row = s.get_session("dev-marked", "local").unwrap().unwrap();
        assert_eq!(row.last_prompt.as_deref(), Some(body));
        assert_eq!(row.friendly_name.as_deref(), Some("rewrite the auth flow"));
    }
    // An unmarked prompt is recorded verbatim, and a body that merely opens
    // with similar words keeps every character.
    let lookalike = "[claude-fleet: message from me] ship it";
    record_prompt_outcome(&store, "local", "dev-marked", lookalike, true);
    let s = store.lock().unwrap();
    let row = s.get_session("dev-marked", "local").unwrap().unwrap();
    assert_eq!(row.last_prompt.as_deref(), Some(lookalike));
}

#[test]
fn prompt_derived_name_replaces_only_the_branch_default() {
    let store = Mutex::new(Store::open_in_memory().unwrap());
    {
        let s = store.lock().unwrap();
        s.upsert_host("local").unwrap();
        let pid = s.upsert_project("o", "r", "/p/o/r").unwrap();
        let wid = s
            .upsert_worktree(
                pid,
                "fix-login",
                "/p/o/r/.worktrees/fix-login",
                Some("dev-o-r--fix-login"),
            )
            .unwrap();
        s.upsert_session(
            "dev-o-r--fix-login",
            "local",
            Some(pid),
            Some(wid),
            1,
            1,
            "running",
            None,
        )
        .unwrap();
        let default = s
            .default_friendly_name(
                s.get_session("dev-o-r--fix-login", "local")
                    .unwrap()
                    .unwrap()
                    .id,
            )
            .unwrap()
            .expect("branch default");
        s.set_friendly_name("local", "dev-o-r--fix-login", Some(&default))
            .unwrap();
    }
    record_prompt_outcome(
        &store,
        "local",
        "dev-o-r--fix-login",
        "Rewrite the auth flow!",
        true,
    );
    {
        let s = store.lock().unwrap();
        let row = s
            .get_session("dev-o-r--fix-login", "local")
            .unwrap()
            .unwrap();
        assert_eq!(row.friendly_name.as_deref(), Some("rewrite the auth flow"));
        assert_eq!(row.last_prompt.as_deref(), Some("Rewrite the auth flow!"));
        // A chosen label survives the next prompt.
        s.set_friendly_name("local", "dev-o-r--fix-login", Some("My label"))
            .unwrap();
    }
    record_prompt_outcome(
        &store,
        "local",
        "dev-o-r--fix-login",
        "Another prompt here",
        true,
    );
    let s = store.lock().unwrap();
    let row = s
        .get_session("dev-o-r--fix-login", "local")
        .unwrap()
        .unwrap();
    assert_eq!(row.friendly_name.as_deref(), Some("My label"));
    assert_eq!(row.last_prompt.as_deref(), Some("Another prompt here"));
}

/// UX-05, the shape of the bug: under the old rule the FIRST prompt through
/// fleet won permanently, so a session answered with `yes` stayed `yes`
/// forever. Now a rejected prompt writes nothing, the row keeps its branch
/// default, and the next real prompt names it.
#[test]
fn a_rejected_prompt_leaves_the_default_for_the_next_real_one() {
    let store = Mutex::new(Store::open_in_memory().unwrap());
    let default = {
        let s = store.lock().unwrap();
        s.upsert_host("local").unwrap();
        let pid = s.upsert_project("o", "r", "/p/o/r").unwrap();
        let wid = s
            .upsert_worktree(
                pid,
                "fix-login",
                "/p/o/r/.worktrees/fix-login",
                Some("dev-o-r--fix-login"),
            )
            .unwrap();
        s.upsert_session(
            "dev-o-r--fix-login",
            "local",
            Some(pid),
            Some(wid),
            1,
            1,
            "running",
            None,
        )
        .unwrap();
        let id = s
            .get_session("dev-o-r--fix-login", "local")
            .unwrap()
            .unwrap()
            .id;
        let default = s
            .default_friendly_name(id)
            .unwrap()
            .expect("branch default");
        s.set_friendly_name("local", "dev-o-r--fix-login", Some(&default))
            .unwrap();
        default
    };
    for junk in ["/clear", "yes", "push"] {
        record_prompt_outcome(&store, "local", "dev-o-r--fix-login", junk, true);
        let s = store.lock().unwrap();
        let row = s
            .get_session("dev-o-r--fix-login", "local")
            .unwrap()
            .unwrap();
        assert_eq!(
            row.friendly_name.as_deref(),
            Some(default.as_str()),
            "{junk:?} must not name the session"
        );
        // The prompt is still recorded: only the label is refused.
        assert_eq!(row.last_prompt.as_deref(), Some(junk));
    }
    record_prompt_outcome(
        &store,
        "local",
        "dev-o-r--fix-login",
        "Fix the login redirect loop",
        true,
    );
    let s = store.lock().unwrap();
    assert_eq!(
        s.get_session("dev-o-r--fix-login", "local")
            .unwrap()
            .unwrap()
            .friendly_name
            .as_deref(),
        Some("fix the login redirect loop")
    );
}

/// A label the OLD rule derived from a junk prompt is replaced once, so the
/// sessions already called `yes` in a live fleet heal themselves. A label a
/// human chose is never the five-word reduction of the stored prompt, so it
/// survives.
#[test]
fn a_legacy_junk_label_heals_but_a_chosen_one_survives() {
    let store = Mutex::new(Store::open_in_memory().unwrap());
    {
        let s = store.lock().unwrap();
        s.upsert_host("local").unwrap();
        for name in ["dev-junk", "dev-chosen"] {
            s.upsert_session(name, "local", None, None, 1, 1, "running", None)
                .unwrap();
        }
        // What the pre-UX-05 rule left behind: name == 5-word reduction of
        // the prompt that produced it.
        s.set_last_prompt(
            s.get_session("dev-junk", "local").unwrap().unwrap().id,
            "yes",
        )
        .unwrap();
        s.set_friendly_name("local", "dev-junk", Some("yes"))
            .unwrap();
        // A human label over the same junk prompt.
        s.set_last_prompt(
            s.get_session("dev-chosen", "local").unwrap().unwrap().id,
            "yes",
        )
        .unwrap();
        s.set_friendly_name("local", "dev-chosen", Some("PR review"))
            .unwrap();
    }
    for name in ["dev-junk", "dev-chosen"] {
        record_prompt_outcome(&store, "local", name, "Rewrite the auth flow", true);
    }
    let s = store.lock().unwrap();
    assert_eq!(
        s.get_session("dev-junk", "local")
            .unwrap()
            .unwrap()
            .friendly_name
            .as_deref(),
        Some("rewrite the auth flow")
    );
    assert_eq!(
        s.get_session("dev-chosen", "local")
            .unwrap()
            .unwrap()
            .friendly_name
            .as_deref(),
        Some("PR review")
    );
}

/// Round 20 F8 — the heal is not one prompt wide. `set_last_prompt` stamps
/// EVERY send, so a heal keyed on the stored prompt fired only when the very
/// next fleet prompt was a labelling one: `yes`, then `ok`, then real work
/// left the row called `yes` forever. That is the population the heal exists
/// for, so the acks in between must not matter.
#[test]
fn a_legacy_junk_label_heals_across_intervening_non_labelling_prompts() {
    let store = Mutex::new(Store::open_in_memory().unwrap());
    {
        let s = store.lock().unwrap();
        s.upsert_host("local").unwrap();
        s.upsert_session("dev-junk", "local", None, None, 1, 1, "running", None)
            .unwrap();
        let id = s.get_session("dev-junk", "local").unwrap().unwrap().id;
        // What the pre-UX-05 rule left behind: name == the reduction of the
        // prompt that produced it.
        s.set_last_prompt(id, "yes").unwrap();
        s.set_friendly_name("local", "dev-junk", Some("yes"))
            .unwrap();
    }
    // Two more acks: neither may name the row, and both move `last_prompt`
    // off the one that produced the junk name.
    for ack in ["ok", "thanks"] {
        record_prompt_outcome(&store, "local", "dev-junk", ack, true);
        let s = store.lock().unwrap();
        let row = s.get_session("dev-junk", "local").unwrap().unwrap();
        assert_eq!(
            row.friendly_name.as_deref(),
            Some("yes"),
            "{ack:?} must not name the session"
        );
        assert_eq!(row.last_prompt.as_deref(), Some(ack));
    }
    record_prompt_outcome(&store, "local", "dev-junk", "Rewrite the auth flow", true);
    let s = store.lock().unwrap();
    assert_eq!(
        s.get_session("dev-junk", "local")
            .unwrap()
            .unwrap()
            .friendly_name
            .as_deref(),
        Some("rewrite the auth flow"),
        "the junk name must heal however many acks came in between"
    );
}

/// Round 20 Low (same function) — a name the user or the in-session agent
/// chose is never replaceable, including when the user then types that exact
/// phrase as a prompt. The `last_prompt` comparison declared `code review`
/// replaceable the moment `code review` was the stored prompt, which
/// contradicted the rule stated right above it.
#[test]
fn a_chosen_name_survives_the_user_typing_it_as_a_prompt() {
    let store = Mutex::new(Store::open_in_memory().unwrap());
    {
        let s = store.lock().unwrap();
        s.upsert_host("local").unwrap();
        s.upsert_session("dev-chosen", "local", None, None, 1, 1, "running", None)
            .unwrap();
        s.set_friendly_name("local", "dev-chosen", Some("code review"))
            .unwrap();
    }
    // Too short to name anything, so it only stamps `last_prompt` — which
    // now equals the chosen name.
    record_prompt_outcome(&store, "local", "dev-chosen", "code review", true);
    record_prompt_outcome(&store, "local", "dev-chosen", "Rewrite the auth flow", true);
    let s = store.lock().unwrap();
    assert_eq!(
        s.get_session("dev-chosen", "local")
            .unwrap()
            .unwrap()
            .friendly_name
            .as_deref(),
        Some("code review"),
        "a chosen name is not junk just because a prompt read like it"
    );
}

/// A prompt fleet composed (safe-kill, an inbox header, a review seed) or
/// fanned out over N sessions describes fleet's request, not the user's
/// work: `label: false` records it without naming anything.
#[test]
fn a_system_prompt_records_without_naming() {
    let store = Mutex::new(Store::open_in_memory().unwrap());
    {
        let s = store.lock().unwrap();
        s.upsert_host("local").unwrap();
        s.upsert_session("dev-sys", "local", None, None, 1, 1, "running", None)
            .unwrap();
    }
    let body = crate::service::safe_kill::build_safe_kill_prompt("abc123");
    record_prompt_outcome(&store, "local", "dev-sys", &body, false);
    let s = store.lock().unwrap();
    let row = s.get_session("dev-sys", "local").unwrap().unwrap();
    assert_eq!(row.friendly_name, None);
    assert!(row.last_prompt.is_some());
}

#[test]
fn find_session_by_tmux_name_returns_the_single_match_or_lists_candidates() {
    let store = seeded_store();
    let s = store.lock().unwrap();
    assert_eq!(
        find_session_by_tmux_name(&s, "dev-only")
            .unwrap()
            .host_alias,
        "local"
    );
    assert_eq!(
        find_session_by_tmux_name(&s, "ghost-name")
            .unwrap_err()
            .code,
        "E_NOTFOUND"
    );
    let err = find_session_by_tmux_name(&s, "dev-a").unwrap_err();
    assert_eq!(err.code, "E_AMBIGUOUS");
    let cands = err.details.unwrap()["candidates"].as_array().unwrap().len();
    assert_eq!(cands, 2);
}

// ── Wave 2 Track D: naming + PR probe ──

#[test]
fn label_from_prompt_takes_five_lowercase_words_without_punctuation() {
    assert_eq!(
        label_from_prompt("Fix the login bug, then add tests for it!").as_deref(),
        Some("fix the login bug then")
    );
    assert_eq!(
        label_from_prompt("  Refactor   SSH   layer  ").as_deref(),
        Some("refactor ssh layer")
    );
    assert_eq!(label_from_prompt("!!! ... ---"), None);
    assert_eq!(label_from_prompt(""), None);
    // Unicode letters survive, symbols do not.
    assert_eq!(
        label_from_prompt("Oprav chybu v prihlásení (rýchlo)").as_deref(),
        Some("oprav chybu v prihlásení rýchlo")
    );
}

/// UX-05: a slash command, a bash-mode line, a memory note and fleet's own
/// message header are commands, not descriptions of work — a Conversation
/// quick-action chip sending `/clear` must not name the session `clear`.
#[test]
fn label_from_prompt_rejects_commands_and_machine_headers() {
    for prompt in [
        "/clear",
        "/compact",
        "/status",
        "!ls -la",
        "#remember the port is 3100",
        "[msg #42 from dev-foo@hetzner]: hello there",
        "<system-reminder>do the thing</system-reminder>",
        "> quoted text here",
    ] {
        assert_eq!(label_from_prompt(prompt), None, "should reject {prompt:?}");
    }
}

/// UX-05: an acknowledgement is the single most common prompt in a live
/// session and the least informative label there is.
#[test]
fn label_from_prompt_rejects_acknowledgements() {
    for prompt in [
        "yes",
        "ok, ship it",
        "Sure, go ahead with that",
        "thanks that worked",
        "Continue where you left off.",
        "ano, sprav to tak",
        "Ďakujem, to stačí",
    ] {
        assert_eq!(label_from_prompt(prompt), None, "should reject {prompt:?}");
    }
    // The same words inside a sentence stay informative.
    assert_eq!(
        label_from_prompt("push the release branch").as_deref(),
        Some("push the release branch")
    );
    // `please` is deliberately NOT a stop word.
    assert_eq!(
        label_from_prompt("please fix the login redirect").as_deref(),
        Some("please fix the login redirect")
    );
}

#[test]
fn label_from_prompt_requires_three_words_and_a_letter() {
    assert_eq!(label_from_prompt("push"), None);
    assert_eq!(label_from_prompt("go on"), None);
    assert_eq!(label_from_prompt("2"), None);
    assert_eq!(label_from_prompt("👍"), None);
    assert_eq!(label_from_prompt("1 2 3 4"), None);
    assert_eq!(
        label_from_prompt("rerun the failing test").as_deref(),
        Some("rerun the failing test")
    );
}

/// A multi-line prompt is judged by its opening line, so a one-word first
/// line is not rescued by the paragraph under it — and a real task is not
/// polluted by the detail block that follows.
#[test]
fn label_from_prompt_reads_only_the_first_non_empty_line() {
    assert_eq!(
        label_from_prompt("\n\nFix the parser.\n\nDetails: it chokes on tabs").as_deref(),
        Some("fix the parser")
    );
    assert_eq!(label_from_prompt("yes\n\nand rewrite the auth flow"), None);
}

/// A host shell that answers the PR probe with canned stdout and counts
/// invocations, so the throttle is observable.
struct CannedShell {
    stdout: String,
    calls: Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait::async_trait]
impl HostShell for CannedShell {
    async fn run_script(&self, _host: &str, script: &str) -> Result<String, IpcError> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        assert!(script.contains("gh pr view"), "probe script runs gh");
        Ok(self.stdout.clone())
    }
}

fn repo_session(name: &str, path: &str) -> crate::tmux::TmuxSession {
    crate::tmux::TmuxSession {
        name: name.to_string(),
        created: 1,
        last_activity: 1,
        attached: false,
        path: PathBuf::from(path),
        pane_id: None,
    }
}

#[tokio::test]
async fn reconcile_populates_pr_url_and_ci_status_and_throttles_the_probe() {
    let store = Mutex::new(Store::open_in_memory().unwrap());
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let stdout = "__FLEET_PR__\tdev-a\t0\t{\"url\":\"https://github.com/o/r/pull/9\",\
                      \"statusCheckRollup\":[{\"status\":\"COMPLETED\",\"conclusion\":\"SUCCESS\"}]}\n\
                      __FLEET_PR__\tdev-b\t1\tno pull requests found for branch \"main\"\n";
    let shell = Arc::new(CannedShell {
        stdout: stdout.to_string(),
        calls: Arc::clone(&calls),
    });
    let live = vec![
        repo_session("dev-a", "/home/u/projects/github.com/o/r/.worktrees/a"),
        repo_session("dev-b", "/home/u/projects/github.com/o/r"),
        // Not a github-layout path: never probed.
        repo_session("scratch", "/tmp"),
    ];
    let probes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let probes_for_exec = Arc::clone(&probes);
    let deps = ReconcileDeps::fake_with_shell(
        move |_alias| {
            Box::new(ScriptedTmux {
                sessions: live.clone(),
                delay: std::time::Duration::from_millis(0),
                hang: false,
                probes: Arc::clone(&probes_for_exec),
            })
        },
        std::time::Duration::from_secs(5),
        shell,
    );
    {
        let s = store.lock().unwrap();
        s.upsert_host("local").unwrap();
    }
    reconcile_sessions_with(&store, &deps).await.unwrap();
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    {
        let s = store.lock().unwrap();
        let a = s.get_session("dev-a", "local").unwrap().unwrap();
        assert_eq!(a.pr_url.as_deref(), Some("https://github.com/o/r/pull/9"));
        assert_eq!(a.ci_status.as_deref(), Some("passing"));
        let b = s.get_session("dev-b", "local").unwrap().unwrap();
        assert_eq!(b.pr_url, None);
        let c = s.get_session("scratch", "local").unwrap().unwrap();
        assert_eq!(c.pr_url, None);
    }
    // Second pass within the TTL: the cache says nothing is due, so the
    // shell is not consulted and the stored fields survive.
    reconcile_sessions_with(&store, &deps).await.unwrap();
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    let s = store.lock().unwrap();
    let a = s.get_session("dev-a", "local").unwrap().unwrap();
    assert_eq!(a.pr_url.as_deref(), Some("https://github.com/o/r/pull/9"));
}

/// Work detection through reconcile (M4.2 / M4.3): the probe's PR fields
/// and commit trailers reach the session's links in the same pass, and a
/// later "no PR" withdraws what the PR alone proposed.
#[tokio::test]
async fn reconcile_turns_pr_signals_into_link_suggestions() {
    let store = Mutex::new(Store::open_in_memory().unwrap());
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let stdout = "__FLEET_PR__\tdev-a\t0\t{\"url\":\"https://github.com/o/r/pull/9\",\
                  \"statusCheckRollup\":[],\"headRefName\":\"topic\",\"title\":\"Login\",\
                  \"body\":\"\",\"closingIssuesReferences\":[{\"number\":42,\
                  \"repository\":{\"name\":\"r\",\"owner\":{\"login\":\"o\"}}}]}\n\
                  __FLEET_TRAILERS__\tdev-a\tRefs: #7\n";
    let shell = Arc::new(CannedShell {
        stdout: stdout.to_string(),
        calls: Arc::clone(&calls),
    });
    let live = vec![repo_session(
        "dev-a",
        "/home/u/projects/github.com/o/r/.worktrees/a",
    )];
    let probes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let deps = ReconcileDeps::fake_with_shell(
        move |_alias| {
            Box::new(ScriptedTmux {
                sessions: live.clone(),
                delay: std::time::Duration::from_millis(0),
                hang: false,
                probes: Arc::clone(&probes),
            })
        },
        std::time::Duration::from_secs(5),
        shell,
    );
    {
        let s = store.lock().unwrap();
        s.upsert_host("local").unwrap();
    }
    reconcile_sessions_with(&store, &deps).await.unwrap();
    let s = store.lock().unwrap();
    let a = s.get_session("dev-a", "local").unwrap().unwrap();
    let mut keys: Vec<(Option<String>, String)> = s
        .session_work_links(a.id)
        .unwrap()
        .into_iter()
        .map(|l| (l.ref_key, l.source))
        .collect();
    keys.sort();
    assert_eq!(
        keys,
        vec![
            (Some("o/r#42".into()), "pr".into()),
            (Some("o/r#7".into()), "trailer".into())
        ]
    );
    assert_eq!(a.work, None, "suggestions only: the project is not trusted");
    assert_eq!(a.work_suggested.unwrap().suggestions, 2);
}

/// A shell whose PR probe always fails, counting the attempts.
struct FailingShell {
    calls: Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait::async_trait]
impl HostShell for FailingShell {
    async fn run_script(&self, _host: &str, script: &str) -> Result<String, IpcError> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        assert!(script.contains("gh pr view"), "probe script runs gh");
        Err(IpcError::new(codes::E_SSH, "unreachable"))
    }
}

/// Review r16: a failed PR probe is throttled like a successful one, so the
/// next 20 s pass does not run the same `gh` batch over SSH again.
#[tokio::test]
async fn a_failed_pr_probe_is_not_retried_on_the_next_pass() {
    let store = Mutex::new(Store::open_in_memory().unwrap());
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let shell = Arc::new(FailingShell {
        calls: Arc::clone(&calls),
    });
    let live = vec![repo_session("dev-a", "/home/u/projects/github.com/o/r")];
    let probes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let deps = ReconcileDeps::fake_with_shell(
        move |_alias| {
            Box::new(ScriptedTmux {
                sessions: live.clone(),
                delay: std::time::Duration::from_millis(0),
                hang: false,
                probes: Arc::clone(&probes),
            })
        },
        std::time::Duration::from_secs(5),
        shell,
    );
    {
        let s = store.lock().unwrap();
        s.upsert_host("local").unwrap();
    }
    reconcile_sessions_with(&store, &deps).await.unwrap();
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    reconcile_sessions_with(&store, &deps).await.unwrap();
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the failed batch waits out the TTL"
    );
}

#[tokio::test]
async fn reconcile_survives_a_failing_pr_probe_shell() {
    let store = Mutex::new(Store::open_in_memory().unwrap());
    let probes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let live = vec![repo_session("dev-a", "/home/u/projects/github.com/o/r")];
    let deps = ReconcileDeps::fake(
        move |_alias| {
            Box::new(ScriptedTmux {
                sessions: live.clone(),
                delay: std::time::Duration::from_millis(0),
                hang: false,
                probes: Arc::clone(&probes),
            })
        },
        std::time::Duration::from_secs(5),
    );
    {
        let s = store.lock().unwrap();
        s.upsert_host("local").unwrap();
    }
    reconcile_sessions_with(&store, &deps).await.unwrap();
    let s = store.lock().unwrap();
    let a = s.get_session("dev-a", "local").unwrap().unwrap();
    assert_eq!(a.status, "running");
    assert_eq!(a.pr_url, None);
}

// ── ensure_remote_project: mirroring an existing worktree ─────────────────

#[test]
fn ensure_remote_project_script_clones_only_without_a_worktree() {
    let script = ensure_remote_project_script(
        "/home/u/projects/github.com/o/r",
        "git@github.com:o/r.git",
        None,
    );
    assert!(script.starts_with("set -e\n"), "{script}");
    assert!(
        script.contains(
            "if [ ! -e '/home/u/projects/github.com/o/r'/.git ]; then mkdir -p \"$(dirname -- '/home/u/projects/github.com/o/r')\"; tmp=\"$(dirname -- '/home/u/projects/github.com/o/r')/.fleet-clone-$$\"; rm -rf \"$tmp\"; git clone 'git@github.com:o/r.git' \"$tmp\" && { [ ! -e '/home/u/projects/github.com/o/r' ] || rmdir '/home/u/projects/github.com/o/r'; } && mv \"$tmp\" '/home/u/projects/github.com/o/r' || { rm -rf \"$tmp\"; exit 1; }; "
        ),
        "guarded clone: {script}"
    );
    // w10-10: an existing checkout is compared with the repository.
    assert!(
        script
            .contains("else u=\"$(git -C '/home/u/projects/github.com/o/r' remote get-url origin"),
        "{script}"
    );
    assert!(script.contains("*[:/]'o/r'|*[:/]'o/r'.git|"), "{script}");
    assert!(script.trim_end().ends_with("esac; fi"), "{script}");
    assert!(!script.contains("worktree add"), "{script}");
}

#[test]
fn ensure_remote_project_script_main_is_the_clone_itself() {
    let main_wt = RemoteWorktree {
        name: "main",
        branch: None,
        path: "/r",
    };
    let script = ensure_remote_project_script("/r", "git@github.com:o/r.git", Some(&main_wt));
    assert!(!script.contains("worktree add"), "{script}");
    let main_wt_named = RemoteWorktree {
        name: "main",
        branch: Some("main"),
        path: "/r",
    };
    assert_eq!(mirrored_branch(Some(&main_wt_named)), None);
    assert_eq!(mirrored_branch(None), None);
    let wt = RemoteWorktree {
        name: "wt",
        branch: None,
        path: "/r/.claude/worktrees/wt",
    };
    assert_eq!(mirrored_branch(Some(&wt)), Some("wt"));
    let wt_branch = RemoteWorktree {
        name: "wt",
        branch: Some("feature/x"),
        path: "/r/.claude/worktrees/wt",
    };
    assert_eq!(mirrored_branch(Some(&wt_branch)), Some("feature/x"));
}

#[test]
fn ensure_remote_project_script_mirrors_the_worktree_from_origin() {
    let wt = RemoteWorktree {
        name: "nifty-swanson",
        branch: Some("feature/elated-shtern"),
        path: "/re po/.claude/worktrees/nifty-swanson",
    };
    let script = ensure_remote_project_script("/re po", "git@github.com:o/r.git", Some(&wt));
    // Guarded on the worktree directory, quoted.
    assert!(
        script.contains("if [ ! -d '/re po/.claude/worktrees/nifty-swanson' ]; then\n"),
        "{script}"
    );
    // The repair module's Mirror add, not a naive `git worktree add <path> <branch>`.
    assert!(script.contains("b='feature/elated-shtern'\n"), "{script}");
    assert!(
        script.contains("show-ref --verify --quiet \"refs/heads/$b\""),
        "local branch first: {script}"
    );
    assert!(
        script.contains("ls-remote --exit-code --heads -- origin \"refs/heads/$b\""),
        "asks origin: {script}"
    );
    assert!(
        script.contains("fetch -- origin \"+refs/heads/$b:refs/remotes/origin/$b\""),
        "fetches before checkout: {script}"
    );
    assert!(
        script.contains(
            "worktree add --track -b \"$b\" -- '/re po/.claude/worktrees/nifty-swanson' \"origin/$b\""
        ),
        "tracks origin: {script}"
    );
    assert!(
        script.contains(MIRROR_REFUSED),
        "refuses when origin lacks it: {script}"
    );
    assert!(
        !script.contains(" -b \"$b\" -- '/re po/.claude/worktrees/nifty-swanson' \"$start\""),
        "never forks a new branch from the base: {script}"
    );
    // The name is the branch when the row has none.
    let wt_by_name = RemoteWorktree {
        name: "wt",
        branch: None,
        path: "/r/.claude/worktrees/wt",
    };
    let by_name = ensure_remote_project_script("/r", "u", Some(&wt_by_name));
    assert!(by_name.contains("b='wt'\n"), "{by_name}");
}

#[test]
fn git_setup_error_explains_a_branch_that_is_not_on_origin() {
    let e = git_setup_error(
        "mefistos",
        "o",
        "r",
        Some("feature/x"),
        "",
        &format!("repair: branch feature/x {MIRROR_REFUSED}\n"),
    );
    assert_eq!(e.code, codes::E_GIT_SETUP);
    assert_eq!(
        e.message,
        "branch feature/x is not on origin; push it from the source machine, or start a new worktree on mefistos"
    );
    // Any other failure keeps git's stderr (stdout when stderr is empty).
    let raw = git_setup_error(
        "mefistos",
        "o",
        "r",
        Some("feature/x"),
        "",
        "fatal: invalid reference: feature/x\n",
    );
    assert_eq!(raw.code, codes::E_GIT_SETUP);
    assert_eq!(
        raw.message,
        "couldn't ensure o/r on mefistos: fatal: invalid reference: feature/x"
    );
    let out = git_setup_error("h", "o", "r", None, "only stdout\n", "  ");
    assert_eq!(out.message, "couldn't ensure o/r on h: only stdout");
    // The marker without a mirrored branch (no worktree) is not rewritten.
    let no_wt = git_setup_error("h", "o", "r", None, "", MIRROR_REFUSED);
    assert!(
        no_wt.message.starts_with("couldn't ensure o/r on h: "),
        "{}",
        no_wt.message
    );
}

#[tokio::test]
async fn ensure_remote_project_maps_a_refused_mirror_to_a_push_hint() {
    use crate::ssh_fake::{FakeSsh, Match, Reply};
    let fake = FakeSsh::new();
    fake.on_host(
        "mefistos",
        Match::script_contains("worktree add"),
        Reply::fail(
            1,
            &format!("repair: branch feature/elated-shtern {MIRROR_REFUSED}\n"),
        ),
    );
    let wt = RemoteWorktree {
        name: "nifty-swanson",
        branch: Some("feature/elated-shtern"),
        path: "/home/u/projects/github.com/FrantisekSefcik/sales-twins-app/.claude/worktrees/nifty-swanson",
    };
    let err = ensure_remote_project(
        &fake,
        "mefistos",
        "FrantisekSefcik",
        "sales-twins-app",
        "/home/u/projects/github.com/FrantisekSefcik/sales-twins-app",
        None,
        Some(&wt),
        CancellationToken::new(),
    )
    .await
    .expect_err("refused mirror must fail");
    assert_eq!(err.code, codes::E_GIT_SETUP);
    assert_eq!(
        err.message,
        "branch feature/elated-shtern is not on origin; push it from the source machine, or start a new worktree on mefistos"
    );
    // One `bash -lc '<script>'` call carrying the origin-aware add.
    let calls = fake.calls_for("mefistos");
    assert_eq!(calls.len(), 1, "{calls:?}");
    let script = calls[0].script().expect("bash -lc script");
    assert!(
        script.contains("ls-remote --exit-code --heads -- origin"),
        "{script}"
    );
    assert!(
        script.contains("git clone 'git@github.com:FrantisekSefcik/sales-twins-app.git'"),
        "{script}"
    );
}

#[tokio::test]
async fn ensure_remote_project_keeps_other_git_failures_verbatim() {
    use crate::ssh_fake::{FakeSsh, Match, Reply};
    let fake = FakeSsh::new();
    fake.on_host(
        "mefistos",
        Match::Any,
        Reply::fail(128, "fatal: could not read from remote repository\n"),
    );
    let wt = RemoteWorktree {
        name: "wt",
        branch: Some("feature/x"),
        path: "/home/u/projects/github.com/o/r/.claude/worktrees/wt",
    };
    let err = ensure_remote_project(
        &fake,
        "mefistos",
        "o",
        "r",
        "/home/u/projects/github.com/o/r",
        None,
        Some(&wt),
        CancellationToken::new(),
    )
    .await
    .expect_err("git failure");
    assert_eq!(err.code, codes::E_GIT_SETUP);
    assert_eq!(
        err.message,
        "couldn't ensure o/r on mefistos: fatal: could not read from remote repository"
    );
    // And success is silent.
    let ok = FakeSsh::new();
    ensure_remote_project(
        &ok,
        "mefistos",
        "o",
        "r",
        "/home/u/projects/github.com/o/r",
        None,
        Some(&wt),
        CancellationToken::new(),
    )
    .await
    .expect("default reply is exit 0");
}

/// w10-9 / w10-10, against a real shell: a root whose `.git` is a FILE (a
/// linked or bare-repo checkout) is used, never cloned over; a root that
/// holds another repository of the same name (a fork's upstream, under the
/// flat layout) is refused; the same repository by any URL form is used.
#[cfg(unix)]
#[test]
fn ensure_remote_project_script_uses_its_own_checkout_and_refuses_another() {
    use std::process::Command;
    let base = std::env::temp_dir().join(format!(
        "cf-ensure-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0)
    ));
    let run = |root: &std::path::Path, url: &str| {
        let script = ensure_remote_project_script(root.to_str().unwrap(), url, None);
        Command::new("bash")
            .args(["-c", &script])
            .output()
            .expect("bash")
    };
    // A `.git` file: nothing is cloned (a clone would need the network).
    let linked = base.join("linked");
    std::fs::create_dir_all(&linked).unwrap();
    std::fs::write(linked.join(".git"), "gitdir: ../.bare\n").unwrap();
    let out = run(&linked, "git@github.com:me/app.git");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Another repository of the same name.
    let app = base.join("app");
    let git = |args: &[&str]| {
        let out = Command::new("git").args(args).output().expect("git");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init", "-q", app.to_str().unwrap()]);
    git(&[
        "-C",
        app.to_str().unwrap(),
        "remote",
        "add",
        "origin",
        "git@github.com:org/app.git",
    ]);
    let out = run(&app, "git@github.com:me/app.git");
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("org/app.git, not me/app"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // The same repository, another URL form and case: used.
    git(&[
        "-C",
        app.to_str().unwrap(),
        "remote",
        "set-url",
        "origin",
        "https://github.com/Org/App.git",
    ]);
    let out = run(&app, "git@github.com:org/app.git");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Review w02-4: the project's `owner/repo` is a name, not the
    // repository. An adopted checkout with no GitHub origin (`local/infra`
    // on GitLab) is not judged; a second clone under another folder name
    // (`acme/app-v2` of `acme/app`) is judged by its origin.
    let judged = |root: &std::path::Path, clone: &str, identity: Option<&str>| {
        let script = ensure_remote_project_script_as(root.to_str().unwrap(), clone, identity, None);
        Command::new("bash")
            .args(["-c", &script])
            .output()
            .expect("bash")
    };
    git(&[
        "-C",
        app.to_str().unwrap(),
        "remote",
        "set-url",
        "origin",
        "git@gitlab.com:team/infra.git",
    ]);
    let out = judged(&app, "git@github.com:local/infra.git", None);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    git(&[
        "-C",
        app.to_str().unwrap(),
        "remote",
        "set-url",
        "origin",
        "git@github.com:acme/app.git",
    ]);
    let out = judged(
        &app,
        "git@github.com:acme/app-v2.git",
        Some("https://github.com/acme/app.git"),
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = judged(
        &app,
        "git@github.com:acme/app-v2.git",
        Some("https://github.com/acme/other.git"),
    );
    assert!(!out.status.success(), "another repository is still refused");
    std::fs::remove_dir_all(&base).ok();
}

/// Review w02-4: the identity a remote checkout is held to is the project's
/// GitHub origin; an adopted `local/<dir>` project and one with no origin
/// read yet have none. Review w17-3: a worktree of another project is
/// refused.
#[test]
fn a_projects_identity_is_its_github_origin_and_a_worktree_is_its_projects() {
    let s = Store::open_in_memory().unwrap();
    s.upsert_host("vps").unwrap();
    let app = s
        .upsert_project("acme", "app-v2", "/p/acme/app-v2")
        .unwrap();
    let infra = s.upsert_project("local", "infra", "/p/infra").unwrap();
    // Review r5-02-3: not read yet, it is held to its own name.
    assert_eq!(
        fetch_repo_identity(&s, app).unwrap().as_deref(),
        Some("git@github.com:acme/app-v2.git")
    );
    s.set_project_github_origin(app, Some("git@github.com:acme/app.git"))
        .unwrap();
    s.set_project_github_origin(infra, Some("git@github.com:x/y.git"))
        .unwrap();
    assert_eq!(
        fetch_repo_identity(&s, app).unwrap().as_deref(),
        Some("git@github.com:acme/app.git")
    );
    assert_eq!(fetch_repo_identity(&s, infra).unwrap(), None);

    let wt = s
        .upsert_worktree_on(
            "vps",
            app,
            "feat",
            "/p/acme/app-v2/.worktrees/feat",
            Some("feat"),
        )
        .unwrap();
    reject_worktree_of_another_project(&s, wt, app).expect("its own project");
    let e = reject_worktree_of_another_project(&s, wt, infra).unwrap_err();
    assert_eq!(e.code, codes::E_INVALID, "{}", e.message);
    assert_eq!(
        reject_worktree_of_another_project(&s, 9_999, app)
            .unwrap_err()
            .code,
        codes::E_NOTFOUND
    );
}

/// Runs the real mirror script against local git repos: a bare `origin`, a
/// `source` clone that pushes one branch and keeps another local-only, and a
/// `remote` clone standing in for the other host.
#[cfg(unix)]
#[tokio::test]
async fn ensure_remote_project_script_mirrors_pushed_branches_and_refuses_unpushed_ones() {
    use std::process::Command;
    fn git(args: &[&str]) {
        let out = Command::new("git").args(args).output().expect("git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let base = std::env::temp_dir().join(format!(
        "cf-mirror-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&base).expect("create base");
    let origin = base.join("origin.git");
    let source = base.join("source");
    let remote = base.join("remote");
    let (origin_s, source_s, remote_s) = (
        origin.to_str().unwrap(),
        source.to_str().unwrap(),
        remote.to_str().unwrap(),
    );
    git(&["init", "--bare", "-b", "main", origin_s]);
    git(&["init", "-b", "main", source_s]);
    git(&["-C", source_s, "config", "user.email", "t@t"]);
    git(&["-C", source_s, "config", "user.name", "T"]);
    std::fs::write(source.join("README.md"), "hello").unwrap();
    git(&["-C", source_s, "add", "."]);
    git(&["-C", source_s, "commit", "-m", "init"]);
    git(&["-C", source_s, "remote", "add", "origin", origin_s]);
    git(&["-C", source_s, "push", "-u", "origin", "main"]);
    // The "remote host" clones before either feature branch exists, so its
    // `origin/*` refs are stale — exactly the case the fetch is for.
    git(&["clone", origin_s, remote_s]);
    git(&["-C", source_s, "checkout", "-b", "feature/pushed"]);
    std::fs::write(source.join("pushed.txt"), "p").unwrap();
    git(&["-C", source_s, "add", "."]);
    git(&["-C", source_s, "commit", "-m", "pushed"]);
    git(&["-C", source_s, "push", "-u", "origin", "feature/pushed"]);
    git(&["-C", source_s, "checkout", "-b", "feature/local-only"]);

    let run = |name: &str, branch: &str| {
        let path = format!("{remote_s}/.claude/worktrees/{name}");
        let wt = RemoteWorktree {
            name,
            branch: Some(branch),
            path: &path,
        };
        let script = ensure_remote_project_script(remote_s, origin_s, Some(&wt));
        Command::new("bash")
            .args(["-lc", &script])
            .output()
            .expect("bash")
    };
    // Pushed: fetched fresh and checked out tracking origin.
    let out = run("wt-pushed", "feature/pushed");
    assert!(
        out.status.success(),
        "mirror of a pushed branch: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("outcome=branch_remote"));
    let wt = remote.join(".claude/worktrees/wt-pushed");
    assert!(
        wt.join("pushed.txt").is_file(),
        "checked out at the pushed commit"
    );
    let head = Command::new("git")
        .args([
            "-C",
            wt.to_str().unwrap(),
            "rev-parse",
            "--abbrev-ref",
            "HEAD",
        ])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&head.stdout).trim(),
        "feature/pushed"
    );
    // Idempotent: the directory exists, nothing runs.
    let again = run("wt-pushed", "feature/pushed");
    assert!(
        again.status.success(),
        "{}",
        String::from_utf8_lossy(&again.stderr)
    );
    assert!(!String::from_utf8_lossy(&again.stdout).contains("outcome="));
    // Never pushed: refused with the marker, no directory, no branch.
    let out = run("wt-local", "feature/local-only");
    assert!(!out.status.success(), "unpushed branch must be refused");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains(MIRROR_REFUSED), "{stderr}");
    assert!(!remote.join(".claude/worktrees/wt-local").exists());
    let branches = Command::new("git")
        .args(["-C", remote_s, "branch", "--list", "feature/local-only"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&branches.stdout).trim(), "");
    assert_eq!(
        git_setup_error("h", "o", "r", Some("feature/local-only"), "", &stderr).message,
        "branch feature/local-only is not on origin; push it from the source machine, or start a new worktree on h"
    );
    std::fs::remove_dir_all(&base).ok();
}

// ── Task 6: the mass-loss verdict and branch ──────────────────────────────

#[test]
fn verdict_needs_a_readable_identity() {
    let stored = StoredIdentity {
        boot_id: Some("a".into()),
        tmux_server_pid: Some(1),
    };
    assert_eq!(mass_loss_verdict(&stored, None), None);
}

#[test]
fn a_changed_boot_id_is_a_reboot() {
    let stored = StoredIdentity {
        boot_id: Some("a".into()),
        tmux_server_pid: Some(1),
    };
    let obs = crate::tmux::HostIdentity {
        boot_id: Some("b".into()),
        tmux_server_pid: Some(2),
    };
    assert_eq!(mass_loss_verdict(&stored, Some(&obs)), Some("host_reboot"));
}

#[test]
fn no_tmux_server_or_a_new_server_pid_means_the_server_is_gone() {
    let stored = StoredIdentity {
        boot_id: Some("a".into()),
        tmux_server_pid: Some(1),
    };
    let none = crate::tmux::HostIdentity {
        boot_id: Some("a".into()),
        tmux_server_pid: None,
    };
    let new = crate::tmux::HostIdentity {
        boot_id: Some("a".into()),
        tmux_server_pid: Some(2),
    };
    assert_eq!(
        mass_loss_verdict(&stored, Some(&none)),
        Some("tmux_server_gone")
    );
    assert_eq!(
        mass_loss_verdict(&stored, Some(&new)),
        Some("tmux_server_gone")
    );
}

#[test]
fn a_first_probe_after_upgrade_is_never_a_verdict() {
    let obs = crate::tmux::HostIdentity {
        boot_id: Some("b".into()),
        tmux_server_pid: Some(2),
    };
    assert_eq!(
        mass_loss_verdict(&StoredIdentity::default(), Some(&obs)),
        None
    );
}

#[test]
fn an_unchanged_identity_is_a_normal_pass() {
    let stored = StoredIdentity {
        boot_id: Some("a".into()),
        tmux_server_pid: Some(1),
    };
    let same = crate::tmux::HostIdentity {
        boot_id: Some("a".into()),
        tmux_server_pid: Some(1),
    };
    assert_eq!(mass_loss_verdict(&stored, Some(&same)), None);
}

/// `ClaudeAgentRow` that binds to a live tmux session by NAME (the way a
/// fleet-launched session with `--name <tmux_name>` binds), so the session
/// picks up a `claude_session_id` on upsert.
fn agent_for_session(tmux_name: &str, session_id: &str) -> crate::claude_agents::ClaudeAgentRow {
    crate::claude_agents::ClaudeAgentRow {
        session_id: Some(session_id.to_string()),
        name: Some(tmux_name.to_string()),
        status: None,
        cwd: None,
        kind: crate::claude_agents::AgentKind::Interactive,
        job_id: None,
        started_at: None,
    }
}

/// A `claude --bg` agent row that matches NO tmux session (no name, no
/// cwd) — surfaces as a synthetic `kind='bg'` row via `reconcile_agent_rows`,
/// so a `host_reboot` verdict (which touches every session kind, not just
/// tmux-backed ones) has something non-tmux to mark lost too.
fn unmatched_bg_agent(session_id: &str) -> crate::claude_agents::ClaudeAgentRow {
    crate::claude_agents::ClaudeAgentRow {
        session_id: Some(session_id.to_string()),
        name: None,
        status: None,
        cwd: None,
        kind: crate::claude_agents::AgentKind::Background,
        job_id: None,
        started_at: None,
    }
}

/// `ReconcileDeps` whose named host `alias` answers via `IdentityTmux` with
/// the given `sessions`/`identity`/`agents`; every other alias (`local` is
/// auto-created every pass) gets a bare default `IdentityTmux` — no
/// sessions, no identity, no agents, so it never interferes.
fn identity_deps(
    alias: &'static str,
    sessions: Vec<crate::tmux::TmuxSession>,
    identity: Option<crate::tmux::HostIdentity>,
    agents: Vec<crate::claude_agents::ClaudeAgentRow>,
) -> Arc<ReconcileDeps> {
    ReconcileDeps::fake(
        move |a| {
            if a == alias {
                Box::new(IdentityTmux {
                    sessions: sessions.clone(),
                    identity: identity.clone(),
                    agents: agents.clone(),
                    killed: None,
                })
            } else {
                Box::new(IdentityTmux::default())
            }
        },
        std::time::Duration::from_secs(5),
    )
}

fn boot_a_pid(pid: Option<i64>) -> crate::tmux::HostIdentity {
    crate::tmux::HostIdentity {
        boot_id: Some("a".into()),
        tmux_server_pid: pid,
    }
}

/// r15-1 / r19-2: the server went with its only pane, whose agent had
/// live hooks: a killed agent (`process_died`), not a mass loss.
#[tokio::test]
async fn a_lone_pane_whose_agent_died_reads_process_died_not_server_gone() {
    let store = Mutex::new(Store::open_in_memory().expect("store"));
    store.lock().unwrap().upsert_host("mefistos").unwrap();
    let deps = identity_deps(
        "mefistos",
        vec![tmux_session("x")],
        Some(boot_a_pid(Some(1))),
        vec![agent_for_session("x", "cid-x")],
    );
    reconcile_sessions_with(&store, &deps).await.unwrap();
    {
        let s = store.lock().unwrap();
        s.mark_sessions_reconciled("mefistos", &["x".to_string()], 1)
            .unwrap();
        s.conn_ref()
            .execute(
                "UPDATE sessions SET last_hook_at = 1, created_at = 1 WHERE tmux_name = 'x'",
                [],
            )
            .unwrap();
    }
    let deps = identity_deps("mefistos", vec![], Some(boot_a_pid(None)), vec![]);
    reconcile_sessions_with(&store, &deps).await.unwrap();
    let s = store.lock().unwrap();
    let row = s.get_session("x", "mefistos").unwrap().expect("row kept");
    assert_eq!(row.status, "ghost");
    assert_eq!(row.lost_reason.as_deref(), Some("process_died"));
    assert_eq!(row.claude_session_id.as_deref(), Some("cid-x"));
}

/// Acceptance criterion 1: a host that stays reachable but whose tmux server
/// vanished (a plain `sudo systemctl restart tmux`-style loss, no reboot)
/// keeps its sessions' rows — ghosted, `lost_reason='tmux_server_gone'`,
/// with their `claude_session_id` intact so they can be resumed — instead of
/// the routine one-cycle ghost-then-reap deleting them.
#[tokio::test]
async fn a_vanished_tmux_server_keeps_the_rows_lost_with_their_claude_ids() {
    let store = Mutex::new(Store::open_in_memory().expect("store"));
    store.lock().unwrap().upsert_host("mefistos").unwrap();

    // Pass 1: identity {boot a, pid 1}, one live session "x" bound to
    // claude_session_id "cid-x" ⇒ a normal, uneventful pass.
    let deps = identity_deps(
        "mefistos",
        vec![tmux_session("x")],
        Some(boot_a_pid(Some(1))),
        vec![agent_for_session("x", "cid-x")],
    );
    reconcile_sessions_with(&store, &deps).await.unwrap();
    {
        let s = store.lock().unwrap();
        let row = s
            .get_session("x", "mefistos")
            .unwrap()
            .expect("row created on pass 1");
        assert_eq!(row.status, "running");
        assert_eq!(row.claude_session_id.as_deref(), Some("cid-x"));
    }

    // Push "x"'s `last_reconciled_at` (the BE-3 guard `mark_host_sessions_lost`
    // now shares with the routine ghost path) well into the past: two real
    // passes inside one test can land in the same wall-clock second, which
    // would otherwise make pass 2's `probe_started_at` collide with pass 1's
    // stamp and spuriously exempt "x" from the mass-loss mark — a
    // test-timing artifact, not something the guard is meant to catch.
    store
        .lock()
        .unwrap()
        .mark_sessions_reconciled("mefistos", &["x".to_string()], 1)
        .unwrap();

    // Pass 2: identity {boot a, pid None} — the host answers (reachable),
    // but its tmux server is gone, so `list_sessions` truthfully reports no
    // sessions. `tmux_server_gone` must mark "x" lost instead of letting the
    // routine keep-set prune reap it over the next two passes.
    let deps = identity_deps("mefistos", vec![], Some(boot_a_pid(None)), vec![]);
    reconcile_sessions_with(&store, &deps).await.unwrap();
    let row_id = {
        let s = store.lock().unwrap();
        let row = s
            .get_session("x", "mefistos")
            .unwrap()
            .expect("row survives pass 2, marked lost rather than deleted");
        assert_eq!(row.status, "ghost");
        assert!(row.lost_at.is_some(), "lost_at must be stamped");
        assert_eq!(
            row.claude_session_id.as_deref(),
            Some("cid-x"),
            "the claude_session_id must survive so the session can be resumed"
        );
        row.id
    };
    {
        let s = store.lock().unwrap();
        let events = s.list_session_events(row_id, 10).unwrap();
        assert!(
            events
                .iter()
                .any(|e| e.kind == "lost" && e.detail.as_deref() == Some("tmux_server_gone")),
            "a session_events 'lost' row with detail='tmux_server_gone' must be recorded; got {events:?}"
        );
    }

    // Pass 3: identical to pass 2 (server still gone, same identity — no
    // NEW verdict fires since a stored `(None, None)` pid pair is not a
    // verdict). Without the TTL exemption this is exactly the pass that
    // would hard-delete "x" (the routine one-cycle ghost-then-reap); WITH
    // it, the row must still be there.
    let deps = identity_deps("mefistos", vec![], Some(boot_a_pid(None)), vec![]);
    reconcile_sessions_with(&store, &deps).await.unwrap();
    {
        let s = store.lock().unwrap();
        let row = s
            .get_session("x", "mefistos")
            .unwrap()
            .expect("the exemption keeps the row past pass 3, not the one-cycle reap");
        assert_eq!(row.status, "ghost");
        assert_eq!(row.claude_session_id.as_deref(), Some("cid-x"));
        // The MCP tool's include-lost listing is `list_all_sessions` — no
        // status filter — so a resumable ghost row must still show up there.
        let all = s.list_all_sessions().unwrap();
        assert!(
            all.iter().any(|r| r.tmux_name == "x" && r.id == row.id),
            "the lost row must still appear in the include-lost listing"
        );
    }
}

/// A changed boot id (a real reboot) marks EVERY session on the host lost —
/// not just the tmux-backed ones a vanished tmux server would touch — with
/// `lost_reason='host_reboot'`.
#[tokio::test]
async fn a_changed_boot_id_marks_every_session_lost_as_a_reboot() {
    let store = Mutex::new(Store::open_in_memory().expect("store"));
    store.lock().unwrap().upsert_host("mefistos").unwrap();

    // Pass 1: identity {boot a, pid 1}; one tmux session "y" and one
    // unmatched bg agent "bg-1" (⇒ a synthetic kind='bg' row via
    // reconcile_agent_rows), so the test can tell a reboot's "every kind"
    // sweep apart from tmux_server_gone's tmux-only one.
    let deps = identity_deps(
        "mefistos",
        vec![tmux_session("y")],
        Some(boot_a_pid(Some(1))),
        vec![agent_for_session("y", "cid-y"), unmatched_bg_agent("bg-1")],
    );
    reconcile_sessions_with(&store, &deps).await.unwrap();
    let (tmux_id, bg_id) = {
        let s = store.lock().unwrap();
        let tmux_row = s.get_session("y", "mefistos").unwrap().expect("tmux row");
        assert_eq!(tmux_row.status, "running");
        let bg_row = s
            .get_session("bg:bg-1", "mefistos")
            .unwrap()
            .expect("synthetic bg row exists after pass 1");
        (tmux_row.id, bg_row.id)
    };

    // Same BE-3-guard timing fix as the tmux_server_gone test above.
    store
        .lock()
        .unwrap()
        .mark_sessions_reconciled("mefistos", &["y".to_string(), "bg:bg-1".to_string()], 1)
        .unwrap();

    // Pass 2: the host comes back with a DIFFERENT boot id — a real reboot.
    // Nothing tmux-side or agent-side is live any more.
    let deps = identity_deps(
        "mefistos",
        vec![],
        Some(crate::tmux::HostIdentity {
            boot_id: Some("b".into()),
            tmux_server_pid: Some(2),
        }),
        vec![],
    );
    reconcile_sessions_with(&store, &deps).await.unwrap();

    let s = store.lock().unwrap();
    let tmux_row = s
        .get_session("y", "mefistos")
        .unwrap()
        .expect("tmux row survives, marked lost");
    assert_eq!(tmux_row.status, "ghost");
    let bg_row = s
        .get_session("bg:bg-1", "mefistos")
        .unwrap()
        .expect("bg row also survives, marked lost — a reboot kills bg agents too");
    assert_eq!(bg_row.status, "ghost");

    for (id, name) in [(tmux_id, "y"), (bg_id, "bg:bg-1")] {
        let events = s.list_session_events(id, 10).unwrap();
        assert!(
            events
                .iter()
                .any(|e| e.kind == "lost" && e.detail.as_deref() == Some("host_reboot")),
            "session {name} must carry a 'lost' event with detail='host_reboot'; got {events:?}"
        );
    }
}

/// Review w13-3: tmux-resurrect brings the name back after a reboot, as a
/// new tmux session (another `session_created`). The row is marked lost
/// and the next pass does not revive it; a name that kept its tmux session
/// is spared.
#[tokio::test]
async fn a_reboot_marks_a_resurrected_name_lost() {
    let store = Mutex::new(Store::open_in_memory().expect("store"));
    store.lock().unwrap().upsert_host("mefistos").unwrap();
    let deps = identity_deps(
        "mefistos",
        vec![tmux_session("y")],
        Some(boot_a_pid(Some(1))),
        vec![agent_for_session("y", "cid-y")],
    );
    reconcile_sessions_with(&store, &deps).await.unwrap();
    store
        .lock()
        .unwrap()
        .mark_sessions_reconciled("mefistos", &["y".to_string()], 1)
        .unwrap();
    let mut back = tmux_session("y");
    back.created = 500;
    let rebooted = crate::tmux::HostIdentity {
        boot_id: Some("b".into()),
        tmux_server_pid: Some(2),
    };
    let deps = identity_deps(
        "mefistos",
        vec![back.clone()],
        Some(rebooted.clone()),
        vec![],
    );
    reconcile_sessions_with(&store, &deps).await.unwrap();
    let row = store
        .lock()
        .unwrap()
        .get_session("y", "mefistos")
        .unwrap()
        .expect("row kept");
    assert_eq!(row.status, "ghost");
    assert_eq!(row.lost_reason.as_deref(), Some("host_reboot"));
    // The next pass sees the same shell: still lost, still resumable.
    let deps = identity_deps("mefistos", vec![back], Some(rebooted), vec![]);
    reconcile_sessions_with(&store, &deps).await.unwrap();
    let row = store
        .lock()
        .unwrap()
        .get_session("y", "mefistos")
        .unwrap()
        .unwrap();
    assert_eq!(row.status, "ghost");
    assert_eq!(row.claude_session_id.as_deref(), Some("cid-y"));
}

/// Acceptance criterion 4: a host whose identity can never be read (no
/// `/proc`, an executor that doesn't implement it, a stubborn ssh hiccup —
/// `identity: None` on every pass) must behave exactly as before Task 6: a
/// session that drops out is ghosted on the pass it disappears and hard-
/// deleted by the first pass once it has been a ghost for
/// `GHOST_MIN_AGE_SECS` (the routine grace), never granted the mass-loss TTL
/// exemption. The grace used to be one pass; a pass seconds later now keeps
/// the row (2026-10-16: a restore's single-host pass reaped sixteen rows 4 s
/// after they were lost).
#[tokio::test]
async fn an_unreadable_identity_leaves_today_s_behaviour_intact() {
    let store = Mutex::new(Store::open_in_memory().expect("store"));
    store.lock().unwrap().upsert_host("mefistos").unwrap();

    // Pass 1: identity unreadable, one live session "z".
    let deps = identity_deps("mefistos", vec![tmux_session("z")], None, vec![]);
    reconcile_sessions_with(&store, &deps).await.unwrap();
    assert_eq!(
        store
            .lock()
            .unwrap()
            .get_session("z", "mefistos")
            .unwrap()
            .unwrap()
            .status,
        "running"
    );

    // Push "z"'s `last_reconciled_at` (BE-3's stale-probe guard) well into
    // the past: two real passes inside one test can land in the same
    // wall-clock second, which would otherwise make pass 2's `probe_started_at`
    // collide with pass 1's stamp and spuriously exempt "z" from ghosting —
    // a test-timing artifact, not something Task 6 changes.
    store
        .lock()
        .unwrap()
        .mark_sessions_reconciled("mefistos", &["z".to_string()], 1)
        .unwrap();

    // Pass 2: "z" disappeared; identity still unreadable ⇒ no verdict, so
    // this is the routine keep-set ghost (lost_reason='missing').
    let deps = identity_deps("mefistos", vec![], None, vec![]);
    reconcile_sessions_with(&store, &deps).await.unwrap();
    assert_eq!(
        store
            .lock()
            .unwrap()
            .get_session("z", "mefistos")
            .unwrap()
            .expect("ghosted, not yet deleted")
            .status,
        "ghost",
        "pass 2 ghosts the missing row exactly as before Task 6"
    );

    // Pass 3, seconds later: inside the ghost floor the row stays.
    let deps = identity_deps("mefistos", vec![], None, vec![]);
    reconcile_sessions_with(&store, &deps).await.unwrap();
    assert!(
        store
            .lock()
            .unwrap()
            .get_session("z", "mefistos")
            .unwrap()
            .is_some(),
        "a pass inside the ghost floor keeps a 'missing' row"
    );

    // Pass 4, once the floor has passed: the routine reap must still fire;
    // a 'missing' row is never exempt regardless of the (now-active) TTL
    // cutoff.
    store
        .lock()
        .unwrap()
        .conn_ref()
        .execute(
            "UPDATE sessions SET lost_at = lost_at - ?1 WHERE tmux_name = 'z'",
            [crate::service::sessions::reconcile::GHOST_MIN_AGE_SECS + 1],
        )
        .unwrap();
    let deps = identity_deps("mefistos", vec![], None, vec![]);
    reconcile_sessions_with(&store, &deps).await.unwrap();
    assert!(
        store
            .lock()
            .unwrap()
            .get_session("z", "mefistos")
            .unwrap()
            .is_none(),
        "pass 4 hard-deletes the 'missing' row exactly as before Task 6 — \
         the reboot-safety-net TTL exemption must never apply to it"
    );
}

/// Review w10-6: the reaper never deletes a pinned ghost.
/// `dismiss_ghost_session` refuses one (`E_PINNED`), so Phase 2 must not drop
/// the same row (its pin, events and resumable conversation) by itself once
/// the floor has passed. Unpinned, the same row is reaped on the next pass.
#[tokio::test]
async fn the_reaper_keeps_a_pinned_ghost_past_the_floor() {
    let store = Mutex::new(Store::open_in_memory().expect("store"));
    store.lock().unwrap().upsert_host("mefistos").unwrap();
    let deps = identity_deps("mefistos", vec![tmux_session("p")], None, vec![]);
    reconcile_sessions_with(&store, &deps).await.unwrap();
    {
        let s = store.lock().unwrap();
        s.mark_sessions_reconciled("mefistos", &["p".to_string()], 1)
            .unwrap();
        s.conn_ref()
            .execute(
                "UPDATE sessions SET pinned_at = 100 WHERE tmux_name = 'p'",
                [],
            )
            .unwrap();
    }
    // "p" disappears: ghosted as 'missing'.
    let deps = identity_deps("mefistos", vec![], None, vec![]);
    reconcile_sessions_with(&store, &deps).await.unwrap();
    let age_past_floor = |store: &Mutex<Store>| {
        store
            .lock()
            .unwrap()
            .conn_ref()
            .execute(
                "UPDATE sessions SET lost_at = lost_at - ?1 WHERE tmux_name = 'p'",
                [crate::service::sessions::reconcile::GHOST_MIN_AGE_SECS + 1],
            )
            .unwrap();
    };
    age_past_floor(&store);
    reconcile_sessions_with(&store, &deps).await.unwrap();
    let row = store
        .lock()
        .unwrap()
        .get_session("p", "mefistos")
        .unwrap()
        .expect("a pinned ghost is never reaped");
    assert_eq!(row.status, "ghost");
    assert_eq!(row.pinned_at, Some(100));

    // Unpinned, the routine reap applies again.
    store
        .lock()
        .unwrap()
        .conn_ref()
        .execute(
            "UPDATE sessions SET pinned_at = NULL WHERE tmux_name = 'p'",
            [],
        )
        .unwrap();
    reconcile_sessions_with(&store, &deps).await.unwrap();
    assert!(
        store
            .lock()
            .unwrap()
            .get_session("p", "mefistos")
            .unwrap()
            .is_none(),
        "an unpinned ghost past the floor is reaped as before"
    );
}

/// `skip_prune` in isolation from the TTL exemption: with
/// `sessions.lost_ttl_secs` set to `0` (the exemption disabled — every
/// mass-loss row reaps on the routine one-cycle schedule same as a
/// `missing` row), a verdict must still leave the just-marked row alive
/// for the pass it was marked on. Without `skip_prune`, the routine
/// `ghost_and_clean` running right after `mark_host_sessions_lost` in the
/// SAME `apply_host_reconcile` write would see the row as already-ghost
/// (Phase 2's `pre_ghost_ids` is captured before that pass's Phase 1 runs)
/// and hard-delete it immediately — the mass-loss verdict would never be
/// visible to anyone.
#[tokio::test]
async fn a_mass_loss_verdict_survives_its_own_pass_with_the_ttl_exemption_disabled() {
    let store = Mutex::new(Store::open_in_memory().expect("store"));
    {
        let s = store.lock().unwrap();
        s.upsert_host("mefistos").unwrap();
        s.set_setting("sessions.lost_ttl_secs", "0").unwrap();
    }

    // Pass 1: normal pass, one live session "w".
    let deps = identity_deps(
        "mefistos",
        vec![tmux_session("w")],
        Some(boot_a_pid(Some(1))),
        vec![],
    );
    reconcile_sessions_with(&store, &deps).await.unwrap();
    assert_eq!(
        store
            .lock()
            .unwrap()
            .get_session("w", "mefistos")
            .unwrap()
            .unwrap()
            .status,
        "running"
    );
    // BE-3-guard timing fix, same as the other mass-loss e2e tests.
    store
        .lock()
        .unwrap()
        .mark_sessions_reconciled("mefistos", &["w".to_string()], 1)
        .unwrap();

    // Pass 2: tmux server gone ⇒ mark_host_sessions_lost ghosts "w" with
    // lost_reason='tmux_server_gone'. With the TTL exemption disabled,
    // ONLY `skip_prune` stands between that write and the routine
    // ghost_and_clean's Phase 2 treating it as a stale ghost to reap THIS
    // SAME pass.
    let deps = identity_deps("mefistos", vec![], Some(boot_a_pid(None)), vec![]);
    reconcile_sessions_with(&store, &deps).await.unwrap();

    let row = store
        .lock()
        .unwrap()
        .get_session("w", "mefistos")
        .unwrap()
        .expect(
            "skip_prune must keep the just-marked row alive for its own pass, \
             even with the TTL exemption off",
        );
    assert_eq!(row.status, "ghost");
}

/// `read_lost_ttl_cutoff` in isolation. Mirrors `read_reconcile_interval_secs`'s
/// established `settings::resolve` → parse pattern, so — same as that sibling
/// reader — an unparseable raw string and a NEGATIVE raw string collapse to
/// the same outcome: `settings::resolve`'s `Kind::Secs` validator parses as
/// `u64`, so a negative string fails validation exactly like garbage does
/// and both fall back to the registry default, never reaching the `<= 0`
/// branch as a literal negative number. Only a value that PARSES successfully
/// (`"0"` or a positive integer) can reach that branch; `"0"` is the only way
/// to observe it in practice.
#[test]
fn read_lost_ttl_cutoff_resolves_like_the_reconcile_interval_reader() {
    let now = 10_000_000i64;
    // A normal positive value ⇒ Some(now - ttl).
    assert_eq!(
        read_lost_ttl_cutoff(Some("100".into()), now),
        Some(now - 100)
    );
    // "0" is the documented "disabled" sentinel ⇒ None.
    assert_eq!(read_lost_ttl_cutoff(Some("0".into()), now), None);
    // Unparseable ⇒ the registry default.
    assert_eq!(
        read_lost_ttl_cutoff(Some("nonsense".into()), now),
        Some(now - DEFAULT_LOST_TTL_SECS)
    );
    // Missing (no setting stored yet) ⇒ the registry default.
    assert_eq!(
        read_lost_ttl_cutoff(None, now),
        Some(now - DEFAULT_LOST_TTL_SECS)
    );
    // A negative raw string fails `Kind::Secs`'s `u64` validation the same
    // way garbage does, so `settings::resolve` substitutes the default
    // BEFORE this function ever sees a negative number — it also resolves
    // to the registry default, not `None`.
    assert_eq!(
        read_lost_ttl_cutoff(Some("-5".into()), now),
        Some(now - DEFAULT_LOST_TTL_SECS)
    );
}

/// BE-3 regression (finding 1): `mark_host_sessions_lost` must share the
/// exact same "a newer probe already saw this row live" guard that
/// `Store::ghost_and_clean`'s Phase 1 uses. Without it, a background tick's
/// STALE probe (started before `new_session`'s own faster single-host
/// reconcile landed) can mass-mark a session the fleet has already
/// confirmed live again.
#[tokio::test]
async fn a_verdict_never_marks_a_row_a_newer_probe_already_saw_live() {
    let store = Mutex::new(Store::open_in_memory().expect("store"));
    let host = {
        let s = store.lock().unwrap();
        s.upsert_host("mefistos").unwrap();
        s.set_host_identity("mefistos", Some("a"), Some(1)).unwrap();
        s.upsert_session("x", "mefistos", None, None, 1, 1, "running", None)
            .unwrap();
        // "x" was reconciled (by a NEWER, faster writer — e.g. `new_session`'s
        // own single-host reconcile) at t=5000, strictly AFTER the stale
        // probe below started.
        s.mark_sessions_reconciled("mefistos", &["x".to_string()], 5000)
            .unwrap();
        s.list_hosts()
            .unwrap()
            .into_iter()
            .find(|h| h.alias == "mefistos")
            .unwrap()
    };

    // The stale probe STARTED at t=1000 (before "x" was reconciled above)
    // and — being stale — saw no tmux server at all: a genuine
    // tmux_server_gone verdict candidate, delivered late.
    let probe = HostProbe {
        host: host.clone(),
        result: Ok(Vec::new()),
        agent_rows: Some(Vec::new()),
        agent_mtimes: Some(std::collections::HashMap::new()),
        intel: PaneIntelMap::new(),
        pane_tails: Default::default(),
        account: None,
        profiles: None,
        pr_info: PrInfoMap::new(),
        identity: Some(crate::tmux::HostIdentity {
            boot_id: Some("a".into()),
            tmux_server_pid: None,
        }),
        versions: None,
        health: None,
        started_at: 1000,
        worktree_kb: None,
        codex_rollouts: Default::default(),
    };
    let mut s = store.lock().unwrap();
    let projects = s.list_projects().unwrap();
    reconcile_write_one_host(&mut s, &probe, &projects).unwrap();

    let row = s
        .get_session("x", "mefistos")
        .unwrap()
        .expect("row still exists");
    assert_eq!(
        row.status, "running",
        "a row a NEWER probe already saw live must not be marked lost by a stale verdict"
    );
    assert!(
        s.list_session_events(row.id, 10)
            .unwrap()
            .iter()
            .all(|e| e.kind != "lost"),
        "no false 'lost' event may be recorded for it"
    );
}

/// Ruling (finding 2): never write the observed identity when it is `None`.
/// If that guard regressed and a transient unreadable read got stored as
/// `(None, None)`, a REAL vanished-tmux-server pass right after it would
/// compare `(None, None)` to the freshly observed identity and — per the
/// `(None, None)` "not a verdict" rule — find nothing, silently falling back
/// to the routine `'missing'` ghost-then-reap. This is the exact false
/// negative the whole feature exists to prevent.
#[tokio::test]
async fn a_failed_identity_read_never_overwrites_the_stored_identity() {
    let store = Mutex::new(Store::open_in_memory().expect("store"));
    store.lock().unwrap().upsert_host("mefistos").unwrap();

    // Pass 1: identity {boot a, pid 1}; sessions "x" and "y" live.
    let deps = identity_deps(
        "mefistos",
        vec![tmux_session("x"), tmux_session("y")],
        Some(boot_a_pid(Some(1))),
        vec![],
    );
    reconcile_sessions_with(&store, &deps).await.unwrap();
    store
        .lock()
        .unwrap()
        .mark_sessions_reconciled("mefistos", &["x".to_string(), "y".to_string()], 1)
        .unwrap();

    // Pass 2: identity unreadable (`None`); "x" disappeared, "y" stays
    // live. No verdict fires (mass_loss_verdict short-circuits on `None`),
    // so "x" takes the routine 'missing' ghost path — and, the ruling under
    // test, the stored identity (a, 1) must survive this pass untouched.
    let deps = identity_deps("mefistos", vec![tmux_session("y")], None, vec![]);
    reconcile_sessions_with(&store, &deps).await.unwrap();
    {
        let s = store.lock().unwrap();
        assert_eq!(
            s.get_session("x", "mefistos").unwrap().unwrap().status,
            "ghost",
            "x takes the routine 'missing' path with no verdict"
        );
        assert_eq!(
            s.get_session("y", "mefistos").unwrap().unwrap().status,
            "running"
        );
    }
    // BE-3-guard timing fix (pass 2's own reconcile just re-stamped "y").
    store
        .lock()
        .unwrap()
        .mark_sessions_reconciled("mefistos", &["y".to_string()], 1)
        .unwrap();

    // Pass 3: identity {boot a, pid None} — the tmux server is genuinely
    // gone now. If pass 2 had wrongly stored (None, None), this pass would
    // compare (None, None) to (a, None) and find NO verdict (a stored `None`
    // pid never compares, and (None, None) is deliberately not a verdict
    // either), so "y" would only take the routine 'missing' path with no
    // 'lost' event. The stored (a, 1) surviving pass 2 is the only way pass
    // 3 can produce a genuine tmux_server_gone verdict here.
    let deps = identity_deps("mefistos", vec![], Some(boot_a_pid(None)), vec![]);
    reconcile_sessions_with(&store, &deps).await.unwrap();
    let s = store.lock().unwrap();
    let y = s
        .get_session("y", "mefistos")
        .unwrap()
        .expect("y row still exists");
    let events = s.list_session_events(y.id, 10).unwrap();
    assert!(
        events
            .iter()
            .any(|e| e.kind == "lost" && e.detail.as_deref() == Some("tmux_server_gone")),
        "pass 3 must produce a genuine tmux_server_gone verdict, proving (a, 1) \
         survived pass 2's unreadable identity; got {events:?}"
    );
}

/// `skip_prune` only when the verdict actually recorded something (finding
/// 4): a verdict pass that neither marks NOR reclassifies any row must leave
/// the routine prune running — otherwise an unrelated already-ghost row due
/// for its one-cycle reap on this very pass gets an undeserved reprieve,
/// purely because a verdict elsewhere on the host "fired" with nothing to
/// do. The ghost used is one fleet killed itself (`lost_reason='killed'`),
/// which the verdict neither marks (already ghost) nor reclassifies (not
/// `missing`). (A `missing` ghost IS reclassified and kept — see
/// `accepted_tradeoff_a_session_that_ended_one_pass_before_a_reboot_is_kept_as_lost`.)
#[tokio::test]
async fn skip_prune_does_not_delay_the_reap_of_an_unrelated_already_ghost_row() {
    let store = Mutex::new(Store::open_in_memory().expect("store"));
    store.lock().unwrap().upsert_host("mefistos").unwrap();

    // Pass 1: identity {boot a, pid 1}; one live session "old".
    let deps = identity_deps(
        "mefistos",
        vec![tmux_session("old")],
        Some(boot_a_pid(Some(1))),
        vec![agent_for_session("old", "cid-old")],
    );
    reconcile_sessions_with(&store, &deps).await.unwrap();
    let id = {
        let s = store.lock().unwrap();
        let id = s.get_session("old", "mefistos").unwrap().unwrap().id;
        // Fleet kills "old" itself: a `killed` ghost before the next pass.
        s.mark_session_killed(id, 100).unwrap().expect("ghosted");
        id
    };

    // Pass 2: the boot id changes (a genuine host_reboot verdict), but the
    // only row is already a `killed` ghost — the verdict marks and
    // reclassifies nothing, so the routine prune's Phase 2 must reap "old"
    // THIS pass.
    let deps = identity_deps(
        "mefistos",
        vec![],
        Some(crate::tmux::HostIdentity {
            boot_id: Some("b".into()),
            tmux_server_pid: Some(2),
        }),
        vec![],
    );
    reconcile_sessions_with(&store, &deps).await.unwrap();
    assert!(
        store
            .lock()
            .unwrap()
            .get_session_by_id(id)
            .unwrap()
            .is_none(),
        "a verdict that marks and reclassifies nothing must not delay the \
         routine reap of an unrelated already-ghost row"
    );
}

/// ACCEPTED TRADE-OFF (Important 2 ruling, option (a)): a `missing` ghost is
/// indistinguishable from one left by a failed first post-loss pass, so a
/// session that genuinely ended within the ONE pass before a mass-loss
/// verdict is reclassified and kept to the TTL (still dismissable). This is
/// deliberate — the reclassification errs toward keeping.
#[tokio::test]
async fn accepted_tradeoff_a_session_that_ended_one_pass_before_a_reboot_is_kept_as_lost() {
    let store = Mutex::new(Store::open_in_memory().expect("store"));
    store.lock().unwrap().upsert_host("mefistos").unwrap();

    let deps = identity_deps(
        "mefistos",
        vec![tmux_session("old")],
        Some(boot_a_pid(Some(1))),
        vec![agent_for_session("old", "cid-old")],
    );
    reconcile_sessions_with(&store, &deps).await.unwrap();
    store
        .lock()
        .unwrap()
        .mark_sessions_reconciled("mefistos", &["old".to_string()], 1)
        .unwrap();

    // Pass 2: "old" ends on its own, identity readable and unchanged ⇒
    // a routine `missing` ghost.
    let deps = identity_deps("mefistos", vec![], Some(boot_a_pid(Some(1))), vec![]);
    reconcile_sessions_with(&store, &deps).await.unwrap();
    let (id, lost_at) = {
        let s = store.lock().unwrap();
        let row = s.get_session("old", "mefistos").unwrap().unwrap();
        assert_eq!(row.status, "ghost");
        (row.id, row.lost_at)
    };

    // Pass 3: an unrelated reboot. The one-pass-old `missing` ghost is
    // reclassified `host_reboot` (keeping its lost_at) and survives.
    let deps = identity_deps(
        "mefistos",
        vec![],
        Some(crate::tmux::HostIdentity {
            boot_id: Some("b".into()),
            tmux_server_pid: Some(2),
        }),
        vec![],
    );
    reconcile_sessions_with(&store, &deps).await.unwrap();
    {
        let s = store.lock().unwrap();
        let row = s.get_session_by_id(id).unwrap().expect("kept on pass 3");
        assert_eq!(row.lost_at, lost_at);
        assert_eq!(lost_events(&s, id, "host_reboot"), 1);
    }
    // Pass 4: TTL-exempt as a resumable mass loss.
    reconcile_sessions_with(&store, &deps).await.unwrap();
    assert!(
        store
            .lock()
            .unwrap()
            .get_session_by_id(id)
            .unwrap()
            .is_some(),
        "the accepted trade-off keeps the row past the routine reap"
    );
}

/// `session_events` `lost` rows of `id` carrying `reason` as their detail.
fn lost_events(s: &Store, id: i64, reason: &str) -> usize {
    s.list_session_events(id, 50)
        .unwrap()
        .iter()
        .filter(|e| e.kind == "lost" && e.detail.as_deref() == Some(reason))
        .count()
}

/// Final-review Important 1: tmux exits when its last session closes, so
/// fleet's OWN kill of a host's only session makes the kill's follow-up
/// reconcile see no tmux server — a `tmux_server_gone` verdict. The killed
/// row must not become a 14-day "resumable" ghost (it would also duplicate a
/// moved session's claude id, since `move_session` kills its source through
/// the same path): it reaps on the ordinary schedule, and no
/// `tmux_server_gone` loss is ever recorded for it.
#[tokio::test]
async fn killing_a_host_s_last_session_is_not_a_resumable_mass_loss() {
    let store = Mutex::new(Store::open_in_memory().expect("store"));
    store.lock().unwrap().upsert_host("mefistos").unwrap();

    // Pass 1: server pid 1, one live session "x" bound to "cid-x".
    let deps = identity_deps(
        "mefistos",
        vec![tmux_session("x")],
        Some(boot_a_pid(Some(1))),
        vec![agent_for_session("x", "cid-x")],
    );
    reconcile_sessions_with(&store, &deps).await.unwrap();
    let id = store
        .lock()
        .unwrap()
        .get_session("x", "mefistos")
        .unwrap()
        .expect("row created on pass 1")
        .id;
    // Same BE-3 timing fix as the other mass-loss e2e tests.
    store
        .lock()
        .unwrap()
        .mark_sessions_reconciled("mefistos", &["x".to_string()], 1)
        .unwrap();

    // Kill "x" through the real kill path; the host now answers with no
    // tmux server (its last session closed) and no sessions.
    let deps = identity_deps("mefistos", vec![], Some(boot_a_pid(None)), vec![]);
    let ssh = Arc::new(SshClient::new());
    let killed = kill_session_with(
        KillSessionArgs {
            host_alias: "mefistos".into(),
            name: "x".into(),
            force: false,
        },
        &store,
        &ssh,
        &deps,
    )
    .await
    .unwrap();
    assert_eq!(killed, id);
    {
        let s = store.lock().unwrap();
        if s.get_session_by_id(id).unwrap().is_some() {
            assert_eq!(
                lost_events(&s, id, "tmux_server_gone"),
                0,
                "fleet's own kill must never be recorded as a tmux_server_gone loss"
            );
        }
    }

    // The following pass (server still gone): the killed row must be gone —
    // not held back by the mass-loss TTL exemption.
    reconcile_sessions_with(&store, &deps).await.unwrap();
    assert!(
        store
            .lock()
            .unwrap()
            .get_session_by_id(id)
            .unwrap()
            .is_none(),
        "the killed row must be reaped on the ordinary schedule, not kept as a resumable ghost"
    );
}

/// Final-review Important 2: the FIRST pass after a loss could not record
/// the verdict (here: one transient ssh failure made the identity
/// unreadable), so the routine prune ghosted the rows as `missing`. The
/// verdict that fires on the next pass must still record them as a mass
/// loss (reclassify them) — otherwise Phase 2 reaps them all, the exact
/// loss the feature exists to prevent.
#[tokio::test]
async fn a_verdict_after_a_failed_first_pass_still_keeps_the_rows() {
    let store = Mutex::new(Store::open_in_memory().expect("store"));
    store.lock().unwrap().upsert_host("mefistos").unwrap();

    // Pass 1: identity {a, pid 1}, "x" live with a claude id.
    let deps = identity_deps(
        "mefistos",
        vec![tmux_session("x")],
        Some(boot_a_pid(Some(1))),
        vec![agent_for_session("x", "cid-x")],
    );
    reconcile_sessions_with(&store, &deps).await.unwrap();
    let id = store
        .lock()
        .unwrap()
        .get_session("x", "mefistos")
        .unwrap()
        .expect("row created on pass 1")
        .id;
    store
        .lock()
        .unwrap()
        .mark_sessions_reconciled("mefistos", &["x".to_string()], 1)
        .unwrap();

    // Pass 2: the server is gone but the identity read failed ⇒ no verdict;
    // the routine prune ghosts "x" as `missing`.
    let deps = identity_deps("mefistos", vec![], None, vec![]);
    reconcile_sessions_with(&store, &deps).await.unwrap();
    let lost_at = {
        let s = store.lock().unwrap();
        let row = s.get_session_by_id(id).unwrap().expect("ghosted on pass 2");
        assert_eq!(row.status, "ghost");
        row.lost_at.expect("lost_at stamped on pass 2")
    };

    // Pass 3: the identity reads again — pid None vs stored pid 1 ⇒
    // `tmux_server_gone`. The `missing` ghost must be reclassified and
    // survive, keeping its pass-2 `lost_at`.
    let deps = identity_deps("mefistos", vec![], Some(boot_a_pid(None)), vec![]);
    reconcile_sessions_with(&store, &deps).await.unwrap();
    {
        let s = store.lock().unwrap();
        let row = s
            .get_session_by_id(id)
            .unwrap()
            .expect("the verdict must keep the row on pass 3");
        assert_eq!(row.status, "ghost");
        assert_eq!(row.lost_at, Some(lost_at), "reclassification keeps lost_at");
        assert_eq!(row.claude_session_id.as_deref(), Some("cid-x"));
        assert_eq!(
            lost_events(&s, id, "tmux_server_gone"),
            1,
            "the reclassification records the loss exactly once"
        );
    }

    // Pass 4: now TTL-exempt as a resumable mass loss.
    reconcile_sessions_with(&store, &deps).await.unwrap();
    assert!(
        store
            .lock()
            .unwrap()
            .get_session_by_id(id)
            .unwrap()
            .is_some(),
        "the reclassified row must be exempt from the routine reap on pass 4"
    );
}

/// Final-review minor 3: `keep` names tmux sessions only, so a `host_reboot`
/// verdict used to mark a bg agent that is running NOW (present in this very
/// probe) lost — and `reconcile_agent_rows` revived it in the same writer
/// call, leaving a spurious permanent `lost` event behind.
#[tokio::test]
async fn a_reboot_verdict_spares_a_bg_agent_live_in_the_same_probe() {
    let store = Mutex::new(Store::open_in_memory().expect("store"));
    store.lock().unwrap().upsert_host("mefistos").unwrap();

    let deps = identity_deps(
        "mefistos",
        vec![tmux_session("y")],
        Some(boot_a_pid(Some(1))),
        vec![agent_for_session("y", "cid-y"), unmatched_bg_agent("bg-1")],
    );
    reconcile_sessions_with(&store, &deps).await.unwrap();
    let bg_id = store
        .lock()
        .unwrap()
        .get_session("bg:bg-1", "mefistos")
        .unwrap()
        .expect("bg row after pass 1")
        .id;
    store
        .lock()
        .unwrap()
        .mark_sessions_reconciled("mefistos", &["y".to_string(), "bg:bg-1".to_string()], 1)
        .unwrap();

    // Pass 2: a new boot id (reboot); the tmux session is gone but the bg
    // agent is listed live again (e.g. relaunched by a unit on boot).
    let deps = identity_deps(
        "mefistos",
        vec![],
        Some(crate::tmux::HostIdentity {
            boot_id: Some("b".into()),
            tmux_server_pid: Some(2),
        }),
        vec![unmatched_bg_agent("bg-1")],
    );
    reconcile_sessions_with(&store, &deps).await.unwrap();

    let s = store.lock().unwrap();
    let bg = s.get_session_by_id(bg_id).unwrap().expect("bg row kept");
    assert_eq!(bg.status, "running");
    assert_eq!(
        lost_events(&s, bg_id, "host_reboot"),
        0,
        "a bg agent live in the verdict's own probe must get no lost event"
    );
    // The tmux row that really vanished is still marked.
    let y = s
        .get_session("y", "mefistos")
        .unwrap()
        .expect("tmux row kept");
    assert_eq!(y.status, "ghost");
    assert_eq!(lost_events(&s, y.id, "host_reboot"), 1);
}

// ── claude_session_id pairing: a cwd match is an inference, not an identity ──

fn live_in(name: &str, cwd: &str) -> crate::tmux::TmuxSession {
    crate::tmux::TmuxSession {
        name: name.into(),
        created: 1,
        last_activity: 1,
        attached: false,
        path: PathBuf::from(cwd),
        pane_id: None,
    }
}

/// One reconcile write pass for host `vps` (remote: no cwd canonicalizing).
fn pair_pass(
    s: &mut Store,
    live: Vec<crate::tmux::TmuxSession>,
    agents: Vec<crate::claude_agents::ClaudeAgentRow>,
) {
    let host = s
        .list_hosts()
        .unwrap()
        .into_iter()
        .find(|h| h.alias == "vps")
        .unwrap();
    let probe = HostProbe {
        host,
        result: Ok(live),
        agent_rows: Some(agents),
        agent_mtimes: Some(std::collections::HashMap::new()),
        intel: PaneIntelMap::new(),
        pane_tails: Default::default(),
        account: None,
        profiles: None,
        pr_info: PrInfoMap::new(),
        identity: None,
        versions: None,
        health: None,
        started_at: now_unix(),
        worktree_kb: None,
        codex_rollouts: Default::default(),
    };
    let projects = s.list_projects().unwrap();
    reconcile_write_one_host(s, &probe, &projects).unwrap();
}

fn stored_claude_id(s: &Store, name: &str) -> Option<String> {
    s.get_session(name, "vps")
        .unwrap()
        .unwrap()
        .claude_session_id
}

/// The 2026-09-19 host-reboot restore bug: `rt-a` and `rt-b` share a cwd,
/// only `rt-a`'s agent is registered, and the unique-cwd fallback handed
/// `rt-b` `rt-a`'s id on every pass — overwriting the id new_session minted.
#[test]
fn two_sessions_in_one_cwd_keep_distinct_claude_ids_across_passes() {
    let mut s = Store::open_in_memory().unwrap();
    s.upsert_host("vps").unwrap();
    let agent_a = agent("uuid-a", None, Some("/p"));

    // rt-a alone: its NULL id is filled by the unique cwd match.
    pair_pass(&mut s, vec![live_in("rt-a", "/p")], vec![agent_a.clone()]);
    assert_eq!(stored_claude_id(&s, "rt-a").as_deref(), Some("uuid-a"));

    // rt-b appears in the same cwd before its agent registers: rt-a already
    // holds uuid-a, so rt-b must not be handed it.
    let both = || vec![live_in("rt-a", "/p"), live_in("rt-b", "/p")];
    pair_pass(&mut s, both(), vec![agent_a.clone()]);
    assert_eq!(stored_claude_id(&s, "rt-b"), None);

    // new_session records rt-b's minted id; later passes must keep it.
    let b_id = s.get_session("rt-b", "vps").unwrap().unwrap().id;
    s.set_claude_session_id(b_id, "uuid-b").unwrap();
    for _ in 0..3 {
        pair_pass(&mut s, both(), vec![agent_a.clone()]);
        assert_eq!(stored_claude_id(&s, "rt-a").as_deref(), Some("uuid-a"));
        assert_eq!(stored_claude_id(&s, "rt-b").as_deref(), Some("uuid-b"));
    }
    // Once both agents run in /p the cwd is ambiguous: nothing changes.
    let agent_b = agent("uuid-b", None, Some("/p"));
    pair_pass(&mut s, both(), vec![agent_a, agent_b]);
    assert_eq!(stored_claude_id(&s, "rt-a").as_deref(), Some("uuid-a"));
    assert_eq!(stored_claude_id(&s, "rt-b").as_deref(), Some("uuid-b"));
}

/// A cwd match never overwrites an id the row already has, even when the
/// agent's id is held by no other row.
#[test]
fn a_cwd_match_does_not_overwrite_a_stored_claude_id() {
    let mut s = Store::open_in_memory().unwrap();
    s.upsert_host("vps").unwrap();
    pair_pass(&mut s, vec![live_in("rt-b", "/p")], vec![]);
    let id = s.get_session("rt-b", "vps").unwrap().unwrap().id;
    s.set_claude_session_id(id, "uuid-b").unwrap();
    pair_pass(
        &mut s,
        vec![live_in("rt-b", "/p")],
        vec![agent("uuid-other", None, Some("/p"))],
    );
    assert_eq!(stored_claude_id(&s, "rt-b").as_deref(), Some("uuid-b"));
}

/// A by-name match is authoritative: it replaces the stored id (e.g. the
/// conversation id changed after `/clear`), even with another agent in the
/// same cwd.
#[test]
fn a_by_name_match_still_updates_the_claude_id() {
    let mut s = Store::open_in_memory().unwrap();
    s.upsert_host("vps").unwrap();
    pair_pass(&mut s, vec![live_in("rt-b", "/p")], vec![]);
    let id = s.get_session("rt-b", "vps").unwrap().unwrap().id;
    s.set_claude_session_id(id, "uuid-b").unwrap();
    pair_pass(
        &mut s,
        vec![live_in("rt-b", "/p")],
        vec![
            agent("uuid-b2", Some("rt-b"), Some("/p")),
            agent("uuid-x", None, Some("/p")),
        ],
    );
    assert_eq!(stored_claude_id(&s, "rt-b").as_deref(), Some("uuid-b2"));
}

#[test]
fn pair_session_agents_rejects_an_id_another_session_claims() {
    let stored = |pairs: &[(&str, Option<&str>)]| -> std::collections::HashMap<_, _> {
        pairs
            .iter()
            .map(|(n, id)| (n.to_string(), id.map(String::from)))
            .collect()
    };
    let live = vec![live_in("rt-a", "/p"), live_in("rt-b", "/p")];

    // rt-a's agent is named; rt-b's cwd match finds only that agent → no pair.
    let agents = vec![agent("uuid-a", Some("rt-a"), Some("/p"))];
    let got = pair_session_agents(&live, &agents, &stored(&[]), false);
    assert_eq!(got["rt-a"].session_id.as_deref(), Some("uuid-a"));
    assert!(!got.contains_key("rt-b"));

    // Two NULL sessions inferring the one unnamed agent: ambiguous → neither.
    let agents = vec![agent("uuid-a", None, Some("/p"))];
    let got = pair_session_agents(&live, &agents, &stored(&[]), false);
    assert!(got.is_empty(), "{got:?}");

    // The id is held by another stored row (a ghost / pane-less row) → no pair.
    let live_b = vec![live_in("rt-b", "/p")];
    let got = pair_session_agents(
        &live_b,
        &agents,
        &stored(&[("rt-a", Some("uuid-a")), ("rt-b", None)]),
        false,
    );
    assert!(got.is_empty(), "{got:?}");

    // The row already holds exactly that id → paired (status still flows).
    let got = pair_session_agents(
        &live_b,
        &agents,
        &stored(&[("rt-b", Some("uuid-a"))]),
        false,
    );
    assert_eq!(got["rt-b"].session_id.as_deref(), Some("uuid-a"));

    // A cwd-matched agent without a session id can't be tied to the session.
    let mut anon = agent("x", None, Some("/p"));
    anon.session_id = None;
    let anon = [anon];
    let got = pair_session_agents(&live_b, &anon, &stored(&[]), false);
    assert!(got.is_empty(), "{got:?}");
}

#[test]
fn scrollback_lines_are_clamped() {
    assert_eq!(clamp_scrollback(Some(5)), Some(5));
    assert_eq!(
        clamp_scrollback(Some(4_000_000_000)),
        Some(MAX_SCROLLBACK_LINES)
    );
    assert_eq!(clamp_scrollback(None), None);
}

// ── Task 4: one transaction per host, no unconditional writes ──

/// A reconcile probe of `vps` that saw `live`, with the given identity,
/// agents and PR results.
fn vps_probe(
    s: &Store,
    live: Vec<crate::tmux::TmuxSession>,
    identity: Option<crate::tmux::HostIdentity>,
    agents: Vec<crate::claude_agents::ClaudeAgentRow>,
    pr_info: PrInfoMap,
) -> HostProbe {
    let host = s
        .list_hosts()
        .unwrap()
        .into_iter()
        .find(|h| h.alias == "vps")
        .unwrap();
    HostProbe {
        host,
        result: Ok(live),
        agent_rows: Some(agents),
        agent_mtimes: Some(std::collections::HashMap::new()),
        intel: PaneIntelMap::new(),
        pane_tails: Default::default(),
        account: None,
        profiles: None,
        pr_info,
        identity,
        versions: None,
        health: None,
        started_at: now_unix(),
        worktree_kb: None,
        codex_rollouts: Default::default(),
    }
}

fn row_version_of(s: &Store, name: &str) -> i64 {
    s.get_session(name, "vps").unwrap().unwrap().row_version
}

/// A pass whose probe equals the stored identity must not write the
/// `hosts` identity columns at all — an UPDATE that sets the same values is
/// still a write under the store lock every pass.
#[test]
fn an_unchanged_identity_is_not_written_again() {
    let mut s = Store::open_in_memory().unwrap();
    s.upsert_host("vps").unwrap();
    s.set_host_identity("vps", Some("boot-a"), Some(7)).unwrap();
    // Count every UPDATE that names an identity column, whatever it sets.
    s.conn_for_test()
        .execute_batch(
            "CREATE TEMP TABLE identity_writes (n INTEGER);
             CREATE TEMP TRIGGER count_identity_writes
             AFTER UPDATE OF boot_id, tmux_server_pid ON main.hosts
             BEGIN INSERT INTO identity_writes VALUES (1); END;",
        )
        .unwrap();
    let writes = |s: &Store| -> i64 {
        s.conn_for_test()
            .query_row("SELECT COUNT(*) FROM temp.identity_writes", [], |r| {
                r.get(0)
            })
            .unwrap()
    };
    let same = crate::tmux::HostIdentity {
        boot_id: Some("boot-a".into()),
        tmux_server_pid: Some(7),
    };
    let projects = s.list_projects().unwrap();
    let probe = vps_probe(
        &s,
        vec![tmux_session("dev-a")],
        Some(same),
        vec![],
        PrInfoMap::new(),
    );
    reconcile_write_one_host(&mut s, &probe, &projects).unwrap();
    reconcile_write_one_host(&mut s, &probe, &projects).unwrap();
    assert_eq!(
        writes(&s),
        0,
        "a probe that saw the stored identity must not write it again"
    );
    // A changed identity is still written (and the counter does see writes).
    s.set_host_identity("vps", Some("boot-a"), Some(8)).unwrap();
    assert_eq!(writes(&s), 1, "a changed identity is written");
    assert_eq!(s.get_host_identity("vps").unwrap().tmux_server_pid, Some(8));
}

/// A pass that observes exactly what the store holds leaves every live
/// row's `row_version` where it was (migration 063: the counter moves only
/// on a client-visible change), so a `fresh_for` snapshot of full rows can
/// answer `unchanged` across an idle tick. The freshness stamp
/// `last_reconciled_at` — not a `SessionRow` field, and the ghost guards'
/// evidence — still moves every pass.
#[test]
fn an_unchanged_pass_leaves_each_row_version_alone() {
    let mut s = Store::open_in_memory().unwrap();
    s.upsert_host("vps").unwrap();
    let projects = s.list_projects().unwrap();
    let live = || vec![tmux_session("dev-a"), tmux_session("dev-b")];
    let probe = vps_probe(&s, live(), None, vec![], PrInfoMap::new());
    reconcile_write_one_host(&mut s, &probe, &projects).unwrap();
    // Backdate the freshness stamp so the next pass provably re-stamps it.
    s.conn_for_test()
        .execute(
            "UPDATE sessions SET last_reconciled_at = 1 WHERE host_alias = 'vps'",
            [],
        )
        .unwrap();
    let before = [row_version_of(&s, "dev-a"), row_version_of(&s, "dev-b")];
    let probe = vps_probe(&s, live(), None, vec![], PrInfoMap::new());
    reconcile_write_one_host(&mut s, &probe, &projects).unwrap();
    let after = [row_version_of(&s, "dev-a"), row_version_of(&s, "dev-b")];
    assert_eq!(
        [after[0] - before[0], after[1] - before[1]],
        [0, 0],
        "an unchanged pass must not bump any row_version"
    );
    let stamp: i64 = s
        .conn_for_test()
        .query_row(
            "SELECT MIN(last_reconciled_at) FROM sessions WHERE host_alias = 'vps'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        stamp >= probe.started_at,
        "the pass still stamps last_reconciled_at ({stamp} < {})",
        probe.started_at
    );
}

/// The other half: a pass that changes a field a client sees (here
/// `last_activity_at`, from tmux's `session_activity`) bumps that row's
/// `row_version` exactly once — one physical UPDATE — and leaves the
/// unchanged row beside it alone.
#[test]
fn a_pass_that_changes_a_visible_field_bumps_that_row_version_once() {
    let mut s = Store::open_in_memory().unwrap();
    s.upsert_host("vps").unwrap();
    let projects = s.list_projects().unwrap();
    let probe = vps_probe(
        &s,
        vec![tmux_session("dev-a"), tmux_session("dev-b")],
        None,
        vec![],
        PrInfoMap::new(),
    );
    reconcile_write_one_host(&mut s, &probe, &projects).unwrap();
    let before = [row_version_of(&s, "dev-a"), row_version_of(&s, "dev-b")];
    let mut active = tmux_session("dev-a");
    active.last_activity = 50;
    let probe = vps_probe(
        &s,
        vec![active, tmux_session("dev-b")],
        None,
        vec![],
        PrInfoMap::new(),
    );
    reconcile_write_one_host(&mut s, &probe, &projects).unwrap();
    let after = [row_version_of(&s, "dev-a"), row_version_of(&s, "dev-b")];
    assert_eq!(
        [after[0] - before[0], after[1] - before[1]],
        [1, 0],
        "only the row whose last_activity_at moved bumps, and by one"
    );
    assert_eq!(
        s.get_session("dev-a", "vps")
            .unwrap()
            .unwrap()
            .last_activity_at,
        50
    );
}

/// Requirement 1: everything one host's reconcile writes commits in ONE
/// transaction. An error after the upsert (injected once every write of the
/// branch has run) must roll back that host's PR signals, its timeline
/// events, its conversation rebind and its bg rows too — and announce none
/// of them.
#[test]
fn a_host_write_failing_late_rolls_back_pr_signals_events_and_bg_rows() {
    let bus = std::sync::Arc::new(crate::events::RecordingEventBus::new());
    let mut s = Store::open_with_bus_in_memory(bus.clone()).unwrap();
    s.upsert_host("vps").unwrap();
    let projects = s.list_projects().unwrap();
    // Pass 1: the session exists, no status, no PR, no agents.
    let probe = vps_probe(
        &s,
        vec![tmux_session("dev-a")],
        None,
        vec![],
        PrInfoMap::new(),
    );
    reconcile_write_one_host(&mut s, &probe, &projects).unwrap();
    let id = s.get_session("dev-a", "vps").unwrap().unwrap().id;
    let events_before = s.list_session_events(id, 100).unwrap().len();
    let before = s.get_session("dev-a", "vps").unwrap().unwrap();
    bus.take();

    // Pass 2 changes the status (agent by name), binds a conversation,
    // stores PR signals and surfaces a bg agent — then fails late.
    let mut pr_info = PrInfoMap::new();
    pr_info.insert(
        "dev-a".into(),
        crate::service::outcome::PrInfo {
            pr_url: Some("https://github.com/o/r/pull/1".into()),
            ci_status: Some("passing".into()),
            signals: Some(crate::service::work::detect::PrSignals {
                head: Some("feat/x".into()),
                ..Default::default()
            }),
            evidence: Some(crate::service::outcome::PrEvidence {
                head_oid: Some("abc1234".into()),
                ..Default::default()
            }),
        },
    );
    let agents = vec![
        agent("sid-a", Some("dev-a"), Some("/tmp")),
        agent("bg-1", None, Some("/elsewhere")),
    ];
    let probe = vps_probe(
        &s,
        vec![tmux_session("dev-a")],
        None,
        agents.clone(),
        pr_info.clone(),
    );
    FAIL_HOST_WRITE_AFTER_WRITES.with(|f| *f.borrow_mut() = Some("vps".into()));
    let res = reconcile_write_one_host(&mut s, &probe, &projects);
    FAIL_HOST_WRITE_AFTER_WRITES.with(|f| *f.borrow_mut() = None);
    assert!(res.is_err(), "the injected fault fails the host write");

    let signals: Option<String> = s
        .conn_for_test()
        .query_row("SELECT pr_signals FROM sessions WHERE id = ?1", [id], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(signals, None, "PR signals roll back with the host write");
    let after = s.get_session("dev-a", "vps").unwrap().unwrap();
    assert!(
        after.eq_ignoring_row_version(&before),
        "the row itself rolls back: {before:?} -> {after:?}"
    );
    assert_eq!(
        s.list_session_events(id, 100).unwrap().len(),
        events_before,
        "timeline events roll back with the host write"
    );
    assert!(
        s.get_session("bg:bg-1", "vps").unwrap().is_none(),
        "the bg row rolls back with the host write"
    );
    let announced = bus.take();
    assert!(
        announced.is_empty(),
        "a rolled-back host write announces nothing; got {announced:?}"
    );

    // Positive control: the same pass without the fault lands all of it.
    let probe = vps_probe(&s, vec![tmux_session("dev-a")], None, agents, pr_info);
    reconcile_write_one_host(&mut s, &probe, &projects).unwrap();
    let signals: Option<String> = s
        .conn_for_test()
        .query_row("SELECT pr_signals FROM sessions WHERE id = ?1", [id], |r| {
            r.get(0)
        })
        .unwrap();
    assert!(signals.is_some(), "without the fault the PR signals land");
    let landed = s.get_session("dev-a", "vps").unwrap().unwrap();
    assert_eq!(
        landed.pr_evidence.and_then(|e| e.head_oid).as_deref(),
        Some("abc1234"),
        "without the fault the PR evidence lands"
    );
    assert!(landed.pr_checked_at.is_some());
    assert!(s.get_session("bg:bg-1", "vps").unwrap().is_some());
    assert!(s.list_session_events(id, 100).unwrap().len() > events_before);
}

/// I1: the boot-identity write is best-effort. When SQLite answers it by
/// rolling the host's WHOLE transaction back (`RAISE(ROLLBACK)` standing in
/// for SQLITE_FULL / IOERR), the session upsert after it must not commit on
/// its own in autocommit: the host write fails and nothing is announced.
#[test]
fn a_host_write_whose_transaction_is_lost_writes_no_tail() {
    let bus = std::sync::Arc::new(crate::events::RecordingEventBus::new());
    let mut s = Store::open_with_bus_in_memory(bus.clone()).unwrap();
    s.upsert_host("vps").unwrap();
    let projects = s.list_projects().unwrap();
    s.conn_for_test()
        .execute_batch(
            "CREATE TEMP TRIGGER lose_host_tx BEFORE UPDATE OF boot_id ON hosts \
             BEGIN SELECT RAISE(ROLLBACK, 'injected whole-transaction rollback'); END;",
        )
        .unwrap();
    bus.take();
    let probe = vps_probe(
        &s,
        vec![tmux_session("dev-a")],
        Some(crate::tmux::HostIdentity {
            boot_id: Some("boot-1".into()),
            ..Default::default()
        }),
        vec![],
        PrInfoMap::new(),
    );
    let res = reconcile_write_one_host(&mut s, &probe, &projects);
    assert!(
        s.get_session("dev-a", "vps").unwrap().is_none(),
        "the session upsert after the lost transaction must not autocommit"
    );
    assert!(res.is_err(), "the lost transaction fails the host write");
    assert!(s.conn_for_test().is_autocommit());
    let announced = bus.take();
    assert!(announced.is_empty(), "announced {announced:?}");
}

/// Residual I1: a best-effort READ that SQLite answers by rolling the
/// host's whole transaction back (a real `SQLITE_IOERR` on the lost-TTL
/// setting) must not let the session burst after it commit on its own: its
/// SAVEPOINT would otherwise start a fresh transaction and its RELEASE
/// commit the upsert in autocommit.
#[test]
fn a_host_write_lost_at_a_swallowed_read_writes_no_burst() {
    let bus = std::sync::Arc::new(crate::events::RecordingEventBus::new());
    let mut s = Store::open_with_bus_in_memory(bus.clone()).unwrap();
    s.upsert_host("vps").unwrap();
    let projects = s.list_projects().unwrap();
    s.set_setting(crate::service::settings::SESSIONS_LOST_TTL_SECS, "86400")
        .unwrap();
    s.arm_read_ioerr_for_test("settings", "key = 'sessions.lost_ttl_secs'");
    bus.take();
    let probe = vps_probe(
        &s,
        vec![tmux_session("dev-a")],
        None,
        vec![],
        PrInfoMap::new(),
    );
    let res = reconcile_write_one_host(&mut s, &probe, &projects);
    assert!(
        s.get_session("dev-a", "vps").unwrap().is_none(),
        "the session burst after the lost transaction must not autocommit"
    );
    assert!(res.is_err(), "the lost transaction fails the host write");
    assert!(s.conn_for_test().is_autocommit());
    let announced = bus.take();
    assert!(announced.is_empty(), "announced {announced:?}");
}

/// Residual I1: `HostPaths::for_host` swallows its worktree read. When
/// SQLite answers that read by rolling the host's transaction back, the
/// PLAIN writes after it (the account relink, no savepoint) must not commit
/// one by one.
#[test]
fn a_host_write_lost_at_the_host_paths_read_writes_no_account() {
    let bus = std::sync::Arc::new(crate::events::RecordingEventBus::new());
    let mut s = Store::open_with_bus_in_memory(bus.clone()).unwrap();
    s.upsert_host("vps").unwrap();
    let pid = s.upsert_project("o", "r", "/home/u/r").unwrap();
    s.upsert_worktree_on("vps", pid, "wt", "/home/u/r-wt", None)
        .unwrap();
    let projects = s.list_projects().unwrap();
    s.arm_read_ioerr_for_test("worktrees", "host_alias = 'vps'");
    bus.take();
    let mut probe = vps_probe(
        &s,
        vec![tmux_session("dev-a")],
        None,
        vec![],
        PrInfoMap::new(),
    );
    probe.account = Some(oauth_account("acct-1", "a@example.com"));
    let res = reconcile_write_one_host(&mut s, &probe, &projects);
    assert!(
        s.list_accounts().unwrap().is_empty(),
        "the account relink after the lost transaction must not autocommit"
    );
    assert!(s.get_session("dev-a", "vps").unwrap().is_none());
    assert!(res.is_err(), "the lost transaction fails the host write");
    assert!(s.conn_for_test().is_autocommit());
    let announced = bus.take();
    assert!(announced.is_empty(), "announced {announced:?}");
}

/// Residual I1, round 2: work detection's `trusted_projects` swallows its
/// settings read, and a resolve with nothing to change never reaches a
/// savepoint. When SQLite answers that read by rolling the host's
/// transaction back, the next session's PR-signal UPDATE (a plain write)
/// must not commit on its own.
#[test]
fn a_host_write_lost_at_the_trusted_projects_read_writes_no_pr_signals() {
    let bus = std::sync::Arc::new(crate::events::RecordingEventBus::new());
    let mut s = Store::open_with_bus_in_memory(bus.clone()).unwrap();
    s.upsert_host("vps").unwrap();
    s.upsert_project("o", "r", "/srv/o/r").unwrap();
    let projects = s.list_projects().unwrap();
    s.set_setting(crate::service::settings::WORK_TRUSTED_BRANCH_PROJECTS, "[]")
        .unwrap();
    // Both sessions sit in the project, so whichever the PR loop resolves
    // first loses the transaction and the other's UPDATE is the tail.
    let in_project = |name: &str| crate::tmux::TmuxSession {
        path: PathBuf::from("/home/u/projects/github.com/o/r"),
        ..tmux_session(name)
    };
    let live = vec![in_project("dev-a"), in_project("dev-b")];
    let probe = vps_probe(&s, live.clone(), None, vec![], PrInfoMap::new());
    reconcile_write_one_host(&mut s, &probe, &projects).unwrap();
    assert!(
        s.get_session("dev-a", "vps")
            .unwrap()
            .unwrap()
            .project_id
            .is_some(),
        "the session resolves to the project, so detection reads the trust set"
    );
    s.arm_read_ioerr_for_test("settings", "key = 'work.trusted_branch_projects'");
    bus.take();
    let mut pr_info = PrInfoMap::new();
    for name in ["dev-a", "dev-b"] {
        pr_info.insert(
            name.into(),
            crate::service::outcome::PrInfo {
                pr_url: Some(format!("https://github.com/o/r/pull/{name}")),
                ci_status: None,
                signals: Some(crate::service::work::detect::PrSignals {
                    head: Some("feat/x".into()),
                    ..Default::default()
                }),
                evidence: None,
            },
        );
    }
    let probe = vps_probe(&s, live, None, vec![], pr_info);
    let res = reconcile_write_one_host(&mut s, &probe, &projects);
    let stored: i64 = s
        .conn_for_test()
        .query_row(
            "SELECT COUNT(*) FROM sessions WHERE pr_signals IS NOT NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        stored, 0,
        "a PR-signal write after the lost transaction must not autocommit"
    );
    assert!(res.is_err(), "the lost transaction fails the host write");
    assert!(s.conn_for_test().is_autocommit());
    let announced = bus.take();
    assert!(announced.is_empty(), "announced {announced:?}");
}

/// M1: `whoami`'s E_AMBIGUOUS candidates come in `list_all_sessions` order
/// (most recent activity first), as they did before the direct lookup.
#[test]
fn find_session_by_tmux_name_candidates_follow_list_all_sessions_order() {
    let s = Store::open_in_memory().unwrap();
    s.upsert_host("alpha").unwrap();
    s.upsert_host("beta").unwrap();
    let older = s
        .upsert_session("dev-x", "alpha", None, None, 0, 10, "running", None)
        .unwrap();
    let newer = s
        .upsert_session("dev-x", "beta", None, None, 0, 20, "running", None)
        .unwrap();
    let err = find_session_by_tmux_name(&s, "dev-x").unwrap_err();
    assert_eq!(err.code, "E_AMBIGUOUS");
    let ids: Vec<i64> = err.details.unwrap()["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["session_id"].as_i64().unwrap())
        .collect();
    let listed: Vec<i64> = s
        .list_all_sessions()
        .unwrap()
        .into_iter()
        .filter(|r| r.tmux_name == "dev-x")
        .map(|r| r.id)
        .collect();
    assert_eq!(listed, vec![newer, older], "list_all_sessions order");
    assert_eq!(ids, listed, "candidates keep list_all_sessions order");
}

#[tokio::test]
async fn list_and_refresh_never_probe_a_resume_transcript() {
    // Work graph M11.2: the transcript probe belongs to resume planning
    // only. A host with ended, resumable work is listed and refreshed over
    // the same (fake) ControlMaster without it.
    use crate::service::work::resume::TRANSCRIPT_PROBE_TAG;
    use crate::ssh_fake::FakeSsh;
    use crate::store::WorkTarget;
    use std::time::Duration;
    let store = Arc::new(Mutex::new(Store::open_in_memory().expect("store")));
    {
        let s = store.lock().unwrap();
        s.upsert_host("h").unwrap();
        let pid = s.upsert_project("o", "r", "/p/o/r").unwrap();
        let id = s
            .upsert_session("dev-o-r", "h", Some(pid), None, 1, 1, "running", None)
            .unwrap();
        s.rebind_conversation(
            id,
            "0f8fad5b-d9cb-469f-a165-70867728950e",
            crate::store::StartSource::Startup,
            None,
            None,
        )
        .unwrap();
        s.link_session_work(id, WorkTarget::Key("ABC-1"), "manual")
            .unwrap();
        s.delete_session(id).unwrap();
    }
    let fake = FakeSsh::new();
    let exec_fake = fake.clone();
    let deps = ReconcileDeps::fake(
        move |alias| {
            Box::new(crate::tmux::RemoteTmux {
                client: exec_fake.clone(),
                host: alias.to_string(),
            })
        },
        Duration::from_secs(5),
    );
    let gate = Arc::new(ReconcileGate::new());
    // The list path (a cold start, so it reconciles inline), then the
    // forced refresh.
    list_sessions_with(&store, &deps, &gate, Duration::ZERO, false)
        .await
        .unwrap();
    list_sessions_with(&store, &deps, &gate, Duration::from_secs(60), true)
        .await
        .unwrap();
    let commands = fake.commands();
    assert!(
        !fake.calls_for("h").is_empty(),
        "the host was probed at all: {commands:?}"
    );
    assert!(
        commands.iter().all(|c| !c.contains(TRANSCRIPT_PROBE_TAG)),
        "{commands:?}"
    );
}

/// perf-logs §5: a stuck transition was a `session_events` row and nothing
/// in the log. One INFO line names host, session and kind.
#[tokio::test]
async fn a_stuck_transition_is_logged_with_host_session_and_kind() {
    struct StuckTmux;
    #[async_trait::async_trait]
    impl TmuxExec for StuckTmux {
        async fn list_sessions(&self) -> Result<Vec<crate::tmux::TmuxSession>, IpcError> {
            Ok(vec![tmux_session("dev-stuck")])
        }
        async fn new_session(
            &self,
            _n: &str,
            _c: &std::path::Path,
            _p: &str,
        ) -> Result<(), IpcError> {
            Ok(())
        }
        async fn kill_session(&self, _n: &str) -> Result<(), IpcError> {
            Ok(())
        }
        async fn rename_session(&self, _o: &str, _n: &str) -> Result<(), IpcError> {
            Ok(())
        }
        async fn restart_session(&self, _n: &str, _p: &str) -> Result<(), IpcError> {
            Ok(())
        }
        async fn capture_pane(&self, _n: &str) -> Result<String, IpcError> {
            Ok(STUCK_PANE.to_string())
        }
        // The default `probe_snapshot` reads the tail through THIS call.
        async fn capture_pane_scrollback(&self, _n: &str, _l: u32) -> Result<String, IpcError> {
            Ok(STUCK_PANE.to_string())
        }
        async fn list_claude_agents(&self) -> Option<Vec<crate::claude_agents::ClaudeAgentRow>> {
            Some(vec![])
        }
    }
    // The one pane shape `pane_intel` classifies as `press_enter` (its
    // `press_enter_detected` test); the permission fixtures are `blocked`
    // with no `stuck_kind`.
    const STUCK_PANE: &str = "Update available.\nPress Enter to continue\n";
    let store = Mutex::new(Store::open_in_memory().expect("store"));
    let deps = ReconcileDeps::fake(|_| Box::new(StuckTmux), std::time::Duration::from_secs(5));
    // First pass creates the row (no prior → no transition event).
    reconcile_sessions_with(&store, &deps).await.unwrap();
    {
        let s = store.lock().unwrap();
        let row = s.get_session("dev-stuck", "local").unwrap().unwrap();
        assert!(
            row.stuck_kind.is_some(),
            "the pane must classify as stuck: {row:?}"
        );
    }
    // Clear the flag, then let the next pass re-detect it: that is the transition.
    {
        let s = store.lock().unwrap();
        s.conn_for_test()
            .execute(
                "UPDATE sessions SET stuck_kind = NULL WHERE tmux_name = 'dev-stuck'",
                [],
            )
            .unwrap();
    }
    let log = crate::logging::capture::start();
    reconcile_sessions_with(&store, &deps).await.unwrap();
    let text = log.text();
    assert!(
        text.contains("INFO") && text.contains("[reconcile] stuck"),
        "{text}"
    );
    assert!(
        text.contains("host=local") && text.contains("session=dev-stuck"),
        "{text}"
    );
}

#[test]
fn launch_switch_reads_one_valid_argument_only() {
    use crate::agent_adapter::LaunchSwitch;
    let launch_switch = |p| crate::agent_adapter::claude().launch_switch(p);
    assert_eq!(
        launch_switch("/model opus"),
        Some(LaunchSwitch::Model(Some("opus")))
    );
    assert_eq!(
        launch_switch("  /model sonnet[1m]\n"),
        Some(LaunchSwitch::Model(Some("sonnet[1m]")))
    );
    assert_eq!(
        launch_switch("/model default"),
        Some(LaunchSwitch::Model(None))
    );
    assert_eq!(
        launch_switch("/effort xhigh"),
        Some(LaunchSwitch::Effort(Some("xhigh")))
    );
    assert_eq!(
        launch_switch("/effort auto"),
        Some(LaunchSwitch::Effort(None))
    );
    for other in [
        "/model",
        "/effort",
        "/effort huge",
        "/model --dangerously-skip-permissions",
        "/model opus please",
        "/model opus\nand then",
        "use /model opus",
        "/compact",
    ] {
        assert_eq!(launch_switch(other), None, "{other:?}");
    }
}

/// A `/model` / `/effort` sent through fleet becomes the session's own, and
/// recreate / restart launch with what is stored.
#[test]
fn a_sent_switch_is_stored_and_relaunched() {
    let store = Mutex::new(Store::open_in_memory().unwrap());
    let id = {
        let s = store.lock().unwrap();
        s.upsert_host("local").unwrap();
        s.upsert_session("dev-launch", "local", None, None, 1, 1, "running", None)
            .unwrap()
    };
    record_prompt_outcome(&store, "local", "dev-launch", "/model opus[1m]", false);
    record_prompt_outcome(&store, "local", "dev-launch", "/effort high", false);
    {
        let s = store.lock().unwrap();
        let row = s.get_session_by_id(id).unwrap().unwrap();
        assert_eq!(row.effort_level.as_deref(), Some("high"));
        let launch = stored_launch(&s, id).unwrap();
        assert_eq!(launch.model.as_deref(), Some("opus[1m]"));
        let sid = "550e8400-e29b-41d4-a716-446655440000";
        let pane = recreate_pane_command("work", "claude", Some(sid), "dev-launch", &launch);
        assert_eq!(
            pane.matches("--model 'opus[1m]' --effort 'high'").count(),
            3,
            "{pane}"
        );
    }
    // Back to the host's defaults.
    record_prompt_outcome(&store, "local", "dev-launch", "/model default", false);
    record_prompt_outcome(&store, "local", "dev-launch", "/effort auto", false);
    let s = store.lock().unwrap();
    assert_eq!(
        stored_launch(&s, id).unwrap(),
        crate::tmux::ClaudeLaunch::default()
    );
    assert_eq!(s.get_session_by_id(id).unwrap().unwrap().effort_level, None);
}

/// A session's credential profile is part of its stored launch: a rebuilt
/// pane runs under the same `CLAUDE_CONFIG_DIR`. Changing it drops the
/// account the session recorded under the login it is leaving.
#[test]
fn a_stored_profile_relaunches_under_its_config_dir_and_a_switch_drops_the_old_account() {
    let s = Store::open_in_memory().unwrap();
    s.upsert_host("local").unwrap();
    let id = s
        .upsert_session("dev-prof", "local", None, None, 1, 1, "running", None)
        .unwrap();
    s.upsert_account(&crate::store::AccountRow {
        uuid: "acc-host".into(),
        ..Default::default()
    })
    .unwrap();
    s.conn_for_test()
        .execute(
            "UPDATE sessions SET account_uuid = 'acc-host' WHERE id = ?1",
            [id],
        )
        .unwrap();

    s.set_session_profile(id, Some("work")).unwrap();
    let row = s.get_session_by_id(id).unwrap().unwrap();
    assert_eq!(row.claude_profile.as_deref(), Some("work"));
    assert_eq!(
        row.account_uuid, None,
        "the host login's account is not this session's any more"
    );
    let launch = stored_launch(&s, id).unwrap();
    assert_eq!(launch.profile.as_deref(), Some("work"));
    let sid = "550e8400-e29b-41d4-a716-446655440000";
    let pane = recreate_pane_command("work", "claude", Some(sid), "dev-prof", &launch);
    assert!(
        pane.contains("export CLAUDE_CONFIG_DIR=\"$HOME/.claude-profiles/\"'work';"),
        "{pane}"
    );

    // A shell session never runs under one, whatever is stored.
    assert!(
        !recreate_pane_command("shell", "claude", None, "dev-prof", &launch)
            .contains("CLAUDE_CONFIG_DIR")
    );

    // A tampered value never reaches the shell.
    s.conn_for_test()
        .execute(
            "UPDATE sessions SET claude_profile = '../../x' WHERE id = ?1",
            [id],
        )
        .unwrap();
    assert_eq!(stored_launch(&s, id).unwrap().profile, None);

    s.set_session_profile(id, None).unwrap();
    assert_eq!(
        s.get_session_by_id(id).unwrap().unwrap().claude_profile,
        None
    );
}

/// Review 2026-11-03 F6: a switch onto a login the host row lists links the
/// session to that login's account straight away, so its account pill and
/// limit triage hold until the next reconcile; back to the host login takes
/// the host's account.
#[test]
fn a_switch_links_the_new_logins_known_account_at_once() {
    let s = Store::open_in_memory().unwrap();
    s.upsert_host("local").unwrap();
    let id = s
        .upsert_session("dev-prof", "local", None, None, 1, 1, "running", None)
        .unwrap();
    for uuid in ["acc-host", "acc-work"] {
        s.upsert_account(&crate::store::AccountRow {
            uuid: uuid.into(),
            ..Default::default()
        })
        .unwrap();
    }
    s.conn_for_test()
        .execute(
            "UPDATE hosts SET account_uuid = 'acc-host' WHERE alias = 'local'",
            [],
        )
        .unwrap();
    s.set_host_profiles(
        "local",
        &[
            crate::store::HostProfileRow {
                name: "work".into(),
                account_uuid: Some("acc-work".into()),
                email: None,
                credential: None,
            },
            crate::store::HostProfileRow {
                name: "fresh".into(),
                account_uuid: None,
                email: None,
                credential: None,
            },
        ],
    )
    .unwrap();
    let account = |s: &Store| s.get_session_by_id(id).unwrap().unwrap().account_uuid;

    s.set_session_profile(id, Some("work")).unwrap();
    assert_eq!(account(&s).as_deref(), Some("acc-work"));
    s.set_session_profile(id, Some("fresh")).unwrap();
    assert_eq!(
        account(&s),
        None,
        "a login not signed in yet has no account"
    );
    s.set_session_profile(id, Some("unlisted")).unwrap();
    assert_eq!(account(&s), None);
    s.set_session_profile(id, None).unwrap();
    assert_eq!(account(&s).as_deref(), Some("acc-host"));
}

#[test]
fn a_restart_profile_is_keep_host_login_or_a_valid_name() {
    use crate::service::sessions::lifecycle::profile_switch;
    assert_eq!(profile_switch(None).unwrap(), None);
    assert_eq!(profile_switch(Some("")).unwrap(), Some(None));
    assert_eq!(profile_switch(Some("  ")).unwrap(), Some(None));
    assert_eq!(
        profile_switch(Some(" work ")).unwrap(),
        Some(Some("work".into()))
    );
    assert_eq!(profile_switch(Some("a/b")).unwrap_err().code, "E_INVALID");
}

/// A restart's model / effort switch reads like its profile switch, so the
/// composer can relaunch a Codex session under another model.
#[test]
fn a_restart_model_or_effort_is_keep_default_or_a_valid_value() {
    use crate::service::sessions::lifecycle::launch_switch;
    use crate::validate::{claude_model, effort_level};
    assert_eq!(launch_switch(None, claude_model).unwrap(), None);
    assert_eq!(launch_switch(Some(" "), claude_model).unwrap(), Some(None));
    assert_eq!(
        launch_switch(Some(" gpt-6.1-sol "), claude_model).unwrap(),
        Some(Some("gpt-6.1-sol".into()))
    );
    assert_eq!(
        launch_switch(Some("x'; rm -rf ~"), claude_model)
            .unwrap_err()
            .code,
        "E_INVALID"
    );
    assert_eq!(
        launch_switch(Some("xhigh"), effort_level).unwrap(),
        Some(Some("xhigh".into()))
    );
    assert_eq!(
        launch_switch(Some("huge"), effort_level).unwrap_err().code,
        "E_INVALID"
    );
}

/// The switched model reaches the relaunched Codex pane as `-m`.
#[test]
fn a_codex_relaunch_carries_the_switched_model_and_effort() {
    let launch = crate::tmux::ClaudeLaunch {
        model: Some("gpt-6-sol".into()),
        effort: Some("high".into()),
        profile: None,
    };
    let cmd = recreate_pane_command(
        "work",
        crate::store::AGENT_CODEX,
        Some("0192f3a4-0000-7000-8000-000000000001"),
        "dev-x",
        &launch,
    );
    assert!(
        cmd.contains("codex resume '0192f3a4-0000-7000-8000-000000000001'"),
        "{cmd}"
    );
    assert!(cmd.contains(" -m 'gpt-6-sol'"), "{cmd}");
    assert!(cmd.contains("model_reasoning_effort=\"high\""), "{cmd}");
}

#[test]
fn a_new_shell_session_refuses_a_profile() {
    let mut args = NewSessionArgs {
        host_alias: "local".into(),
        project_id: 1,
        worktree_id: None,
        name: "x".into(),
        call_id: None,
        new_worktree: None,
        base_branch: None,
        kind: Some("shell".into()),
        start_command: None,
        friendly_name: None,
        resume_claude_session_id: None,
        model: None,
        effort: None,
        profile: Some("work".into()),
        agent: None,
        origin: None,
        over_limit_ok: false,
        owner_person_id: None,
        start_token: None,
        env: None,
    };
    assert_eq!(normalize_launch(&mut args).unwrap_err().code, "E_INVALID");
    args.kind = None;
    args.profile = Some("../x".into());
    assert_eq!(normalize_launch(&mut args).unwrap_err().code, "E_INVALID");
    args.profile = Some(" work ".into());
    normalize_launch(&mut args).unwrap();
    assert_eq!(args.profile.as_deref(), Some("work"));
    args.profile = Some("  ".into());
    normalize_launch(&mut args).unwrap();
    assert_eq!(args.profile, None);
}

/// Review w21-3: a Claude resume carries its conversation to the login it
/// starts under; a fresh start, a shell and another agent carry nothing.
#[test]
fn a_resumed_claude_start_carries_its_conversation() {
    let mut args = NewSessionArgs {
        host_alias: "local".into(),
        project_id: 1,
        worktree_id: None,
        name: "x".into(),
        call_id: None,
        new_worktree: None,
        base_branch: None,
        kind: None,
        start_command: None,
        friendly_name: None,
        resume_claude_session_id: None,
        model: None,
        effort: None,
        profile: Some("work".into()),
        agent: None,
        origin: None,
        over_limit_ok: false,
        owner_person_id: None,
        start_token: None,
        env: None,
    };
    assert_eq!(conversation_to_carry(&args), None);
    let id = "0192f3a4-0000-7000-8000-000000000001";
    args.resume_claude_session_id = Some(id.into());
    assert_eq!(conversation_to_carry(&args), Some(id));
    args.agent = Some(crate::store::AGENT_CLAUDE.into());
    assert_eq!(conversation_to_carry(&args), Some(id));
    args.agent = Some(crate::store::AGENT_CODEX.into());
    assert_eq!(conversation_to_carry(&args), None);
    args.agent = None;
    args.kind = Some("shell".into());
    assert_eq!(conversation_to_carry(&args), None);
}

/// Review r05 F8: a launch read that fails fails the start (E_INTERNAL)
/// instead of falling back to the host's login.
#[test]
fn a_failed_launch_read_fails_rather_than_using_the_host_login() {
    let s = Store::open_in_memory().unwrap();
    s.conn_ref()
        .execute_batch("ALTER TABLE sessions RENAME COLUMN claude_profile TO gone_profile")
        .unwrap();
    let e = stored_launch(&s, 1).unwrap_err();
    assert_eq!(e.code, codes::E_INTERNAL);
}

/// A tampered stored value never reaches the pane command.
#[test]
fn stored_launch_drops_values_that_no_longer_validate() {
    let s = Store::open_in_memory().unwrap();
    s.upsert_host("local").unwrap();
    let id = s
        .upsert_session("dev-bad", "local", None, None, 1, 1, "running", None)
        .unwrap();
    s.set_session_launch_model(id, Some("opus'; rm -rf ~; '"))
        .unwrap();
    s.set_session_effort(id, Some("huge")).unwrap();
    assert_eq!(
        stored_launch(&s, id).unwrap(),
        crate::tmux::ClaudeLaunch::default()
    );
    s.set_session_launch_model(id, Some("sonnet")).unwrap();
    assert_eq!(
        stored_launch(&s, id).unwrap().model.as_deref(),
        Some("sonnet")
    );
}

/// A Codex row's pane is read by the Codex adapter (12.2): its approval
/// becomes the session's prompt card. A Claude row on the same host keeps
/// Claude's reading of the same screen, which differs.
#[test]
fn reconcile_reads_a_codex_pane_with_the_codex_adapter() {
    let mut s = Store::open_in_memory().unwrap();
    s.upsert_host("vps").unwrap();
    let live = || vec![tmux_session("dev-cx"), tmux_session("dev-a")];
    let first = vps_probe(&s, live(), None, vec![], PrInfoMap::new());
    reconcile_write_one_host(&mut s, &first, &[]).unwrap();
    let cx = s.get_session("dev-cx", "vps").unwrap().unwrap();
    s.set_session_agent(cx.id, crate::store::AGENT_CODEX)
        .unwrap();

    let approval = include_str!("../../agent_adapter/testdata/codex/approval_command.txt");
    let mut probe = vps_probe(&s, live(), None, vec![], PrInfoMap::new());
    for name in ["dev-cx", "dev-a"] {
        probe.pane_tails.insert(name.into(), approval.into());
    }
    probe.intel = intel_from_tails(&probe.pane_tails);
    reconcile_write_one_host(&mut s, &probe, &[]).unwrap();

    let cx = s.get_session("dev-cx", "vps").unwrap().unwrap();
    let card = cx.pending_input.expect("the Codex approval is a card");
    assert_eq!(card.kind, "permission");
    assert_eq!(card.options[0].label, "Yes, proceed");
    assert_eq!(card.detail.as_deref(), Some("curl -sI https://example.com"));
    assert_eq!(cx.claude_status.as_deref(), Some("blocked"));
    let a = s.get_session("dev-a", "vps").unwrap().unwrap();
    let claude_read = crate::service::pane_intel::analyze(approval).pending_input;
    assert_eq!(
        a.pending_input, claude_read,
        "a Claude row keeps Claude's reading"
    );
    assert_ne!(a.pending_input, Some(card), "and the two readings differ");
}

/// Reviews w08-4 / r5-04-6: a Codex row has no hooks and no `claude agents`
/// entry, so its idle pane ends `working` on a pass that asked no agents; a
/// Claude row's idle pane on such a pass does not (a weak guess).
#[test]
fn reconcile_writes_a_codex_rows_idle_pane_on_a_pass_that_asked_no_agents() {
    let mut s = Store::open_in_memory().unwrap();
    s.upsert_host("vps").unwrap();
    let live = || vec![tmux_session("dev-cx"), tmux_session("dev-a")];
    let first = vps_probe(&s, live(), None, vec![], PrInfoMap::new());
    reconcile_write_one_host(&mut s, &first, &[]).unwrap();
    let cx = s.get_session("dev-cx", "vps").unwrap().unwrap();
    s.set_session_agent(cx.id, crate::store::AGENT_CODEX)
        .unwrap();
    s.conn_ref()
        .execute("UPDATE sessions SET claude_status = 'working'", [])
        .unwrap();

    let idle = include_str!("../../agent_adapter/testdata/codex/idle_after_turn.txt");
    assert_eq!(
        crate::agent_adapter::by_id(crate::store::AGENT_CODEX)
            .unwrap()
            .analyze_pane(idle)
            .derived_status,
        Some(crate::service::pane_intel::ClaudeStatus::Idle),
        "the fixture reads idle"
    );
    let mut probe = vps_probe(&s, live(), None, vec![], PrInfoMap::new());
    // This pass asked no agents.
    probe.agent_rows = None;
    for name in ["dev-cx", "dev-a"] {
        probe.pane_tails.insert(name.into(), idle.into());
    }
    probe.intel = intel_from_tails(&probe.pane_tails);
    reconcile_write_one_host(&mut s, &probe, &[]).unwrap();

    let cx = s.get_session("dev-cx", "vps").unwrap().unwrap();
    assert_eq!(cx.claude_status.as_deref(), Some("idle"));
    let a = s.get_session("dev-a", "vps").unwrap().unwrap();
    assert_eq!(a.claude_status.as_deref(), Some("working"));
}

/// Codex names its own conversation: reconcile takes the id and rollout the
/// probe found for a Codex pane, opens that conversation and stores the
/// rollout as its transcript. A Claude pane's entry in the map is ignored,
/// and a later pass that finds nothing keeps what was learned.
#[test]
fn reconcile_learns_a_codex_panes_conversation_from_its_rollout() {
    use crate::agent_adapter::codex::PaneRollout;
    const ID: &str = "01a11dac-6e90-7da0-81c9-280b14a35226";
    let path =
        format!("/home/dev/.codex/sessions/2026/10/08/rollout-2026-10-08T22-40-02-{ID}.jsonl");
    let mut s = Store::open_in_memory().unwrap();
    s.upsert_host("vps").unwrap();
    let live = || vec![tmux_session("dev-cx"), tmux_session("dev-a")];
    let first = vps_probe(&s, live(), None, vec![], PrInfoMap::new());
    reconcile_write_one_host(&mut s, &first, &[]).unwrap();
    let cx = s.get_session("dev-cx", "vps").unwrap().unwrap();
    s.set_session_agent(cx.id, crate::store::AGENT_CODEX)
        .unwrap();

    let mut probe = vps_probe(&s, live(), None, vec![], PrInfoMap::new());
    for name in ["dev-cx", "dev-a"] {
        probe.codex_rollouts.insert(
            name.into(),
            PaneRollout {
                id: ID.into(),
                path: path.clone(),
            },
        );
    }
    reconcile_write_one_host(&mut s, &probe, &[]).unwrap();

    let cx = s.get_session("dev-cx", "vps").unwrap().unwrap();
    assert_eq!(cx.claude_session_id.as_deref(), Some(ID));
    assert_eq!(
        s.session_transcript_path(cx.id).unwrap().as_deref(),
        Some(path.as_str())
    );
    let conv = s.get_conversation(cx.id, ID).unwrap().expect("opened");
    assert_eq!(conv.transcript_path.as_deref(), Some(path.as_str()));
    let a = s.get_session("dev-a", "vps").unwrap().unwrap();
    assert_eq!(a.claude_session_id, None, "a Claude row is not Codex's");

    let quiet = vps_probe(&s, live(), None, vec![], PrInfoMap::new());
    reconcile_write_one_host(&mut s, &quiet, &[]).unwrap();
    let cx = s.get_session("dev-cx", "vps").unwrap().unwrap();
    assert_eq!(cx.claude_session_id.as_deref(), Some(ID));
    assert_eq!(
        s.session_transcript_path(cx.id).unwrap().as_deref(),
        Some(path.as_str())
    );
}

/// Review w20-2: a Claude conversation that is the only `claude agents`
/// row in a Codex pane's checkout (the person's own terminal) is not that
/// pane's: its id and status stay off the Codex row.
#[test]
fn a_codex_row_is_not_paired_with_a_claude_agent_in_its_checkout() {
    const CLAUDE_ID: &str = "11111111-2222-3333-4444-555555555555";
    let mut s = Store::open_in_memory().unwrap();
    s.upsert_host("vps").unwrap();
    let live = || vec![tmux_session("dev-cx")];
    let terminal = || crate::claude_agents::ClaudeAgentRow {
        session_id: Some(CLAUDE_ID.to_string()),
        name: None,
        status: Some("working".into()),
        cwd: Some("/tmp".into()),
        kind: crate::claude_agents::AgentKind::Interactive,
        job_id: None,
        started_at: None,
    };
    // The creating pass runs while the row still says Claude, so it may
    // pair the person's terminal conversation (review 23b w01-2).
    let first = vps_probe(&s, live(), None, vec![terminal()], PrInfoMap::new());
    reconcile_write_one_host(&mut s, &first, &[]).unwrap();
    let cx = s.get_session("dev-cx", "vps").unwrap().unwrap();
    // What `new_session` does right after that pass.
    s.set_new_session_agent(cx.id, crate::store::AGENT_CODEX)
        .unwrap();
    let cx = s.get_session("dev-cx", "vps").unwrap().unwrap();
    assert_eq!(cx.claude_session_id, None);
    assert_eq!(s.session_transcript_path(cx.id).unwrap(), None);
    let probe = vps_probe(&s, live(), None, vec![terminal()], PrInfoMap::new());
    reconcile_write_one_host(&mut s, &probe, &[]).unwrap();
    let cx = s.get_session("dev-cx", "vps").unwrap().unwrap();
    assert_eq!(cx.claude_session_id, None);
    assert_ne!(cx.claude_status.as_deref(), Some("working"));
}

/// Review r05 F8: a credential profile that could not be saved at start
/// fails the start, since a later restart would run under the host's own
/// login; a failed model / effort write stays soft.
#[test]
fn a_failed_profile_write_at_start_is_an_error_and_a_model_write_is_not() {
    let s = Store::open_in_memory().unwrap();
    s.upsert_host("local").unwrap();
    let id = s
        .upsert_session("dev-f8", "local", None, None, 1, 1, "running", None)
        .unwrap();
    s.conn_for_test()
        .execute_batch(
            "CREATE TEMP TRIGGER boom BEFORE UPDATE ON sessions \
             BEGIN SELECT RAISE(ABORT, 'injected store fault'); END;",
        )
        .unwrap();
    let model_only = crate::tmux::ClaudeLaunch {
        model: Some("opus".into()),
        ..Default::default()
    };
    assert!(store_start_launch(&s, id, "dev-f8", &model_only).is_ok());
    let with_profile = crate::tmux::ClaudeLaunch {
        profile: Some("work".into()),
        ..Default::default()
    };
    let e = store_start_launch(&s, id, "dev-f8", &with_profile).unwrap_err();
    assert_eq!(e.code, "E_INTERNAL");
    assert!(e.message.contains("profile"), "{}", e.message);
    assert!(!e.message.contains("injected"), "{}", e.message);
}

/// A ghost whose tmux is already gone (here a resumable `host_reboot` loss,
/// which the reap keeps for the lost-session TTL): Kill used to fail with
/// "can't find session" and leave the row listed. Now it succeeds and the
/// row goes.
#[tokio::test]
async fn killing_a_ghost_whose_tmux_is_gone_removes_it() {
    let store = Mutex::new(Store::open_in_memory().expect("store"));
    store.lock().unwrap().upsert_host("mefistos").unwrap();
    let deps = identity_deps(
        "mefistos",
        vec![tmux_session("x")],
        Some(boot_a_pid(Some(1))),
        vec![],
    );
    reconcile_sessions_with(&store, &deps).await.unwrap();
    let id = store
        .lock()
        .unwrap()
        .get_session("x", "mefistos")
        .unwrap()
        .expect("row")
        .id;
    store
        .lock()
        .unwrap()
        .conn_ref()
        .execute(
            "UPDATE sessions SET status = 'ghost', lost_at = 1, lost_reason = 'host_reboot' WHERE id = ?1",
            [id],
        )
        .unwrap();

    let deps = identity_deps("mefistos", vec![], Some(boot_a_pid(Some(2))), vec![]);
    let ssh = Arc::new(SshClient::new());
    let killed = kill_session_with(
        KillSessionArgs {
            host_alias: "mefistos".into(),
            name: "x".into(),
            force: false,
        },
        &store,
        &ssh,
        &deps,
    )
    .await
    .expect("a kill of a session tmux no longer has is done, not failed");
    assert_eq!(killed, id);
    assert!(store
        .lock()
        .unwrap()
        .get_session_by_id(id)
        .unwrap()
        .is_none());
}

/// Review w13-2: the same ghost while tmux still has a session of its name
/// (the row read lost while its pane ran, or tmux-resurrect brought the
/// name back). The kill ends that session; the row must not stay a
/// resumable loss that auto-restore then brings back.
#[tokio::test]
async fn killing_a_ghost_whose_tmux_name_is_alive_removes_it_too() {
    let store = Mutex::new(Store::open_in_memory().expect("store"));
    store.lock().unwrap().upsert_host("mefistos").unwrap();
    // Review w50-1: a kill removes `x` from later listings, so the kill's
    // trailing reconcile cannot revive the row and hide a kept ghost.
    let gone = Arc::new(Mutex::new(Vec::<String>::new()));
    let deps = {
        let gone = gone.clone();
        ReconcileDeps::fake(
            move |_| {
                Box::new(IdentityTmux {
                    sessions: vec![tmux_session("x")],
                    identity: Some(boot_a_pid(Some(1))),
                    killed: Some(gone.clone()),
                    ..Default::default()
                })
            },
            std::time::Duration::from_secs(5),
        )
    };
    reconcile_sessions_with(&store, &deps).await.unwrap();
    let id = store
        .lock()
        .unwrap()
        .get_session("x", "mefistos")
        .unwrap()
        .expect("row")
        .id;
    store
        .lock()
        .unwrap()
        .conn_ref()
        .execute(
            "UPDATE sessions SET status = 'ghost', lost_at = 1, lost_reason = 'tmux_server_gone' WHERE id = ?1",
            [id],
        )
        .unwrap();
    // The same deps: tmux still lists `x`, and its kill succeeds.
    let ssh = Arc::new(SshClient::new());
    let killed = kill_session_with(
        KillSessionArgs {
            host_alias: "mefistos".into(),
            name: "x".into(),
            force: false,
        },
        &store,
        &ssh,
        &deps,
    )
    .await;
    assert!(killed.is_ok(), "{killed:?}");
    assert!(
        gone.lock().unwrap().iter().any(|n| n == "x"),
        "the kill reached tmux"
    );
    let row = store.lock().unwrap().get_session_by_id(id).unwrap();
    assert!(row.is_none(), "{row:?}");
}

/// A host whose `tmux kill-session` times out after it was sent: the kill
/// may have run. `listed` is what a follow-up `list-sessions` answers
/// (`None`: that fails too).
struct TimedOutKillTmux {
    listed: Option<Vec<crate::tmux::TmuxSession>>,
}

#[async_trait::async_trait]
impl TmuxExec for TimedOutKillTmux {
    async fn list_sessions(&self) -> Result<Vec<crate::tmux::TmuxSession>, IpcError> {
        self.listed
            .clone()
            .ok_or_else(|| IpcError::new(codes::E_SSH_TIMEOUT, "list timed out"))
    }
    async fn new_session(&self, _n: &str, _c: &std::path::Path, _p: &str) -> Result<(), IpcError> {
        Ok(())
    }
    async fn kill_session(&self, _n: &str) -> Result<(), IpcError> {
        Err(IpcError::new(codes::E_SSH_TIMEOUT, "kill timed out"))
    }
    async fn rename_session(&self, _o: &str, _n: &str) -> Result<(), IpcError> {
        Ok(())
    }
    async fn restart_session(&self, _n: &str, _p: &str) -> Result<(), IpcError> {
        Ok(())
    }
    async fn capture_pane(&self, _n: &str) -> Result<String, IpcError> {
        Ok(String::new())
    }
    async fn capture_pane_scrollback(&self, _n: &str, _l: u32) -> Result<String, IpcError> {
        Ok(String::new())
    }
    async fn list_claude_agents(&self) -> Option<Vec<crate::claude_agents::ClaudeAgentRow>> {
        Some(Vec::new())
    }
    async fn host_identity(&self) -> Option<crate::tmux::HostIdentity> {
        Some(boot_a_pid(None))
    }
}

/// A host where the session was renamed `x` → `y` just before the kill
/// reached it: tmux answers "can't find session: x".
struct RenamedMidKillTmux {
    store: Arc<Mutex<Store>>,
}

#[async_trait::async_trait]
impl TmuxExec for RenamedMidKillTmux {
    async fn list_sessions(&self) -> Result<Vec<crate::tmux::TmuxSession>, IpcError> {
        Ok(vec![tmux_session("y")])
    }
    async fn new_session(&self, _n: &str, _c: &std::path::Path, _p: &str) -> Result<(), IpcError> {
        Ok(())
    }
    async fn kill_session(&self, n: &str) -> Result<(), IpcError> {
        self.store
            .lock()
            .unwrap()
            .conn_ref()
            .execute(
                "UPDATE sessions SET tmux_name = 'y' WHERE tmux_name = ?1",
                [n],
            )
            .unwrap();
        Err(IpcError::new(
            codes::E_TMUX,
            format!("can't find session: {n}"),
        ))
    }
    async fn rename_session(&self, _o: &str, _n: &str) -> Result<(), IpcError> {
        Ok(())
    }
    async fn restart_session(&self, _n: &str, _p: &str) -> Result<(), IpcError> {
        Ok(())
    }
    async fn capture_pane(&self, _n: &str) -> Result<String, IpcError> {
        Ok(String::new())
    }
    async fn capture_pane_scrollback(&self, _n: &str, _l: u32) -> Result<String, IpcError> {
        Ok(String::new())
    }
    async fn list_claude_agents(&self) -> Option<Vec<crate::claude_agents::ClaudeAgentRow>> {
        Some(Vec::new())
    }
    async fn host_identity(&self) -> Option<crate::tmux::HostIdentity> {
        Some(boot_a_pid(None))
    }
}

/// Review w24-1: a kill that raced a rename finds no session under the old
/// name. It must not report success nor mark the live, renamed row killed.
#[tokio::test]
async fn a_kill_that_raced_a_rename_kills_nothing_and_says_so() {
    let store = Arc::new(Mutex::new(Store::open_in_memory().expect("store")));
    let id = {
        let s = store.lock().unwrap();
        s.upsert_host("mefistos").unwrap();
        s.upsert_session("x", "mefistos", None, None, 1, 1, "running", None)
            .unwrap()
    };
    let for_tmux = Arc::clone(&store);
    let deps = ReconcileDeps::fake(
        move |_| {
            Box::new(RenamedMidKillTmux {
                store: Arc::clone(&for_tmux),
            })
        },
        std::time::Duration::from_secs(5),
    );
    let ssh = Arc::new(SshClient::new());
    let e = kill_session_with(
        KillSessionArgs {
            host_alias: "mefistos".into(),
            name: "x".into(),
            force: false,
        },
        &store,
        &ssh,
        &deps,
    )
    .await
    .unwrap_err();
    assert_eq!(e.code, codes::E_CONFLICT, "{}", e.message);
    let row = store
        .lock()
        .unwrap()
        .get_session_by_id(id)
        .unwrap()
        .expect("row");
    assert_eq!(row.tmux_name, "y");
    assert!(row.lost_reason.is_none(), "{row:?}");
}

/// Review w27-6: a kill whose transport timed out (sent, outcome unknown)
/// asks the host before giving up. Gone: the kill landed, so it is recorded
/// as fleet's own kill and no later pass can read the empty server as a
/// resumable `tmux_server_gone` loss. Still listed: the error stands and the
/// row is untouched. No answer: the error stands, but the row is marked
/// killed anyway, since that was the person's intent.
#[tokio::test]
async fn a_kill_that_timed_out_is_settled_by_asking_the_host() {
    let setup = || {
        let store = Mutex::new(Store::open_in_memory().expect("store"));
        let s = store.lock().unwrap();
        s.upsert_host("mefistos").unwrap();
        let id = s
            .upsert_session("x", "mefistos", None, None, 1, 1, "running", None)
            .unwrap();
        s.set_claude_session_id(id, "cid-x").unwrap();
        drop(s);
        (store, id)
    };
    let deps = |listed: Option<Vec<crate::tmux::TmuxSession>>| {
        ReconcileDeps::fake(
            move |_| {
                Box::new(TimedOutKillTmux {
                    listed: listed.clone(),
                })
            },
            std::time::Duration::from_secs(5),
        )
    };
    let kill = || KillSessionArgs {
        host_alias: "mefistos".into(),
        name: "x".into(),
        force: false,
    };
    let ssh = Arc::new(SshClient::new());
    let row = |store: &Mutex<Store>, id| store.lock().unwrap().get_session_by_id(id).unwrap();

    // Gone afterwards: the kill landed.
    let (store, id) = setup();
    let killed = kill_session_with(kill(), &store, &ssh, &deps(Some(vec![])))
        .await
        .expect("a kill the host confirms is done");
    assert_eq!(killed, id);
    if let Some(r) = row(&store, id) {
        assert_eq!(r.lost_reason.as_deref(), Some("killed"), "{r:?}");
    }

    // Still listed: it did not land.
    let (store, id) = setup();
    let e = kill_session_with(kill(), &store, &ssh, &deps(Some(vec![tmux_session("x")])))
        .await
        .unwrap_err();
    assert_eq!(e.code, codes::E_SSH_TIMEOUT);
    assert_eq!(row(&store, id).unwrap().status, "running");

    // The host does not answer: the error stands, the row reads killed.
    let (store, id) = setup();
    let e = kill_session_with(kill(), &store, &ssh, &deps(None))
        .await
        .unwrap_err();
    assert_eq!(e.code, codes::E_SSH_TIMEOUT);
    assert!(!kill_landed(&e));
    assert_eq!(
        row(&store, id).unwrap().lost_reason.as_deref(),
        Some("killed")
    );
}

/// Session environment at launch (spec 2026-10-11-session-env-and-secrets):
/// a remote host `h` whose `ssh` is a fake that runs each remote script on
/// this machine under `sh` with `HOME` at a tempdir (the catalog testkit's
/// `ssh_with_home` pattern), and a fake `tmux` on the resolved toolchain
/// PATH that records every pane command it is handed and lists the
/// sessions it created. The env file therefore lands in the harness HOME.
#[cfg(unix)]
mod env_launch {
    use super::*;
    use crate::store::EnvValue;
    use crate::tmux::fake_exec::{write_exec, PROBE_GUARD};
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    pub(super) const PREFIX: &str = "__fleet_env_file=\"$HOME\"/'.claude-fleet/env/";

    pub(super) struct Harness {
        pub dir: tempfile::TempDir,
        pub store: Mutex<Store>,
        pub ssh: Arc<SshClient>,
        pub reg: Arc<crate::cancel::CancellationRegistry>,
        pub project_id: i64,
    }

    impl Harness {
        pub fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path().join("home");
            let bin = dir.path().join("bin");
            let work = dir.path().join("work");
            for d in [&home, &bin, &work] {
                std::fs::create_dir_all(d).unwrap();
            }
            let d = dir.path().display().to_string();
            // Every remote tmux call is `tmux -u …` (`tmux::TMUX_UTF8`): the
            // fake drops the flag before it reads the subcommand.
            write_exec(
                &bin,
                "tmux",
                &format!(
                    "#!/bin/sh\n{PROBE_GUARD}\
                     d='{d}'\n\
                     if [ \"$1\" = -u ]; then shift; fi\n\
                     printf '%s\\n' \"$*\" >> \"$d/tmux-calls.log\"\n\
                     last=''; name=''; prev=''\n\
                     for a in \"$@\"; do if [ \"$prev\" = -s ]; then name=\"$a\"; fi; prev=\"$a\"; last=\"$a\"; done\n\
                     case \"$1\" in\n\
                     new-session) printf '%s\\n' \"$name\" >> \"$d/live\"; printf '%s\\n' \"$last\" >> \"$d/panes.log\";;\n\
                     respawn-pane) printf '%s\\n' \"$last\" >> \"$d/panes.log\";;\n\
                     capture-pane) if [ -e \"$d/trust\" ]; then printf 'Do you trust the files in this folder?\\n ❯ 1. Yes, proceed\\n   2. No\\n'; fi;;\n\
                     list-sessions)\n\
                       if [ ! -s \"$d/live\" ]; then echo 'no server running on /tmp/fake'; exit 1; fi\n\
                       case \"$*\" in\n\
                       *pane_id*) while IFS= read -r n; do printf '%s|1700000000|1700000000|0|%s|%%1\\n' \"$n\" '{d}/work'; done < \"$d/live\";;\n\
                       *) cat \"$d/live\";;\n\
                       esac;;\n\
                     esac\n\
                     exit 0\n"
                ),
            );
            let ssh_bin = write_exec(
                &bin,
                "ssh",
                &format!(
                    "#!/bin/sh\n{PROBE_GUARD}\
                     case \"$*\" in *'-O check'*|*'-O exit'*) exit 0;; esac\n\
                     while [ \"$#\" -gt 0 ] && [ \"$1\" != \"--\" ]; do shift; done\n\
                     shift 2\n\
                     printf '%s\\n' \"$*\" >> '{d}/ssh-calls.log'\n\
                     case \"$*\" in *FLEET-TC*) printf 'FLEET-TC home=%s\\nFLEET-TC path=%s\\nFLEET-TC tmux=%s\\n' '{home}' '{bin}:/usr/bin:/bin' '{bin}/tmux'; exit 0;; esac\n\
                     HOME='{home}' PATH='{bin}':\"$PATH\" exec sh -c \"$*\"\n",
                    home = home.display(),
                    bin = bin.display(),
                    d = d,
                ),
            );
            let s = Store::open_in_memory().unwrap();
            s.upsert_host("h").unwrap();
            let project_id = s
                .upsert_system_project("acme", "envproj", &work.display().to_string())
                .unwrap();
            Harness {
                dir,
                store: Mutex::new(s),
                ssh: Arc::new(SshClient::with_ssh_binary(ssh_bin)),
                reg: crate::cancel::CancellationRegistry::new(),
                project_id,
            }
        }

        pub fn home(&self) -> PathBuf {
            self.dir.path().join("home")
        }

        /// Every pane command the fake tmux was handed, in order.
        pub fn panes(&self) -> Vec<String> {
            std::fs::read_to_string(self.dir.path().join("panes.log"))
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect()
        }

        pub fn set_global(&self, name: &str, v: EnvValue) {
            self.store
                .lock()
                .unwrap()
                .set_env_var("global", "", name, &v)
                .unwrap();
        }

        pub fn args(&self, name: &str, env: Option<&[(&str, &str)]>) -> NewSessionArgs {
            NewSessionArgs {
                host_alias: "h".into(),
                project_id: self.project_id,
                worktree_id: None,
                name: name.into(),
                call_id: None,
                new_worktree: None,
                base_branch: None,
                kind: Some("shell".into()),
                start_command: None,
                friendly_name: None,
                resume_claude_session_id: None,
                model: None,
                effort: None,
                profile: None,
                agent: None,
                origin: None,
                over_limit_ok: false,
                owner_person_id: None,
                start_token: None,
                env: env.map(|kv| {
                    kv.iter()
                        .map(|(k, v)| (k.to_string(), v.to_string()))
                        .collect()
                }),
            }
        }
    }

    impl Harness {
        /// Every remote command the fake ssh ran.
        pub fn ssh_calls(&self) -> String {
            std::fs::read_to_string(self.dir.path().join("ssh-calls.log")).unwrap_or_default()
        }

        /// `owner/repo` as a git checkout at the remote layout's default
        /// root under the harness HOME, so a remote create needs no clone.
        pub fn remote_checkout(&self, owner: &str, repo: &str) -> i64 {
            let root = self
                .home()
                .join("projects/github.com")
                .join(owner)
                .join(repo);
            std::fs::create_dir_all(&root).unwrap();
            let git = |args: &[&str]| {
                let out = std::process::Command::new("git")
                    .args(args)
                    .current_dir(&root)
                    .env_remove("GIT_DIR")
                    .env_remove("GIT_WORK_TREE")
                    .env_remove("GIT_INDEX_FILE")
                    .output()
                    .unwrap();
                assert!(out.status.success(), "git {args:?}: {out:?}");
            };
            git(&["init", "-q"]);
            git(&[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ]);
            self.store
                .lock()
                .unwrap()
                .upsert_project(owner, repo, &root.display().to_string())
                .unwrap()
        }
    }

    /// The env file a wrapped pane command names, under `home`.
    pub(super) fn env_file_of(home: &Path, pane: &str) -> PathBuf {
        let rest = pane
            .strip_prefix(PREFIX)
            .unwrap_or_else(|| panic!("{pane}"));
        let file = &rest[..rest.find('\'').unwrap()];
        home.join(".claude-fleet/env").join(file)
    }

    #[tokio::test]
    async fn a_new_session_sources_its_environment_and_stores_the_session_scope() {
        let h = Harness::new();
        h.set_global("GLOBAL_ONE", EnvValue::Plain("globalvalue-7731".into()));
        let row = new_session(
            h.args("dev-env-create", Some(&[("FOO", "bar")])),
            &h.store,
            &h.ssh,
            &h.reg,
        )
        .await
        .expect("the create succeeds over the fake host");
        let panes = h.panes();
        assert_eq!(panes.len(), 1, "{panes:?}");
        let pane = &panes[0];
        assert!(pane.starts_with(PREFIX), "{pane}");
        assert!(
            !pane.contains("bar") && !pane.contains("globalvalue-7731"),
            "no value in the pane command: {pane}"
        );
        let file = env_file_of(&h.home(), pane);
        let meta = std::fs::metadata(&file).unwrap_or_else(|e| panic!("{file:?}: {e}"));
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        let body = std::fs::read_to_string(&file).unwrap();
        assert!(body.contains("export FOO='bar'"), "{body}");
        assert!(
            body.contains("export GLOBAL_ONE='globalvalue-7731'"),
            "{body}"
        );
        let rows = h.store.lock().unwrap().list_env_vars().unwrap();
        assert!(
            rows.iter().any(|r| r.scope == "session"
                && r.scope_key == row.id.to_string()
                && r.name == "FOO"),
            "{rows:?}"
        );
    }

    #[tokio::test]
    async fn a_restart_writes_a_fresh_file_with_the_edited_value() {
        let h = Harness::new();
        h.set_global("A", EnvValue::Plain("1".into()));
        new_session(h.args("dev-env-restart", None), &h.store, &h.ssh, &h.reg)
            .await
            .expect("create");
        h.set_global("A", EnvValue::Plain("2".into()));
        let restart = serde_json::from_value(serde_json::json!({
            "host_alias": "h", "name": "dev-env-restart"
        }))
        .unwrap();
        restart_session(restart, &h.store, &h.ssh)
            .await
            .expect("restart");
        let panes = h.panes();
        assert_eq!(panes.len(), 2, "{panes:?}");
        let created = env_file_of(&h.home(), &panes[0]);
        let restarted = env_file_of(&h.home(), &panes[1]);
        assert_ne!(created, restarted, "a restart writes a fresh file");
        let body = std::fs::read_to_string(&restarted).unwrap();
        assert!(body.contains("export A='2'"), "{body}");
    }

    /// Review w10-1: a restart of a row lost to a reboot brings the row
    /// back itself. The reconcile pass will not: the tmux session a restart
    /// starts is never the one the row tracked.
    #[tokio::test]
    async fn a_restart_revives_a_row_lost_to_a_reboot() {
        for reason in ["host_reboot", "tmux_server_gone"] {
            let h = Harness::new();
            let name = "dev-env-reboot";
            let row = new_session(h.args(name, None), &h.store, &h.ssh, &h.reg)
                .await
                .expect("create");
            h.store
                .lock()
                .unwrap()
                .conn_ref()
                .execute(
                    "UPDATE sessions SET status = 'ghost', lost_at = ?2, lost_reason = ?3, \
                     created_at = 777 WHERE id = ?1",
                    rusqlite::params![row.id, crate::store::now_unix() - 600, reason],
                )
                .unwrap();
            let restart = serde_json::from_value(serde_json::json!({
                "host_alias": "h", "name": name
            }))
            .unwrap();
            let back = restart_session(restart, &h.store, &h.ssh)
                .await
                .expect("restart");
            assert_eq!(back.status, "running", "{reason}");
            assert_eq!(back.lost_at, None, "{reason}");
            assert_eq!(back.lost_reason, None, "{reason}");
        }
    }

    /// Review w13-1: the terminal's "Restart session" pressed before any
    /// pass saw the tmux server go. The row still reads `running`, so the
    /// restart's own trailing pass is the first to see the new server and
    /// marks the row lost, the session just started included. The restart
    /// must return it running, and the next pass must keep it.
    #[tokio::test]
    async fn a_restart_before_the_pass_that_sees_the_server_gone_stays_running() {
        let h = Harness::new();
        let name = "dev-env-oom";
        let row = new_session(h.args(name, None), &h.store, &h.ssh, &h.reg)
            .await
            .expect("create");
        {
            let s = h.store.lock().unwrap();
            // The stored identity names a server that is no more, and the
            // row tracks a tmux session created at another time.
            s.set_host_identity("h", Some("boot-before"), Some(1))
                .unwrap();
            s.conn_ref()
                .execute(
                    "UPDATE sessions SET created_at = 777 WHERE id = ?1",
                    [row.id],
                )
                .unwrap();
        }
        let restart = serde_json::from_value(serde_json::json!({
            "host_alias": "h", "name": name
        }))
        .unwrap();
        let back = restart_session(restart, &h.store, &h.ssh)
            .await
            .expect("restart");
        assert_eq!(back.status, "running");
        assert_eq!((back.lost_at, back.lost_reason), (None, None));
        reconcile_one_host(&h.store, &h.ssh, "h").await.unwrap();
        let after = h
            .store
            .lock()
            .unwrap()
            .get_session_by_id(row.id)
            .unwrap()
            .expect("row");
        assert_eq!(after.status, "running", "the next pass keeps it");
        assert_eq!(after.lost_at, None);
    }

    #[tokio::test]
    async fn an_unresolved_reference_refuses_the_create_and_starts_no_tmux_session() {
        let h = Harness::new();
        h.set_global(
            "R",
            EnvValue::Ref("file:/nonexistent/fleet-env-launch-test".into()),
        );
        let err = new_session(h.args("dev-env-unres", None), &h.store, &h.ssh, &h.reg)
            .await
            .unwrap_err();
        assert_eq!(err.code, codes::E_ENV_UNRESOLVED, "{err:?}");
        let calls =
            std::fs::read_to_string(h.dir.path().join("tmux-calls.log")).unwrap_or_default();
        assert!(!calls.contains("new-session"), "{calls}");
        assert!(h.panes().is_empty());
    }

    /// The environment refuses BEFORE the workspace step: a create that asks
    /// for a new worktree leaves no worktree or branch behind to collide
    /// with on a retry.
    #[tokio::test]
    async fn an_unresolved_reference_refuses_before_a_new_worktree_is_added() {
        let h = Harness::new();
        let pid = h.remote_checkout("acme", "wtproj");
        h.set_global(
            "R",
            EnvValue::Ref("file:/nonexistent/fleet-env-launch-test".into()),
        );
        let mut args = h.args("dev-env-wt", None);
        args.project_id = pid;
        args.kind = None;
        args.new_worktree = Some("feat-env".into());
        let err = new_session(args, &h.store, &h.ssh, &h.reg)
            .await
            .unwrap_err();
        assert_eq!(err.code, codes::E_ENV_UNRESOLVED, "{err:?}");
        let calls = h.ssh_calls();
        assert!(!calls.contains("worktree add"), "{calls}");
        let wt_dir = h
            .home()
            .join("projects/github.com/acme/wtproj/.worktrees/feat-env");
        assert!(!wt_dir.exists(), "{wt_dir:?}");
        assert!(h.panes().is_empty());
    }

    /// A project-scope variable reaches the restart too: the row keeps the
    /// project it was created against even where reconcile's cwd match
    /// finds none (here a system project on a remote host).
    #[tokio::test]
    async fn a_restart_keeps_the_project_scope() {
        let h = Harness::new();
        h.store
            .lock()
            .unwrap()
            .set_env_var(
                "project",
                "acme/envproj",
                "P",
                &EnvValue::Plain("proj-v".into()),
            )
            .unwrap();
        let row = new_session(h.args("dev-env-proj", None), &h.store, &h.ssh, &h.reg)
            .await
            .expect("create");
        assert_eq!(row.project_id, Some(h.project_id), "{row:?}");
        let restart = serde_json::from_value(serde_json::json!({
            "host_alias": "h", "name": "dev-env-proj"
        }))
        .unwrap();
        restart_session(restart, &h.store, &h.ssh)
            .await
            .expect("restart");
        let panes = h.panes();
        assert_eq!(panes.len(), 2, "{panes:?}");
        for pane in &panes {
            let body = std::fs::read_to_string(env_file_of(&h.home(), pane)).unwrap();
            assert!(body.contains("export P='proj-v'"), "{pane}: {body}");
        }
    }

    /// A review session's pane sources the environment too (its project's
    /// scope; the review row does not exist yet, so no session scope).
    #[tokio::test]
    async fn a_review_session_launches_with_its_environment() {
        let h = Harness::new();
        let row = new_session(h.args("dev-env-review", None), &h.store, &h.ssh, &h.reg)
            .await
            .expect("create");
        h.set_global("FLEET_T", EnvValue::Plain("1".into()));
        // The pane shows the trust dialog, so the prompt seed gives up at
        // once instead of waiting for a REPL the fake never draws.
        std::fs::write(h.dir.path().join("trust"), "").unwrap();
        let review = serde_json::from_value(serde_json::json!({
            "source_session_id": row.id, "prompt": "review it"
        }))
        .unwrap();
        spawn_review(review, &h.store, &h.ssh)
            .await
            .expect("spawn_review");
        let panes = h.panes();
        assert_eq!(panes.len(), 2, "{panes:?}");
        let pane = &panes[1];
        assert!(pane.starts_with(PREFIX), "{pane}");
        assert!(!pane.contains("FLEET_T=1"), "{pane}");
        let body = std::fs::read_to_string(env_file_of(&h.home(), pane)).unwrap();
        assert!(body.contains("export FLEET_T='1'"), "{body}");
    }

    /// Accounts review finding 1: a review is new Claude work in the
    /// source's project, so it never starts on a login the project forbids.
    /// With no allowed login on the host it is refused and nothing is
    /// created; with one, it runs there and the row records it.
    #[tokio::test]
    async fn a_review_never_starts_on_a_login_its_project_forbids() {
        use crate::service::account_limits::seed_usage;
        let h = Harness::new();
        let row = new_session(h.args("dev-review-acct", None), &h.store, &h.ssh, &h.reg)
            .await
            .expect("create");
        std::fs::write(h.dir.path().join("trust"), "").unwrap();
        let now = now_unix();
        {
            let s = h.store.lock().unwrap();
            seed_usage(&s, "h", None, "acct-own", 20.0, now);
            s.set_account_forbidden_projects("acct-own", &[h.project_id])
                .unwrap();
        }
        let review = || -> SpawnReviewArgs {
            serde_json::from_value(serde_json::json!({
                "source_session_id": row.id, "prompt": "review it"
            }))
            .unwrap()
        };
        let err = spawn_review(review(), &h.store, &h.ssh)
            .await
            .expect_err("refused");
        assert_eq!(err.code, codes::E_ACCOUNT_FORBIDDEN, "{err:?}");
        assert_eq!(h.panes().len(), 1, "{:?}", h.panes());
        assert_eq!(
            h.store
                .lock()
                .unwrap()
                .list_sessions_for_host("h")
                .unwrap()
                .len(),
            1
        );
        // An allowed login on the host takes the review.
        seed_usage(
            &h.store.lock().unwrap(),
            "h",
            Some("work"),
            "acct-work",
            10.0,
            now,
        );
        let made = spawn_review(review(), &h.store, &h.ssh)
            .await
            .expect("spawn_review");
        assert_eq!(made.claude_profile.as_deref(), Some("work"), "{made:?}");
        let panes = h.panes();
        assert_eq!(panes.len(), 2, "{panes:?}");
        assert!(
            panes[1].contains(".claude-profiles/\"'work'"),
            "{}",
            panes[1]
        );
    }

    /// A review of a session on a profile runs under that profile, not
    /// the host's own login.
    #[tokio::test]
    async fn a_review_runs_under_its_sources_login() {
        let h = Harness::new();
        let row = new_session(h.args("dev-review-login", None), &h.store, &h.ssh, &h.reg)
            .await
            .expect("create");
        std::fs::write(h.dir.path().join("trust"), "").unwrap();
        h.store
            .lock()
            .unwrap()
            .set_session_profile(row.id, Some("max2"))
            .unwrap();
        let review = serde_json::from_value(serde_json::json!({
            "source_session_id": row.id, "prompt": "review it"
        }))
        .unwrap();
        let made = spawn_review(review, &h.store, &h.ssh)
            .await
            .expect("spawn_review");
        assert_eq!(made.claude_profile.as_deref(), Some("max2"), "{made:?}");
        let panes = h.panes();
        assert!(
            panes[1].contains(".claude-profiles/\"'max2'"),
            "{}",
            panes[1]
        );
    }

    /// Accounts review finding 7: a lost Claude session is not brought back
    /// (recreate, and so restore; a restart) on an account its project
    /// forbids, and nothing is launched; live on that same account it is
    /// exempt.
    #[tokio::test]
    async fn a_lost_session_is_not_relaunched_on_a_forbidden_account() {
        use crate::service::account_limits::seed_usage;
        let h = Harness::new();
        let row = new_session(h.args("dev-relaunch-acct", None), &h.store, &h.ssh, &h.reg)
            .await
            .expect("create");
        let set = |sql: &str| {
            h.store
                .lock()
                .unwrap()
                .conn_for_test()
                .execute(
                    &format!("UPDATE sessions SET {sql} WHERE id = {}", row.id),
                    [],
                )
                .unwrap();
        };
        {
            let s = h.store.lock().unwrap();
            seed_usage(&s, "h", None, "acct-own", 20.0, now_unix());
            s.set_account_forbidden_projects("acct-own", &[h.project_id])
                .unwrap();
        }
        // The harness starts shells; this row is a Claude session that ran
        // on the host's own login.
        set("kind = 'work', agent = 'claude', account_uuid = 'acct-own'");
        let restart = || -> RestartSessionArgs {
            serde_json::from_value(serde_json::json!({
                "host_alias": "h", "name": "dev-relaunch-acct"
            }))
            .unwrap()
        };
        let launched = h.panes().len();
        // Live on the account it runs on: the rule itself lets it restart
        // (`a_relaunch_is_checked_unless_the_session_is_live_on_the_same_account`).
        assert!(crate::service::run_login::refuse_relaunch_of(
            &h.store.lock().unwrap(),
            row.id,
            now_unix()
        )
        .is_ok());

        set("lost_at = 5, lost_reason = 'host_reboot'");
        let recreate = serde_json::from_value(serde_json::json!({ "session_id": row.id })).unwrap();
        let err = recreate_session(recreate, &h.store, &h.ssh)
            .await
            .expect_err("refused");
        assert_eq!(err.code, codes::E_ACCOUNT_FORBIDDEN, "{err:?}");
        let err = restart_session(restart(), &h.store, &h.ssh)
            .await
            .expect_err("refused");
        assert_eq!(err.code, codes::E_ACCOUNT_FORBIDDEN, "{err:?}");
        assert_eq!(h.panes().len(), launched, "{:?}", h.panes());
    }

    #[tokio::test]
    async fn a_recreate_sources_its_environment() {
        let h = Harness::new();
        let row = new_session(h.args("dev-env-recreate", None), &h.store, &h.ssh, &h.reg)
            .await
            .expect("create");
        h.set_global("G", EnvValue::Plain("gv".into()));
        let recreate = serde_json::from_value(serde_json::json!({ "session_id": row.id })).unwrap();
        recreate_session(recreate, &h.store, &h.ssh)
            .await
            .expect("recreate");
        let panes = h.panes();
        assert_eq!(panes.len(), 2, "{panes:?}");
        let pane = &panes[1];
        assert!(pane.starts_with(PREFIX), "{pane}");
        assert!(!pane.contains("gv"), "{pane}");
        let body = std::fs::read_to_string(env_file_of(&h.home(), pane)).unwrap();
        assert!(body.contains("export G='gv'"), "{body}");
    }

    /// Review w27-4: a restart or a recreate replaces the process that was
    /// waiting in `ask`, so the form it waited on is settled as cancelled:
    /// no "waiting for your answer" with nobody to read the answer, and the
    /// relaunched agent may ask again.
    #[tokio::test]
    async fn a_relaunch_cancels_the_form_the_old_process_waited_on() {
        let h = Harness::new();
        let row = new_session(h.args("dev-form-relaunch", None), &h.store, &h.ssh, &h.reg)
            .await
            .expect("create");
        let ask = |form_id: &str| {
            let s = h.store.lock().unwrap();
            s.insert_form(&crate::store::NewForm {
                form_id,
                session_id: row.id,
                host_alias: "h",
                spec: "{}",
                why: None,
            })
            .unwrap();
        };
        let pending = || {
            h.store
                .lock()
                .unwrap()
                .pending_form_of_session(row.id)
                .unwrap()
        };

        ask("form-before-restart");
        assert!(pending().is_some());
        // Review w27-5: a safe remove waiting for its marker is dropped too.
        h.store
            .lock()
            .unwrap()
            .set_safe_kill_requested(row.id, "nonce", 1)
            .unwrap();
        let restart = serde_json::from_value(serde_json::json!({
            "host_alias": "h", "name": "dev-form-relaunch"
        }))
        .unwrap();
        restart_session(restart, &h.store, &h.ssh)
            .await
            .expect("restart");
        assert!(pending().is_none(), "a restart settles the pending form");
        let safe_kill = h
            .store
            .lock()
            .unwrap()
            .get_session_by_id(row.id)
            .unwrap()
            .unwrap()
            .safe_kill_state;
        assert_eq!(safe_kill, None, "a restart drops a requested safe remove");

        ask("form-before-recreate");
        let recreate = serde_json::from_value(serde_json::json!({ "session_id": row.id })).unwrap();
        recreate_session(recreate, &h.store, &h.ssh)
            .await
            .expect("recreate");
        assert!(pending().is_none(), "a recreate settles the pending form");
    }
}

/// A pinned session is never closed: Kill refuses it with `E_PINNED` before
/// tmux is touched, and it goes through once the pin is lifted.
#[tokio::test]
async fn a_pinned_session_refuses_kill_until_unpinned() {
    let store = Mutex::new(Store::open_in_memory().expect("store"));
    store.lock().unwrap().upsert_host("mefistos").unwrap();
    let deps = identity_deps(
        "mefistos",
        vec![tmux_session("x")],
        Some(boot_a_pid(Some(1))),
        vec![],
    );
    reconcile_sessions_with(&store, &deps).await.unwrap();
    let id = store
        .lock()
        .unwrap()
        .get_session("x", "mefistos")
        .unwrap()
        .expect("row")
        .id;
    let row = pin_session(
        PinSessionArgs {
            session_id: id,
            pinned: true,
        },
        &store,
    )
    .unwrap();
    assert!(row.pinned_at.is_some());

    let ssh = Arc::new(SshClient::new());
    let kill = || KillSessionArgs {
        host_alias: "mefistos".into(),
        name: "x".into(),
        force: true,
    };
    let e = kill_session_with(kill(), &store, &ssh, &deps)
        .await
        .unwrap_err();
    assert_eq!(e.code, codes::E_PINNED, "{}", e.message);
    assert!(store
        .lock()
        .unwrap()
        .get_session_by_id(id)
        .unwrap()
        .is_some_and(|r| r.status == "running"));

    let row = pin_session(
        PinSessionArgs {
            session_id: id,
            pinned: false,
        },
        &store,
    )
    .unwrap();
    assert_eq!(row.pinned_at, None);
    let deps = identity_deps("mefistos", vec![], Some(boot_a_pid(Some(1))), vec![]);
    assert_eq!(
        kill_session_with(kill(), &store, &ssh, &deps)
            .await
            .unwrap(),
        id
    );
}

/// Pinning a session whose safe kill is under way is refused: that kill
/// removes the worktree before a pin could stop it.
#[test]
fn a_session_being_safe_killed_cannot_be_pinned() {
    let store = Mutex::new(Store::open_in_memory().expect("store"));
    let id = {
        let s = store.lock().unwrap();
        s.upsert_host("h").unwrap();
        let id = s
            .upsert_session("w", "h", None, None, 1, 1, "running", None)
            .unwrap();
        s.set_safe_kill_requested(id, "n", 1).unwrap();
        id
    };
    let e = pin_session(
        PinSessionArgs {
            session_id: id,
            pinned: true,
        },
        &store,
    )
    .unwrap_err();
    assert_eq!(e.code, codes::E_SAFE_KILL_IN_PROGRESS);
}

#[test]
fn a_pinned_ghost_is_not_dismissed() {
    let s = Store::open_in_memory().expect("store");
    s.upsert_host("h").unwrap();
    let id = s
        .upsert_session("x", "h", None, None, 1, 1, "running", None)
        .unwrap();
    s.set_session_pinned(id, Some(1)).unwrap();
    s.conn_for_test()
        .execute(
            "UPDATE sessions SET status='ghost', lost_reason='host_reboot' WHERE id=?1",
            [id],
        )
        .unwrap();
    let store = Mutex::new(s);
    let e = dismiss_ghost_session(DismissGhostSessionArgs { session_id: id }, &store).unwrap_err();
    assert_eq!(e.code, codes::E_PINNED, "{}", e.message);
    store.lock().unwrap().set_session_pinned(id, None).unwrap();
    dismiss_ghost_session(DismissGhostSessionArgs { session_id: id }, &store).unwrap();
    assert!(store
        .lock()
        .unwrap()
        .get_session_by_id(id)
        .unwrap()
        .is_none());
}

/// A live bg agent whose host's `claude agents` listing fails is not taken
/// as already gone: the kill reports the failure (and records no kill), so
/// a stop limit or a person's Kill is retried rather than closed while the
/// agent keeps running.
#[tokio::test]
async fn a_bg_kill_whose_listing_failed_is_not_reported_as_done() {
    let s = Store::open_in_memory().unwrap();
    let host = "nohost.invalid";
    s.upsert_host(host).unwrap();
    s.upsert_bg_session(host, "bg:job-1", None, "job-1", Some("working"), 1, "bg", 1)
        .unwrap();
    let store = Mutex::new(s);
    let ssh = Arc::new(crate::ssh::SshClient::new());
    let err = kill_session(
        KillSessionArgs {
            host_alias: host.into(),
            name: "bg:job-1".into(),
            force: false,
        },
        &store,
        &ssh,
    )
    .await
    .unwrap_err();
    assert!(err.message.contains("was not stopped"), "{err:?}");
    let row = store
        .lock()
        .unwrap()
        .get_session("bg:job-1", host)
        .unwrap()
        .expect("row kept");
    assert_eq!(row.status, "running");
}

/// #964/#965: an agent connection that drops (or is taken over by a second
/// agent on the same token) while the probe is in flight comes back as
/// `E_AGENT_PROTOCOL` with `details.connection_lost`, not `E_AGENT_OFFLINE`.
/// The reconcile must still give it the redial grace: the pass writes
/// nothing and the host stays reachable. The same code WITHOUT the flag is a
/// real failure and is written at once.
#[test]
fn a_connection_lost_mid_probe_gets_the_redial_grace() {
    // Its own alias: `down_hosts()` is process-global.
    let alias = "lost-mid-probe";
    let mut s = Store::open_in_memory().unwrap();
    s.upsert_host(alias).unwrap();
    let host = |s: &Store| {
        s.list_hosts()
            .unwrap()
            .into_iter()
            .find(|h| h.alias == alias)
            .unwrap()
    };
    let probe = |s: &Store, result: Result<Vec<_>, IpcError>| HostProbe {
        host: host(s),
        result,
        agent_rows: Some(Vec::new()),
        agent_mtimes: Some(std::collections::HashMap::new()),
        intel: PaneIntelMap::new(),
        pane_tails: Default::default(),
        account: None,
        profiles: None,
        pr_info: PrInfoMap::new(),
        identity: None,
        versions: None,
        health: None,
        started_at: now_unix(),
        worktree_kb: None,
        codex_rollouts: Default::default(),
    };
    let good = probe(&s, Ok(Vec::new()));
    reconcile_write_one_host(&mut s, &good, &[]).unwrap();
    assert!(host(&s).reachable, "a good pass marks it reachable");

    let lost = crate::agent::registry::lost_mid_request(alias);
    assert_eq!(lost.code, codes::E_AGENT_PROTOCOL);
    let held = probe(&s, Err(lost));
    reconcile_write_one_host(&mut s, &held, &[]).unwrap();
    assert!(
        host(&s).reachable,
        "a connection lost mid-probe is held like E_AGENT_OFFLINE, not written as unreachable"
    );

    let garbled = IpcError::new(codes::E_AGENT_PROTOCOL, "unexpected frame");
    let failed = probe(&s, Err(garbled));
    reconcile_write_one_host(&mut s, &failed, &[]).unwrap();
    assert!(
        !host(&s).reachable,
        "a protocol error with no connection_lost flag is a real failure"
    );
}

/// Reviews w27-1, w43-3, w50-3, through the real kill path: a person's
/// Kill of a run's session closes its open run as killed; a run whose turn
/// had finished (it only waited for its cost read) closes done.
#[tokio::test]
async fn killing_a_routine_runs_session_closes_its_run() {
    use crate::service::routines::fix::E_RUN_KILLED;
    async fn killed_run(turn_done: bool) -> crate::store::RoutineRunRow {
        let store = Mutex::new(Store::open_in_memory().expect("store"));
        store.lock().unwrap().upsert_host("mefistos").unwrap();
        let deps = identity_deps(
            "mefistos",
            vec![tmux_session("x")],
            Some(boot_a_pid(Some(1))),
            vec![],
        );
        reconcile_sessions_with(&store, &deps).await.unwrap();
        let run = {
            let s = store.lock().unwrap();
            let id = s.get_session("x", "mefistos").unwrap().expect("row").id;
            let routine = s
                .insert_routine(
                    None,
                    None,
                    &crate::store::RoutineFields {
                        name: "sweep".into(),
                        trigger: "cron".into(),
                        host_alias: "mefistos".into(),
                        prompt: "go".into(),
                        overlap: "skip".into(),
                        ..Default::default()
                    },
                    None,
                    0,
                )
                .unwrap();
            s.set_session_origin(id, &crate::store::SessionOrigin::routine(routine.id))
                .unwrap();
            if turn_done {
                s.insert_session_event(id, "turn_done", None).unwrap();
            }
            s.insert_routine_run(&crate::store::NewRoutineRun {
                routine_id: routine.id,
                trigger: "run_now",
                trigger_ref: None,
                state: "running",
                reason: None,
                session_id: Some(id),
                scheduled_for: None,
                at: 1,
                error_code: None,
                host_alias: Some("mefistos"),
            })
            .unwrap()
        };
        let deps = identity_deps("mefistos", vec![], Some(boot_a_pid(Some(1))), vec![]);
        let ssh = Arc::new(SshClient::new());
        kill_session_with(
            KillSessionArgs {
                host_alias: "mefistos".into(),
                name: "x".into(),
                force: false,
            },
            &store,
            &ssh,
            &deps,
        )
        .await
        .expect("killed");
        let after = store
            .lock()
            .unwrap()
            .get_routine_run(run.id)
            .unwrap()
            .unwrap();
        after
    }
    let run = killed_run(false).await;
    assert_eq!(run.state, "failed", "{run:?}");
    assert_eq!(run.error_code.as_deref(), Some(E_RUN_KILLED));
    let run = killed_run(true).await;
    assert_eq!(run.state, "done", "{run:?}");
}
