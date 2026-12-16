//! The routines' scheduler: one pass every [`TICK_EVERY`] that settles the
//! open runs, then fires every due cron routine and every event routine
//! whose event was written, each under its lease, so a hub and a desktop on
//! one store never both fire one routine. A restart loses nothing: a fire
//! missed while the process was down runs once at the next pass, and the
//! next one is counted from then. A fire under way when it stopped is not
//! started again: the next one is counted before a fire starts. A finished
//! run's session is closed once it has idled [`RUN_SESSION_IDLE_SECS`],
//! except a routine's newest few and any a person touched (w06-8).

use super::fix::{
    turn_code, E_NO_SESSION, E_PROMPT_NOT_DELIVERED, E_PROMPT_NOT_QUEUED, E_RUN_BUDGET,
    E_RUN_KILLED, E_RUN_STALE, E_RUN_STALE_HARD, E_RUN_TIME_CAP, E_RUN_WAITING, E_SESSION_LOST,
    E_SESSION_REMOVED,
};
use super::{
    decide, is_fleet_event, record_skip, repo_matches, stored_kind, trace, usd, Decision, EVENTS,
    NEEDS_YOU, PR_EVENTS,
};
use crate::cancel::CancellationRegistry;
use crate::ipc_error::{lock, IpcError};
use crate::service::decide::routine_run_outcome::{self, PaneReader, TmuxPanes};
use crate::service::run_trace::Step;
use crate::service::sessions::NewSessionArgs;
use crate::ssh::SshClient;
use crate::store::{
    FleetEventRow, NewRoutineRun, RoutineRow, RoutineRunRow, SessionOrigin, SessionRow, Store,
};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How often the scheduler looks.
pub const TICK_EVERY: Duration = Duration::from_secs(20);
/// A run whose session finished no turn in this long is failed.
pub const RUN_STALE_SECS: i64 = 6 * 3600;
/// Past this, a run is failed and its turn stopped even while its session
/// reads `working` (review 23b w02-1): a Claude stuck in an API retry loop
/// keeps its spinner moving, and the run would hold `overlap: skip` for good.
pub const RUN_STALE_HARD_SECS: i64 = 24 * 3600;
/// A `working` status counts only when a reconcile pass saw the session
/// this recently: a host that went offline mid-turn keeps the row's last
/// status, and its run must fail so `fallback_host` can take the next fire.
pub const RUN_WORKING_FRESH_SECS: i64 = 600;

/// How long a run's prompt may stay untyped before the run fails as
/// undelivered. Typing gives up well inside it (90 s, plus 15 min for a
/// dialog a person must clear); a run past it lost its typing to a hub
/// restart, and would otherwise hold `overlap: skip` for six hours.
pub const PROMPT_DELIVERY_SECS: i64 = 30 * 60;
/// Session events one event routine reads per pass.
pub const EVENTS_PER_PASS: i64 = 50;
/// A failed run older than this is not retried (`retry_once`): a pass
/// missed for longer, a restart, does not start yesterday's work.
pub const RETRY_WITHIN_SECS: i64 = 3600;
/// A run that ended at a rate limit waits for the limit to lift before its
/// retry (F16), and a weekly limit can take days: it stays retryable this
/// long, so the wait does not age it out.
pub const RATE_LIMIT_RETRY_WITHIN_SECS: i64 = 8 * 86_400;
/// A finished run's session is closed once it has sat idle this long
/// (w06-8): each run leaves a live Claude behind, and a `*/30` routine
/// would leave about 48 a day on its host.
pub const RUN_SESSION_IDLE_SECS: i64 = 12 * 3600;
/// The newest live sessions of each routine that stay open however long
/// they idle, for a person to read the last runs in.
pub const RUN_SESSIONS_KEPT: i64 = 3;
/// Sessions one pass closes at most.
const CLOSES_PER_PASS: i64 = 5;

/// Starts a run's session: the real start path in production, a fake in
/// tests.
#[async_trait::async_trait]
pub trait Spawn: Send + Sync {
    async fn spawn(&self, args: NewSessionArgs) -> Result<SessionRow, IpcError>;
    /// Reads a run's screen for Jev's outcome (step 8.10); `None` where no
    /// pane can be read (tests).
    fn panes(&self) -> Option<Arc<dyn PaneReader>> {
        None
    }
    /// Reads the tools an open run's session finished, for its trace;
    /// `None` where no transcript can be read (tests).
    fn tools(&self) -> Option<Arc<dyn super::work_steps::ToolReader>> {
        None
    }
    /// Reads a finished run's replies for its routine's notebooks
    /// (migration 204); `None` where no transcript can be read (tests).
    fn replies(&self) -> Option<Arc<dyn super::memory::ReplyReader>> {
        None
    }
    /// Stops the turn of a run past its time cap (G3.8): Escape in its
    /// pane, so the session stays for a person to read. Nothing in tests.
    async fn stop_turn(&self, _host_alias: &str, _tmux_name: &str) -> Result<(), IpcError> {
        Ok(())
    }
    /// Closes a finished run's idle session (w06-8). A run's session works
    /// in its project's own directory, not a worktree, so ending it loses no
    /// file: a plain kill, which still refuses a pinned session and the
    /// fleet controller. Nothing in tests.
    async fn close(&self, _host_alias: &str, _tmux_name: &str) -> Result<(), IpcError> {
        Ok(())
    }
    /// Types a run's prompt into its fresh session once Claude is ready
    /// (`handover` is the row queued with the same text). `Err` says why it
    /// was not typed. Nothing in tests.
    async fn deliver(
        &self,
        _row: &SessionRow,
        _prompt: &str,
        _handover: i64,
    ) -> Result<(), String> {
        Ok(())
    }
}

/// [`Spawn`] through `service::sessions::new_session`.
pub struct LiveSpawn {
    pub store: Arc<Mutex<Store>>,
    pub ssh: Arc<SshClient>,
    pub reg: Arc<CancellationRegistry>,
}

#[async_trait::async_trait]
impl Spawn for LiveSpawn {
    async fn spawn(&self, args: NewSessionArgs) -> Result<SessionRow, IpcError> {
        crate::service::sessions::new_session(args, &self.store, &self.ssh, &self.reg).await
    }
    fn panes(&self) -> Option<Arc<dyn PaneReader>> {
        Some(Arc::new(TmuxPanes {
            ssh: Arc::clone(&self.ssh),
        }))
    }
    fn tools(&self) -> Option<Arc<dyn super::work_steps::ToolReader>> {
        Some(Arc::new(super::work_steps::TranscriptTools {
            store: Arc::clone(&self.store),
            ssh: Arc::clone(&self.ssh),
        }))
    }
    fn replies(&self) -> Option<Arc<dyn super::memory::ReplyReader>> {
        Some(Arc::new(super::memory::TranscriptReplies {
            store: Arc::clone(&self.store),
            ssh: Arc::clone(&self.ssh),
        }))
    }
    async fn stop_turn(&self, host_alias: &str, tmux_name: &str) -> Result<(), IpcError> {
        crate::service::sessions::send_keys(
            host_alias,
            tmux_name,
            crate::tmux::NamedKey::Escape,
            &self.store,
            &self.ssh,
        )
        .await
    }
    async fn close(&self, host_alias: &str, tmux_name: &str) -> Result<(), IpcError> {
        crate::service::sessions::kill_session(
            crate::service::sessions::KillSessionArgs {
                host_alias: host_alias.to_string(),
                name: tmux_name.to_string(),
                force: false,
            },
            &self.store,
            &self.ssh,
        )
        .await
        .map(|_| ())
    }
    async fn deliver(&self, row: &SessionRow, prompt: &str, handover: i64) -> Result<(), String> {
        crate::service::sessions::seed::seed_routine(&self.store, &self.ssh, row, prompt, handover)
            .await
    }
}

/// What the scheduler needs.
#[derive(Clone)]
pub struct Deps {
    pub store: Arc<Mutex<Store>>,
    pub spawn: Arc<dyn Spawn>,
}

impl Deps {
    /// The production dependencies: runs start through the real start path.
    pub fn live(
        store: Arc<Mutex<Store>>,
        ssh: Arc<SshClient>,
        reg: Arc<CancellationRegistry>,
    ) -> Self {
        let spawn = Arc::new(LiveSpawn {
            store: Arc::clone(&store),
            ssh,
            reg,
        });
        Deps { store, spawn }
    }
}

/// The session a run of `r` starts on `host`.
fn session_args(
    r: &RoutineRow,
    host: &str,
    login: Option<&str>,
    owner: Option<i64>,
) -> NewSessionArgs {
    NewSessionArgs {
        host_alias: host.to_string(),
        project_id: r.project_id,
        worktree_id: None,
        name: String::new(),
        call_id: None,
        new_worktree: None,
        base_branch: None,
        kind: None,
        start_command: None,
        friendly_name: crate::validate::friendly_name(&r.name)
            .is_ok()
            .then(|| r.name.clone()),
        resume_claude_session_id: None,
        model: None,
        effort: None,
        profile: login.map(str::to_string).or_else(|| r.profile.clone()),
        agent: None,
        origin: Some(SessionOrigin::routine(r.id)),
        over_limit_ok: false,
        owner_person_id: owner,
        start_token: None,
        env: None,
    }
}

/// Fire `r` once: record why it does not start (overlap, day budget), or
/// start its session, queue its prompt and record the run `running`. A
/// spawn that fails records the run `failed` and answers it, not an error:
/// the run is what a person reads.
pub async fn fire(
    deps: &Deps,
    r: &RoutineRow,
    trigger: &str,
    trigger_ref: Option<&str>,
    scheduled_for: Option<i64>,
    now: i64,
) -> Result<RoutineRunRow, IpcError> {
    fire_with(deps, r, trigger, trigger_ref, scheduled_for, None, now).await
}

/// [`fire`], with a line on what fired it added under the prompt (a pull
/// request event names its PR, so the run knows which one).
pub async fn fire_with(
    deps: &Deps,
    r: &RoutineRow,
    trigger: &str,
    trigger_ref: Option<&str>,
    scheduled_for: Option<i64>,
    context: Option<&str>,
    now: i64,
) -> Result<RoutineRunRow, IpcError> {
    let (owner, _starting, plan, checks) = {
        let s = lock(&deps.store)?;
        let (host, note, login) = match plan(&s, r, now)? {
            Plan::Skip(why) => {
                return record_skip(&s, r, trigger, trigger_ref, scheduled_for, &why, now)
            }
            Plan::Start { host, note, login } => (host, note, login),
        };
        let checks = super::debug::fire_checks(&s, r, now).unwrap_or_default();
        // Its run row is written only once the session exists, so a second
        // fire while this one spawns (Run now during a scheduled fire, a
        // double click) would pass `routine_run_open` too: the claim is
        // taken under the same lock as the check (review r06 F1).
        let starting = match claim_start(&deps.store, r) {
            Some(c) => c,
            None => {
                let why = "its last run is still starting";
                return record_skip(&s, r, trigger, trigger_ref, scheduled_for, why, now);
            }
        };
        let owner = match r.owner_person_id {
            Some(p) => Some(p),
            None => s.personal_owner_id()?,
        };
        (owner, starting, (host, note, login), checks)
    };
    let (mut host, mut note, login) = plan;
    let mut steps = vec![trace::placement_step(r, &host, note.as_deref(), now)];
    let started = std::time::Instant::now();
    let mut spawned = deps
        .spawn
        .spawn(session_args(r, &host, login.as_deref(), owner))
        .await;
    steps.push(spawn_step(&host, &spawned, started, now));
    // The start failed on the routine's own host: its fallback takes the
    // run, once (G3.8).
    if let (Err(e), Some(fb)) = (&spawned, r.fallback_host.as_deref()) {
        if host == r.host_alias {
            note = Some(format!(
                "on {fb}: the start on {} failed ({})",
                r.host_alias, e.message
            ));
            // Held to the same account rules a planned fallback is.
            let fb_login = lock(&deps.store)
                .and_then(|s| fallback_login(&s, r, fb, now))
                .unwrap_or_else(|e| Err(format!("its logins could not be checked: {}", e.message)));
            match fb_login {
                Ok(login) => {
                    host = fb.to_string();
                    steps.push(trace::placement_step(r, &host, note.as_deref(), now));
                    let started = std::time::Instant::now();
                    spawned = deps
                        .spawn
                        .spawn(session_args(r, &host, login.as_deref(), owner))
                        .await;
                    steps.push(spawn_step(&host, &spawned, started, now));
                }
                Err(why) => {
                    if let Err(e) = &mut spawned {
                        e.message =
                            format!("{}; its fallback {fb} cannot take it: {why}", e.message);
                    }
                }
            }
        }
    }
    let s = lock(&deps.store)?;
    let mut typing = None;
    let (state, reason, code, session_id) = match spawned {
        Ok(row) => {
            let meta = serde_json::json!({ "routine_id": r.id, "source": "routine" }).to_string();
            let memory = super::memory::RunMemory::of(&s, r)
                .map(|m| super::memory::prompt_block(&m))
                .unwrap_or_else(|e| {
                    tracing::warn!(routine = r.id, error = %e.message, "[routines] notebooks not read for its run");
                    None
                });
            let seen = super::seen::prompt_block_for(&s, r).unwrap_or_else(|e| {
                tracing::warn!(routine = r.id, error = %e.message, "[routines] seen items not read for its run");
                None
            });
            let prompt = run_prompt(r, memory.as_deref(), seen.as_deref(), context);
            match s.enqueue_handover(row.id, &prompt, Some(&meta)) {
                Ok(handover) => {
                    steps.push(
                        Step::new(
                            now,
                            "prompt",
                            "prompt",
                            "hub",
                            "Prompt queued for its session",
                        )
                        .data(serde_json::json!({ "chars": prompt.chars().count() })),
                    );
                    let id = row.id;
                    typing = Some((row, prompt, handover));
                    ("running", note, None, Some(id))
                }
                Err(e) => (
                    "failed",
                    Some(format!("its prompt was not queued: {}", e.message)),
                    Some(E_PROMPT_NOT_QUEUED.to_string()),
                    Some(row.id),
                ),
            }
        }
        Err(e) => ("failed", Some(e.message), Some(e.code), None),
    };
    let run = s.insert_routine_run(&NewRoutineRun {
        routine_id: r.id,
        trigger,
        trigger_ref,
        state,
        reason: reason.as_deref(),
        session_id,
        scheduled_for,
        at: now,
        error_code: code.as_deref(),
        host_alias: Some(&host),
    })?;
    note_dropped_retry(&s, r, &run, now);
    let mut trace_steps = trace::opening(r, &run, &checks, None, now);
    trace_steps.append(&mut steps);
    trace::write(&s, &run, trace_steps);
    let started = format!("started on {host}");
    decide(
        &s,
        r,
        Decision {
            trigger,
            verdict: if state == "failed" { "failed" } else { "fired" },
            reason: Some(reason.as_deref().unwrap_or(&started)),
            trigger_ref,
            session_id,
            run_id: Some(run.id),
            ..Decision::default()
        },
        now,
    );
    // A fresh session takes no turn until something is typed into it: the
    // queued prompt alone sat there unread. Typed in the background (the
    // REPL takes seconds, a trust dialog waits for a person); a run whose
    // prompt could not be typed fails, so it shows and `retry_once` can
    // take it, rather than staying `running` for six quiet hours.
    if let Some((row, prompt, handover)) = typing {
        let store = Arc::clone(&deps.store);
        let spawn = Arc::clone(&deps.spawn);
        let run_id = run.id;
        crate::rt::spawn(async move {
            let started = std::time::Instant::now();
            let delivered = spawn.deliver(&row, &prompt, handover).await;
            let ms = started.elapsed().as_millis() as i64;
            let now = crate::store::now_unix();
            let step = match &delivered {
                Ok(()) => Step::new(
                    now,
                    "prompt",
                    "prompt",
                    "hub",
                    "Prompt typed into the session",
                ),
                Err(why) => Step::new(
                    now,
                    "prompt",
                    "error",
                    "hub",
                    format!("Its prompt was not delivered: {why}"),
                ),
            };
            if let Ok(s) = lock(&store) {
                trace::write_one(&s, run_id, step.ms(ms));
            }
            if let Err(why) = delivered {
                undelivered(&store, run_id, &why, now, Some(handover));
            }
        });
    }
    Ok(run)
}

/// The trace step of one start of a run's session on `host`.
fn spawn_step(
    host: &str,
    spawned: &Result<SessionRow, IpcError>,
    started: std::time::Instant,
    now: i64,
) -> Step {
    let ms = started.elapsed().as_millis() as i64;
    let result = spawned
        .as_ref()
        .map(|row| row.id)
        .map_err(|e| e.message.as_str());
    trace::spawn_step(host, result, ms, now)
}

/// Fail run `run_id` whose prompt was not typed, unless it has already
/// closed. Its queued `handover` is retired with it: left queued, the next
/// prompt a person typed into the session (its fix is "Open its session")
/// carried the routine's prompt along, and the work ran a second time
/// beside `retry_once`'s fresh run.
pub(super) fn undelivered(
    store: &Mutex<Store>,
    run_id: i64,
    why: &str,
    now: i64,
    handover: Option<i64>,
) {
    let res = lock(store).and_then(|s| match s.get_routine_run(run_id)? {
        Some(run) if run.state == "running" => {
            fail(
                &s,
                run.id,
                E_PROMPT_NOT_DELIVERED,
                &format!("its prompt was not delivered: {why}"),
                run.cost_micros,
                now,
            )?;
            if let Some(id) = handover {
                s.mark_handovers_delivered(&[id], None)?;
            }
            Ok(())
        }
        _ => Ok(()),
    });
    if let Err(e) = res {
        tracing::warn!(run = run_id, error = %e.message, "[routines] failing an undelivered run failed");
    }
}

/// The prompt a run of `r` queues: its own, the autonomy line (G3.8), its
/// notebooks (`memory`, migration 204, [`super::memory::prompt_block`]),
/// the items it was shown (`seen`, migration 212,
/// [`super::seen::prompt_block`]) and the line on what fired it, each
/// block after a blank line.
pub(super) fn run_prompt(
    r: &RoutineRow,
    memory: Option<&str>,
    seen: Option<&str>,
    context: Option<&str>,
) -> String {
    let mut prompt = r.prompt.clone();
    for line in [super::autonomy_line(r.autonomy), memory, seen, context]
        .into_iter()
        .flatten()
    {
        prompt.push_str("\n\n");
        prompt.push_str(line);
    }
    prompt
}

/// The `overlap: skip` routines whose run is between its check and its row.
static STARTING: crate::rt::KeySet = std::sync::Mutex::new(None);

/// A skip routine's claim on starting its one run, or `None` when another
/// fire of it is already starting. A routine whose runs may overlap claims
/// nothing.
fn claim_start(store: &Arc<Mutex<Store>>, r: &RoutineRow) -> Option<Option<crate::rt::KeyedClaim>> {
    if r.overlap != "skip" {
        return Some(None);
    }
    crate::rt::claim(&STARTING, Arc::as_ptr(store) as usize, r.id.to_string()).map(Some)
}

/// Whether `r` starts a run now, and where.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Plan {
    /// It does not, in words.
    Skip(String),
    /// On `host`: its own, or its fallback with `note` saying why. `login`
    /// is the profile the run takes instead of the routine's own: its
    /// host's own login was past the line and another login there was not
    /// (hardening 2026-11-03); `None` = the routine's own.
    Start {
        host: String,
        note: Option<String>,
        login: Option<String>,
    },
}

/// Where a run of `r` starts now, if it does. It does not when its last
/// run is still open (overlap `skip`), its runs spent its day budget, the
/// fleet's routines spent `automation.daily_budget`, or its login is past
/// the line and no fallback host can take it. Its own
/// host, unless that host is unreachable or its login is past
/// `accounts.pause_at` and its fallback host is neither (G3.8); the
/// fallback bills the same profile there. A routine that names no login
/// (its host's own) whose host's login is past the line first takes the
/// login on the same host with the most headroom, as a ticket start does
/// (`account_limits::login_with_headroom_for`); a routine that names its login
/// keeps it. A login on an account the project forbids gives way the same
/// way, and a routine that names one skips; a fallback host's is tested the
/// same way. A host the last probe could not
/// reach, with no fallback that can, is tried anyway: the probe may be
/// stale, and a failed start says why.
pub(super) fn plan(s: &Store, r: &RoutineRow, now: i64) -> Result<Plan, IpcError> {
    // A disabled person's routine starts nothing (review R6):
    // `disable_person` pauses it, and this holds for one turned on since.
    if let Some(owner) = r.owner_person_id {
        if s.get_person(owner)?
            .is_some_and(|p| p.disabled_at.is_some())
        {
            return Ok(Plan::Skip(
                crate::store::PAUSED_OWNER_DISABLED
                    .trim_start_matches("paused: ")
                    .into(),
            ));
        }
    }
    if r.overlap == "skip" && s.routine_run_open(r.id)? {
        return Ok(Plan::Skip("its last run is still going".into()));
    }
    if let Some(budget) = r.budget_day_micros {
        let since = super::cron::local_day_start_in(now, r.time_zone.as_deref(), r.utc_offset_min);
        let spent = s.routine_cost_since(r.id, since)?;
        if spent >= budget {
            return Ok(Plan::Skip(format!(
                "its runs spent {} of today's {}",
                usd(spent),
                usd(budget)
            )));
        }
    }
    let fleet = super::fleet_budget(s, now)?;
    if let Some(budget) = fleet.budget_micros {
        if fleet.spent_micros >= budget {
            return Ok(Plan::Skip(format!(
                "the fleet's routines spent {} of today's {} (automation.daily_budget)",
                usd(fleet.spent_micros),
                usd(budget)
            )));
        }
    }
    // Account-aware automation (redesign 8.7): a run on an account past
    // `accounts.pause_at` would stall at the limit, so the routine skips it
    // and fires again at its next time, unless its fallback can take it.
    let profile = r.profile.as_deref();
    let over = crate::service::account_limits::over_limit(s, &r.host_alias, profile, now)?;
    let reachable = |h: &str| -> Result<bool, IpcError> {
        Ok(s.get_host_row(h)?.is_some_and(|row| row.reachable))
    };
    let down = !reachable(&r.host_alias)?;
    // An account the routine's project forbids (`project_accounts`): a
    // routine on its host's own login moves to the allowed login there with
    // the most headroom under the line and within its daily limit
    // ([`freer_login_for_run`], as past the line below: a spent one would
    // stall the run); one that names its login, or finds none, skips and
    // says why (its start would be refused). A fallback host is for a host
    // that cannot run it, not for a rule that forbids it.
    let forbidden = if down {
        None
    } else {
        crate::service::project_accounts::forbidden_reason(
            s,
            Some(r.project_id),
            &r.host_alias,
            profile,
            now,
        )?
    };
    if forbidden.is_some() && profile.is_none() {
        let own = crate::service::account_limits::login_account(s, &r.host_alias, None, now)?;
        if let Some(own) = own {
            if let Some(l) =
                freer_login_for_run(s, r.project_id, &r.host_alias, &own.login.account_uuid, now)?
            {
                return Ok(Plan::Start {
                    host: r.host_alias.clone(),
                    note: Some(format!(
                        "under profile {l}: the project forbids the account of {}'s own login",
                        r.host_alias
                    )),
                    login: Some(l),
                });
            }
        }
    }
    if let Some(why) = forbidden {
        return Ok(Plan::Skip(why));
    }
    // A login fleet knows is signed out answers a run with `/login` (review
    // w02-6): like one past the line, the fallback takes it, else it skips.
    let signed_out = crate::service::login_health::signed_out_reason(s, &r.host_alias, profile)?;
    if over.is_none() && signed_out.is_none() && !down {
        return Ok(Plan::Start {
            host: r.host_alias.clone(),
            note: None,
            login: None,
        });
    }
    // The host's own login past the line, on a routine that named none:
    // another login on the same host with room takes the run.
    if let (Some(o), None, false) = (&over, profile, down) {
        if let Some(l) =
            freer_login_for_run(s, r.project_id, &r.host_alias, &o.login.account_uuid, now)?
        {
            return Ok(Plan::Start {
                host: r.host_alias.clone(),
                note: Some(format!("under profile {l}: {}", o.state())),
                login: Some(l),
            });
        }
    }
    let why = match (&over, &signed_out) {
        (Some(o), _) => Some(o.reason()),
        (None, Some(why)) => Some(why.clone()),
        (None, None) => None,
    };
    let mut fb_refused = None;
    if let Some(fb) = r.fallback_host.as_deref() {
        if reachable(fb)? {
            match fallback_login(s, r, fb, now)? {
                Ok(login) => {
                    let why = why
                        .clone()
                        .unwrap_or_else(|| format!("{} was unreachable", r.host_alias));
                    // A profile the run takes instead of its own is named.
                    let note = match login.as_deref() {
                        Some(l) if !l.is_empty() && Some(l) != r.profile.as_deref() => {
                            format!("on {fb} under profile {l}: {why}")
                        }
                        _ => format!("on {fb}: {why}"),
                    };
                    return Ok(Plan::Start {
                        host: fb.to_string(),
                        note: Some(note),
                        login,
                    });
                }
                Err(refused) => {
                    fb_refused = Some(format!("; its fallback {fb} cannot take it: {refused}"))
                }
            }
        }
    }
    Ok(match why {
        Some(why) => Plan::Skip(format!("{why}{}", fb_refused.unwrap_or_default())),
        None => Plan::Start {
            host: r.host_alias.clone(),
            note: None,
            login: None,
        },
    })
}

/// The login a run of `r` takes on its fallback host `fb`, held to the
/// account rules there (`service::run_login`: an account the project
/// forbids, a spent daily limit, a signed-out login) and to
/// `accounts.pause_at`; `Ok(None)` is the routine's own, `Ok(Some(""))` the
/// fallback host's own login. `Err` says why `fb` cannot take it.
///
/// A routine that names its login keeps its ACCOUNT, as a moved session
/// does (`move_session::target_login`): the login on `fb` signed in to the
/// account its profile is on at home (the same name first, then the host's
/// own, then any profile), never an empty profile that asks for `/login`
/// nor another account it did not choose. One on the host's own login takes
/// the fallback's own login, or the profile there with the most headroom
/// when that one may not take it.
fn fallback_login(
    s: &Store,
    r: &RoutineRow,
    fb: &str,
    now: i64,
) -> Result<Result<Option<String>, String>, IpcError> {
    use crate::service::account_limits::{login_account, over_limit};
    // Why the login `p` on `fb` may not take the run, if it may not.
    let refused = |p: Option<&str>| -> Result<Option<String>, IpcError> {
        if let Some(st) = crate::service::run_login::stop(s, Some(r.project_id), fb, p, now)? {
            return Ok(Some(st.reason()));
        }
        Ok(over_limit(s, fb, p, now)?.map(|o| o.reason()))
    };
    let Some(profile) = r.profile.as_deref() else {
        let Some(why) = refused(None)? else {
            return Ok(Ok(None));
        };
        if let Some(own) = login_account(s, fb, None, now)? {
            if let Some(l) = freer_login_for_run(s, r.project_id, fb, &own.login.account_uuid, now)?
            {
                return Ok(Ok(Some(l)));
            }
        }
        return Ok(Err(why));
    };
    let Some(host) = s.get_host_row(fb)? else {
        return Ok(Err(format!("{fb} is not a known host")));
    };
    let account =
        login_account(s, &r.host_alias, Some(profile), now)?.map(|a| a.login.account_uuid);
    let names = std::iter::once(Some(profile.to_string()))
        .chain(std::iter::once(None))
        .chain(
            host.claude_profiles
                .iter()
                .flatten()
                .map(|p| Some(p.name.clone())),
        );
    let mut last = None;
    for name in names {
        let on = login_account(s, fb, name.as_deref(), now)?.map(|a| a.login.account_uuid);
        let same = match &account {
            Some(a) => on.as_ref() == Some(a),
            // Its account is not known at home: the same name, signed in
            // to a known account there.
            None => name.as_deref() == Some(profile) && on.is_some(),
        };
        if !same {
            continue;
        }
        match refused(name.as_deref())? {
            Some(why) => last = Some(why),
            None => {
                return Ok(Ok(Some(name.unwrap_or_default())));
            }
        }
    }
    Ok(Err(last.unwrap_or_else(|| {
        format!("profile {profile} is not signed in on {fb}")
    })))
}

/// The profile on `host` a run moves to off its host's own login (on
/// `not_account`; `""` for none, off a forbidden one):
/// [`crate::service::account_limits::freer_login_for`] (signed in, under the
/// line, never on an account the project forbids), a profile, and not past
/// its account's daily spend limit (an unreadable spend is not known to be
/// under it).
fn freer_login_for_run(
    s: &Store,
    project_id: i64,
    host: &str,
    not_account: &str,
    now: i64,
) -> Result<Option<String>, IpcError> {
    let Some(l) = crate::service::account_limits::freer_login_for(
        s,
        Some(project_id),
        host,
        not_account,
        now,
    )?
    else {
        return Ok(None);
    };
    let daily_hit = crate::service::account_limits::daily_limit_hit(s, &l.account_uuid, now)
        .map_or(true, |h| h.is_some());
    Ok(l.profile.filter(|_| !daily_hit))
}

/// Close a run and record what its own facts say it came to (step 8.10).
/// A failed close records `code`, why it failed (G3.8), for its trace.
fn close(
    s: &Store,
    id: i64,
    state: &str,
    reason: Option<&str>,
    code: Option<&str>,
    cost_micros: i64,
    now: i64,
) -> Result<(), IpcError> {
    s.finish_routine_run(id, state, reason, cost_micros, now)?;
    trace::write_one(
        s,
        id,
        trace::settle_step(state, reason, code, cost_micros, now),
    );
    super::outcome::on_close(s, id, now)
}

/// A session is being killed: close each open run it is the session of as
/// `E_RUN_KILLED` (review w27-1), before the kill ghosts and reaps its row.
/// Settled later, the run read as a lost or removed session, a fault that
/// `retry_once` started again. Best-effort: logged, never refused.
pub(crate) fn on_session_killed(s: &Store, session_id: i64, now: i64) {
    let runs = match s.running_routine_runs() {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(session_id, error = %e.message, "[routines] reading open runs on a kill failed");
            return;
        }
    };
    for run in runs.iter().filter(|r| r.session_id == Some(session_id)) {
        let cost = match super::run_session(s, run) {
            Ok(Some(row)) => row.usage.usage_cost_micros,
            Ok(None) => continue,
            Err(_) => run.cost_micros,
        };
        // Its turn had finished, and the run only waited for its cost
        // read: it did its work, and closes done (review w43-3).
        if s.first_session_event_at(session_id, "turn_done")
            .ok()
            .flatten()
            .is_some()
        {
            if let Err(e) = close(s, run.id, "done", None, None, cost, now) {
                tracing::warn!(run = run.id, error = %e.message, "[routines] closing a killed run failed");
            }
            continue;
        }
        if let Err(e) = fail(s, run.id, E_RUN_KILLED, "its session was killed", cost, now) {
            tracing::warn!(run = run.id, error = %e.message, "[routines] closing a killed run failed");
        }
    }
}

/// [`close`] a run failed, with its error code.
fn fail(
    s: &Store,
    id: i64,
    code: &str,
    reason: &str,
    cost_micros: i64,
    now: i64,
) -> Result<(), IpcError> {
    s.set_routine_run_error_code(id, code)?;
    close(s, id, "failed", Some(reason), Some(code), cost_micros, now)
}

/// Whether a run whose turn finished at `ended` still waits for a usage
/// pass to read that turn: usage is collected, the session can be read (it
/// has a Claude id and is not lost), no pass has written its cost since the
/// turn ended, and the wait is under two usage intervals and a tick. A pass
/// that finds nothing new writes nothing, so the bound closes that run.
fn cost_pending(s: &Store, row: &SessionRow, ended: i64, now: i64) -> bool {
    use crate::service::settings;
    let interval = settings::get_secs(s, settings::USAGE_INTERVAL_SECS);
    let readable = settings::get_bool(s, settings::USAGE_ENABLED)
        && interval > 0
        && row.claude_session_id.is_some()
        && row.lost_at.is_none();
    let read_since = row.usage.usage_updated_at.is_some_and(|u| u >= ended);
    let bound = 2 * i64::try_from(interval).unwrap_or(i64::MAX / 4) + TICK_EVERY.as_secs() as i64;
    readable && !read_since && now - ended < bound
}

/// A turn to stop: a run past its budget or time cap (G3.8), `(host, tmux name)`.
pub type StopTurn = (String, String);

/// How a time cap reads: "20 min", "2 h", "1 h 30 min".
pub(super) fn cap_words(secs: i64) -> String {
    let m = secs / 60;
    match (m / 60, m % 60) {
        (0, m) => format!("{m} min"),
        (h, 0) => format!("{h} h"),
        (h, m) => format!("{h} h {m} min"),
    }
}

/// Close the open runs whose session finished a turn, failed, went away or
/// went quiet for [`RUN_STALE_SECS`]; refresh the others' cost, fail one
/// past its run budget and pause its routine, and fail one past its time
/// cap. Adds the turns to stop to `stop`: the runs failed past their
/// budget or time cap (G3.8). Each run is settled on its own, so one that
/// fails to settle neither keeps the others open nor loses their stops;
/// the first error is answered.
pub fn settle(s: &Store, now: i64, stop: &mut Vec<StopTurn>) -> Result<(), IpcError> {
    let mut first = Ok(());
    for run in s.running_routine_runs()? {
        if let Err(e) = settle_run(s, &run, now, stop) {
            tracing::warn!(run = run.id, error = %e.message, "[routines] settling a run failed");
            if first.is_ok() {
                first = Err(e);
            }
        }
    }
    first
}

fn settle_run(
    s: &Store,
    run: &RoutineRunRow,
    now: i64,
    stop: &mut Vec<StopTurn>,
) -> Result<(), IpcError> {
    if run.session_id.is_none() {
        return fail(s, run.id, E_NO_SESSION, "it started no session", 0, now);
    }
    // Its own session only: an id whose row was deleted goes to the next
    // session started, whose cost and turns are not the run's.
    let Some(row) = super::run_session(s, run)? else {
        return fail(
            s,
            run.id,
            E_SESSION_REMOVED,
            "its session was removed before its turn finished",
            run.cost_micros,
            now,
        );
    };
    let sid = row.id;
    let cost = row.usage.usage_cost_micros;
    let routine = s.get_routine(run.routine_id)?;
    let over_budget = |cost: i64| {
        routine
            .as_ref()
            .and_then(|r| r.budget_run_micros)
            .filter(|b| cost >= *b)
    };
    if let Some(ended) = s.first_session_event_at(sid, "turn_done")? {
        // Its turn is over, but the session's cost moves only on a usage
        // pass: closed now, the run would keep what the last pass read
        // before its turn ended. It waits for a pass after the turn, a
        // bounded while, and the run's budget is checked on what that read.
        let waiting = cost_pending(s, &row, ended, now);
        if let Some(budget) = over_budget(cost) {
            let why = format!(
                "its session spent {} of the run's {}",
                usd(cost),
                usd(budget)
            );
            fail(s, run.id, E_RUN_BUDGET, &why, cost, now)?;
            s.set_routine_enabled(
                run.routine_id,
                false,
                Some(&format!("paused: a run went over its budget ({why})")),
                None,
            )?;
            // Its turn is over: nothing to stop.
        } else if !waiting {
            close(s, run.id, "done", None, None, cost, now)?;
        } else if cost != run.cost_micros {
            s.set_routine_run_cost(run.id, cost)?;
        }
    } else if s.session_event_since(sid, "stop_failure", 0)? {
        let detail = s
            .newest_session_event_of(sid, &["stop_failure"])?
            .and_then(|e| e.detail);
        let why = match detail.as_deref() {
            Some(d) => format!("its turn ended in an error: {d}"),
            None => "its turn ended in an error".to_string(),
        };
        fail(s, run.id, turn_code(detail.as_deref()), &why, cost, now)?;
    } else if row.lost_at.is_some() {
        fail(s, run.id, E_SESSION_LOST, "its session was lost", cost, now)?;
    } else if let Some(budget) = over_budget(cost) {
        let why = format!(
            "its session spent {} of the run's {}",
            usd(cost),
            usd(budget)
        );
        fail(s, run.id, E_RUN_BUDGET, &why, cost, now)?;
        s.set_routine_enabled(
            run.routine_id,
            false,
            Some(&format!("paused: a run went over its budget ({why})")),
            None,
        )?;
        // Its session would go on spending past the budget.
        stop.push((row.host_alias.clone(), row.tmux_name.clone()));
    } else if let Some(cap) = routine
        .as_ref()
        .and_then(|r| r.run_max_secs)
        .filter(|c| now - run.started_at > *c)
    {
        let why = format!(
            "it ran past its {} time cap; its turn was stopped",
            cap_words(cap)
        );
        fail(s, run.id, E_RUN_TIME_CAP, &why, cost, now)?;
        stop.push((row.host_alias.clone(), row.tmux_name.clone()));
    } else if let Some(untyped) = (now - run.started_at > PROMPT_DELIVERY_SECS)
        .then(|| s.undelivered_handovers(sid))
        .transpose()?
        .map(|w| w.iter().map(|h| h.id).collect::<Vec<_>>())
        .filter(|ids| !ids.is_empty())
    {
        fail(
            s,
            run.id,
            E_PROMPT_NOT_DELIVERED,
            "its prompt was never typed into its session (the hub restarted while it was being typed?)",
            cost,
            now,
        )?;
        // Retired with the run, as `undelivered` does: after it, so a
        // run that failed to close keeps them for the next pass.
        s.mark_handovers_delivered(&untyped, None)?;
    } else if now - run.started_at > RUN_STALE_SECS && session_waits_for_person(&row) {
        // Review w85-1: a Claude at a permission prompt or a form moves
        // only once a person answers, so it is no second Claude in the
        // checkout (w06-3) and its turn is NOT stopped: Escape would
        // decline the question the person can still answer.
        fail(
            s,
            run.id,
            E_RUN_WAITING,
            "it has waited for a person's answer for over 6 hours; its question is still open",
            cost,
            now,
        )?;
    } else if now - run.started_at > RUN_STALE_SECS
        && (now - run.started_at > RUN_STALE_HARD_SECS
            || !session_working(&row, s.session_reconciled_at(sid)?, now))
    {
        // The 24 h bound has its own code (review w27-5): a Claude still at
        // its turn would loop the same way in a retry.
        let (code, why) = if now - run.started_at > RUN_STALE_HARD_SECS {
            (
                E_RUN_STALE_HARD,
                "it was still at its turn after 24 hours; its turn was stopped",
            )
        } else {
            (E_RUN_STALE, "no turn finished in 6 hours")
        };
        fail(s, run.id, code, why, cost, now)?;
        // w06-3: closed, the run no longer holds `overlap: skip` off its
        // checkout, so its session must not go on in it either.
        stop.push((row.host_alias.clone(), row.tmux_name.clone()));
    } else if cost != run.cost_micros {
        s.set_routine_run_cost(run.id, cost)?;
    }
    Ok(())
}

/// Whether `row`'s Claude is stopped at a question only a person answers:
/// a permission or elicitation dialog (`blocked`) or a pending form.
fn session_waits_for_person(row: &crate::store::SessionRow) -> bool {
    row.claude_status.as_deref() == Some("blocked") || row.pending_form.is_some()
}

/// Whether `row`'s Claude reads as still at its turn: a run past
/// [`RUN_STALE_SECS`] whose session is working stays open (w06-3), so the
/// next fire's `overlap: skip` still sees it. Only on a status a reconcile
/// pass confirmed in the last [`RUN_WORKING_FRESH_SECS`] (`reconciled_at`):
/// an unreachable host's rows keep their last status (review 23b w02-1).
fn session_working(row: &crate::store::SessionRow, reconciled_at: Option<i64>, now: i64) -> bool {
    row.claude_status.as_deref() == Some("working")
        && row.idle_since.is_none()
        && reconciled_at.is_some_and(|t| t > now - RUN_WORKING_FRESH_SECS)
}

/// Start each failed run of a `retry_once` routine again, once (G3.8): the
/// run's own trigger, `trigger_ref` `retry:<run id>`. Only while automation
/// runs (the caller is past Pause all's gate).
async fn retry_failed(deps: &Deps, now: i64) -> Result<(), IpcError> {
    let runs = lock(&deps.store)?
        .routine_runs_to_retry(now - RETRY_WITHIN_SECS, now - RATE_LIMIT_RETRY_WITHIN_SECS)?;
    for run in runs {
        // Under the routine's lease, like a fire, and only while the failed
        // run is still its newest: the other process on this store may have
        // retried it since the list was read.
        let r = {
            let s = lock(&deps.store)?;
            if !s.take_routine_lease(run.routine_id, crate::service::tick::lease_clock(now))? {
                continue;
            }
            // Skips ran nothing: past them (review w85-6), except this
            // run's own retry skipped.
            // One query with the list's own predicate, not a window of
            // recent runs: fifty skips hid the failed run for good (w08-5).
            let newest = s.newest_routine_run_past_skips(run.routine_id, Some(run.id), None)?;
            match s.get_routine(run.routine_id)? {
                Some(r) if newest.is_some_and(|n| n.id == run.id) => r,
                _ => {
                    s.release_routine_lease(run.routine_id)?;
                    continue;
                }
            }
        };
        let res = retry_one(deps, &r, &run, now).await;
        lock(&deps.store)?.release_routine_lease(r.id)?;
        res?;
    }
    Ok(())
}

/// Retry failed run `run` of `r`, unless it waits out a rate limit.
async fn retry_one(
    deps: &Deps,
    r: &RoutineRow,
    run: &RoutineRunRow,
    now: i64,
) -> Result<(), IpcError> {
    // A run that ended at a rate limit is retried once the limit lifts,
    // not into it (Control review F16).
    let waits = {
        let s = lock(&deps.store)?;
        let waits = super::backoff::retry_waits(&s, r, run, now);
        if waits {
            note_retry_waits(&s, r, run, now)?;
        }
        waits
    };
    if waits {
        return Ok(());
    }
    let reference = format!("retry:{}", run.id);
    // An event run's retry says what started it, as its first run did.
    let context = context_of_ref(&*lock(&deps.store)?, run.trigger_ref.as_deref());
    let retry = fire_with(
        deps,
        r,
        &run.trigger,
        Some(&reference),
        run.scheduled_for,
        context.as_deref(),
        now,
    )
    .await?;
    let s = lock(&deps.store)?;
    trace::write_one(
        &s,
        run.id,
        Step::new(
            now,
            "outcome",
            "retry",
            "scheduler",
            format!("Retried as run #{}", retry.id),
        )
        .data(serde_json::json!({ "retry_run_id": retry.id, "retry_state": retry.state })),
    );
    Ok(())
}

/// Say once, in the routine's trace, that the retry of `run` waits for its
/// account's limit to lift: a held retry left no trace, and the run showed
/// Failed with nothing pending (review w06-13).
fn note_retry_waits(
    s: &Store,
    r: &RoutineRow,
    run: &RoutineRunRow,
    now: i64,
) -> Result<(), IpcError> {
    let noted = s
        .routine_decisions(r.id, crate::store::ROUTINE_DECISIONS_KEPT)?
        .iter()
        .any(|d| d.run_id == Some(run.id) && d.verdict == "skipped");
    if !noted {
        decide(
            s,
            r,
            Decision {
                trigger: "retry",
                verdict: "skipped",
                reason: Some(&format!(
                    "retry of run #{} waits: its account is over its limit",
                    run.id
                )),
                run_id: Some(run.id),
                ..Decision::default()
            },
            now,
        );
    }
    Ok(())
}

/// A run `new` just recorded ends the wait of a `retry_once` retry held at
/// a rate limit: only the newest failed run is retried. Say so in the
/// trace, or the pending retry vanished with no row saying why (review
/// w06-13). The retry itself (`retry:<id>`) is not a run that ran since.
pub(super) fn note_dropped_retry(s: &Store, r: &RoutineRow, new: &RoutineRunRow, now: i64) {
    if !r.retry_once {
        return;
    }
    // Past skips, which ran nothing (review w85-6), however many (w08-5).
    let Ok(Some(prev)) = s.newest_routine_run_past_skips(r.id, None, Some(new.id)) else {
        return;
    };
    let held = prev.state == "failed"
        && prev.id < new.id
        && prev.error_code.as_deref() == Some(super::fix::E_TURN_RATE_LIMIT)
        && !prev
            .trigger_ref
            .as_deref()
            .is_some_and(|t| t.starts_with("retry:"))
        && prev.started_at >= now - RATE_LIMIT_RETRY_WITHIN_SECS
        && new.trigger_ref.as_deref() != Some(&*format!("retry:{}", prev.id));
    if held {
        decide(
            s,
            r,
            Decision {
                trigger: "retry",
                verdict: "dropped",
                reason: Some(&format!(
                    "retry of run #{} dropped: run #{} ran since",
                    prev.id, new.id
                )),
                run_id: Some(prev.id),
                ..Decision::default()
            },
            now,
        );
    }
}

/// Whether an event on session `sid` may fire `r`: a session its owner
/// owns, never one a routine started. `Err` says why not, in words.
fn event_fires(s: &Store, r: &RoutineRow, sid: i64) -> Result<Result<(), String>, IpcError> {
    let Some(row) = s.get_session_by_id(sid)? else {
        return Ok(Err(format!("session {sid} is gone")));
    };
    if row.origin.as_deref() == Some("routine") {
        return Ok(Err(format!(
            "a routine started session {sid}; routines never fire on each other"
        )));
    }
    Ok(match (row.owner_person_id, r.owner_person_id) {
        (Some(session_owner), Some(owner)) if session_owner == owner => Ok(()),
        (Some(_), Some(_)) => Err(format!(
            "session {sid} is someone else's, not the routine owner's"
        )),
        // An unowned routine exists only on a hub with no people, where
        // every session is the hub's own.
        (_, None) => {
            if s.personal_owner_id()?.is_none() {
                Ok(())
            } else {
                Err("an unowned routine fires only on a hub with no people".into())
            }
        }
        (None, Some(_)) => Err(format!("session {sid} has no owner")),
    })
}

/// One event that may fire an event routine: the run's `trigger_ref`, the
/// subject its rate counts (`pr:<id>:` or `session:<id>:`), and the line
/// added under its prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct EventFire {
    pub reference: String,
    pub subject: String,
    pub context: Option<String>,
}

/// What a pull request event says, for the line under the prompt.
fn pr_event_words(kind: &str, pr: &crate::store::PullRequestRow) -> String {
    match kind {
        crate::store::PR_EVENT_REVIEW => match pr.review_decision.as_deref() {
            Some("CHANGES_REQUESTED") => "got a review asking for changes".into(),
            _ => "was approved".into(),
        },
        crate::store::PR_EVENT_CI_FAILED => "has failing checks".into(),
        crate::store::PR_EVENT_CI_PASSED => "has its checks passing".into(),
        crate::store::PR_EVENT_MERGED => "was merged".into(),
        crate::store::PR_EVENT_OPENED => "was opened".into(),
        other => other.replace('_', " "),
    }
}

/// The line under a pull request event's prompt.
fn pr_context(kind: &str, pr: &crate::store::PullRequestRow) -> String {
    format!(
        "Started because pull request {} {}.",
        pr.url,
        pr_event_words(kind, pr)
    )
}

/// The line under a fleet event's prompt.
fn fleet_context(e: &FleetEventRow) -> String {
    format!(
        "Started because {}.",
        e.detail.as_deref().unwrap_or(&e.kind.replace('_', " "))
    )
}

/// The longest event detail quoted in a session event's line.
const DETAIL_MAX_CHARS: usize = 200;

/// What a session event says about its session, for the line under the
/// prompt (review w06-1): "is stuck", "had its turn fail (rate_limit)".
fn session_event_words(kind: &str, detail: Option<&str>) -> String {
    use crate::service::{account_switch, auto_restore, move_session};
    let words = match kind {
        "turn_done" => "finished a turn",
        "stop_failure" => "had its turn fail",
        "stuck" => "is stuck",
        "lost" => "was lost",
        "task_done" => "finished its task",
        "task_failed" => "failed at its task",
        "session_restore_failed" => "was not restored after a reboot",
        "workspace_repair_failed" => "was left with a broken workspace",
        NEEDS_YOU | "notification" => "is waiting for you",
        auto_restore::EVENT_RESTORED => "was brought back automatically",
        auto_restore::EVENT_FAILED => "had an automatic restore attempt fail",
        account_switch::EVENT_SWITCHED => "was moved to another account",
        account_switch::EVENT_SWITCH_FAILED => "could not switch accounts",
        move_session::EVENT_MOVED => {
            // Its detail is the move's JSON: say where from and to.
            let v = detail.and_then(|d| serde_json::from_str::<serde_json::Value>(d).ok());
            let host = |k: &str| {
                v.as_ref()
                    .and_then(|v| v.get(k))
                    .and_then(|h| h.as_str())
                    .map(str::to_string)
            };
            return match (host("from_host"), host("to_host")) {
                (Some(from), Some(to)) => format!("was moved from {from} to {to}"),
                _ => "was moved to another host".into(),
            };
        }
        other => return other.replace('_', " "),
    };
    match detail
        .map(str::trim)
        .filter(|d| !d.is_empty() && !d.starts_with('{'))
    {
        Some(d) => {
            let d: String = d.chars().take(DETAIL_MAX_CHARS).collect();
            format!("{words} ({d})")
        }
        None => words.to_string(),
    }
}

/// The line under a session event's prompt: which session, on which host,
/// and what happened to it, so the run knows what it is for.
fn session_context(s: &Store, kind: &str, sid: i64, detail: Option<&str>) -> String {
    let words = session_event_words(kind, detail);
    match s.get_session_by_id(sid).ok().flatten() {
        Some(row) => format!(
            "Started because session #{sid} \"{}\" on {} {words}.",
            row.friendly_name.as_deref().unwrap_or(&row.tmux_name),
            row.host_alias
        ),
        None => format!("Started because session #{sid} {words}."),
    }
}

/// The line a retry of an event run adds under its prompt: the one its
/// first run had, rebuilt from that run's `trigger_ref` (review w06-2).
/// `None` for a run no event started, or an event since pruned.
pub(super) fn context_of_ref(s: &Store, reference: Option<&str>) -> Option<String> {
    let reference = reference?;
    if let Some(rest) = reference.strip_prefix("fleet:") {
        let id: i64 = rest.rsplit(':').next()?.parse().ok()?;
        return s
            .fleet_event_by_id(id)
            .ok()
            .flatten()
            .map(|e| fleet_context(&e));
    }
    if !(reference.starts_with("session:") || reference.starts_with("pr:")) {
        return None;
    }
    let eid: i64 = reference.rsplit(':').next()?.parse().ok()?;
    let (sid, kind, _, detail) = s.session_event_by_id(eid).ok().flatten()?;
    if PR_EVENTS.contains(&kind.as_str()) {
        let pr = s.pull_request_by_url(detail.as_deref()?).ok().flatten()?;
        return Some(pr_context(&kind, &pr));
    }
    Some(session_context(s, &kind, sid, detail.as_deref()))
}

/// Whether event `eid` of `kind` on session `sid` may fire `r`, and how.
/// A session event: [`event_fires`]. A pull request event (its detail is
/// the PR's URL): the PR passes the routine's repo filter, and is its
/// owner's ([`event_fires`] on the session that opened it) or, with
/// `event_author: anyone`, any PR seen on a host of the routine's org,
/// never one a routine's session opened. An unassigned routine has no org
/// to widen to: anyone is its owner's.
/// `Err` says why it may not, in words.
pub(super) fn event_fire(
    s: &Store,
    r: &RoutineRow,
    kind: &str,
    eid: i64,
    sid: i64,
    detail: Option<&str>,
) -> Result<Result<EventFire, String>, IpcError> {
    if !PR_EVENTS.contains(&kind) {
        let passes = event_fires(s, r, sid)?.and_then(|()| {
            let host = s
                .get_session_by_id(sid)
                .ok()
                .flatten()
                .map(|row| row.host_alias);
            host_passes(r, host.as_deref())
        });
        return Ok(passes.map(|()| EventFire {
            reference: format!("session:{sid}:{eid}"),
            subject: format!("session:{sid}:"),
            context: Some(session_context(s, kind, sid, detail)),
        }));
    }
    let Some(pr) = detail
        .map(|u| s.pull_request_by_url(u))
        .transpose()?
        .flatten()
    else {
        return Ok(Err(match detail {
            Some(u) => format!("no pull request is known at {u}"),
            None => "the event names no pull request".into(),
        }));
    };
    if let Some(f) = r.event_repo.as_deref() {
        if !repo_matches(f, pr.repo.as_deref()) {
            return Ok(Err(format!(
                "its repo {} is not {f}",
                pr.repo.as_deref().unwrap_or("(unknown)")
            )));
        }
    }
    if let Err(why) = host_passes(r, pr.host_alias.as_deref()) {
        return Ok(Err(why));
    }
    let anyone = r.event_author.as_deref() == Some("anyone") && r.org_id.is_some();
    let passes = if anyone {
        let in_org = match pr.host_alias.as_deref() {
            Some(h) => s.host_org(h)? == r.org_id,
            None => false,
        };
        let by_routine = s
            .get_session_by_id(sid)?
            .is_some_and(|row| row.origin.as_deref() == Some("routine"));
        if !in_org {
            Err(format!(
                "{} was not seen on a host of the routine's organisation",
                pr.url
            ))
        } else if by_routine {
            Err(format!("a routine's session opened {}", pr.url))
        } else {
            Ok(())
        }
    } else {
        event_fires(s, r, sid)?
    };
    Ok(passes.map(|()| EventFire {
        reference: format!("pr:{}:{eid}", pr.id),
        subject: format!("pr:{}:", pr.id),
        context: Some(pr_context(kind, &pr)),
    }))
}

/// Whether an event on `host` passes `r`'s host filter. `Err` says why not.
fn host_passes(r: &RoutineRow, host: Option<&str>) -> Result<(), String> {
    match r.event_host.as_deref() {
        Some(want) if host != Some(want) => Err(format!(
            "it is on {}, not {want}",
            host.unwrap_or("no host")
        )),
        _ => Ok(()),
    }
}

/// Whether a `needs_you` routine reads this `notification`: only the types
/// that wait on a person; the rest are not its event at all.
pub(super) fn needs_you(kind: &str, detail: Option<&str>) -> bool {
    kind != NEEDS_YOU
        || detail
            .is_some_and(|d| crate::service::operator_feed::BLOCKING_NOTIFICATIONS.contains(&d))
}

/// Whether a routine on `kind` reads timeline event `(sid, detail)` at all:
/// a `needs_you` routine only a notification that waits on a person
/// ([`needs_you`]); a `session_moved` routine only the copy on the row the
/// session moved to, not the source row's (review w06-7): one move, one
/// fire, and a host filter matches where it went.
pub(super) fn reads_event(kind: &str, sid: i64, detail: Option<&str>) -> bool {
    if kind == crate::service::move_session::EVENT_MOVED {
        let to = detail
            .and_then(|d| serde_json::from_str::<serde_json::Value>(d).ok())
            .and_then(|v| v.get("to_session_id").and_then(serde_json::Value::as_i64));
        // A detail with no target (an older row) is read as before.
        return to.is_none_or(|to| to == sid);
    }
    needs_you(kind, detail)
}

/// Why [`reads_event`] reads past an event, for `explain`.
pub(super) fn not_read_words(kind: &str) -> &'static str {
    if kind == crate::service::move_session::EVENT_MOVED {
        "it is the move's source row; the routine reads the row it moved to"
    } else {
        "it waits on nobody"
    }
}

/// Whether fleet event `e` may fire `r`, and how: the routine's org (a
/// mission's, its owner), and its host filter. `Err` says why not.
pub(super) fn fleet_event_fire(
    s: &Store,
    r: &RoutineRow,
    e: &FleetEventRow,
) -> Result<Result<EventFire, String>, IpcError> {
    // A hub with no people: everything is the hub's own.
    let peopleless = s.personal_owner_id()?.is_none() && r.owner_person_id.is_none();
    let passes = if let Some(p) = e.person_id.filter(|_| !peopleless) {
        if r.owner_person_id == Some(p) {
            Ok(())
        } else {
            Err(format!(
                "{} is someone else's, not the routine owner's",
                e.subject
            ))
        }
    } else if !peopleless && e.org_id != r.org_id {
        Err(format!(
            "{} is not of the routine's organisation",
            e.subject
        ))
    } else {
        Ok(())
    };
    let passes = passes.and_then(|()| host_passes(r, e.host_alias.as_deref()));
    Ok(passes.map(|()| EventFire {
        reference: format!("fleet:{}:{}", e.subject, e.id),
        subject: format!("fleet:{}:", e.subject),
        context: Some(fleet_context(e)),
    }))
}

/// One cron routine, under its lease: skip it when a person asked, else
/// fire it; then count its next fire from `now`.
async fn tick_cron(deps: &Deps, id: i64, now: i64) -> Result<(), IpcError> {
    let r = {
        let s = lock(&deps.store)?;
        if !s.take_routine_lease(id, crate::service::tick::lease_clock(now))? {
            return Ok(());
        }
        match s.get_routine(id)? {
            Some(r) if r.enabled && r.next_run_at.is_some_and(|at| at <= now) => {
                // Counted on before it fires: a fire slower than the lease
                // must not leave it due for the other process on this store
                // to fire again. Counted again below, once it has.
                s.advance_routine(id, super::next_fire_of(&r, now), false)?;
                r
            }
            _ => {
                s.release_routine_lease(id)?;
                return Ok(());
            }
        }
    };
    let scheduled = r.next_run_at;
    let res = if r.skip_next {
        let s = lock(&deps.store)?;
        record_skip(&s, &r, "cron", None, scheduled, "a person skipped it", now)
    } else {
        fire(deps, &r, "cron", None, scheduled, now).await
    };
    let s = lock(&deps.store)?;
    // The routine as it is now: a person may have changed its schedule or
    // set Skip next while it fired, and the next fire follows what they
    // saved, not what this pass read (review r06 F3). It backs off when
    // nothing changes and waits out a limit (Control review F16).
    if let Some(cur) = s.get_routine(id)? {
        let ran = res.as_ref().ok().filter(|_| !r.skip_next);
        let (next, held) = super::backoff::next_fire(&s, &cur, ran, now);
        if let Some(h) = held {
            let reason = format!(
                "next run held until {}: {}",
                super::cron::local_words(h.at, cur.time_zone.as_deref(), cur.utc_offset_min),
                h.why
            );
            decide(
                &s,
                &cur,
                Decision {
                    trigger: "cron",
                    verdict: "skipped",
                    reason: Some(&reason),
                    run_id: ran.map(|run| run.id),
                    ..Decision::default()
                },
                now,
            );
        }
        s.advance_routine(id, next, r.skip_next)?;
    }
    s.release_routine_lease(id)?;
    res.map(|_| ())
}

/// The events a pass read for one routine: each one's id, its session
/// (none for a fleet event) and whether it fires; and the newest id read,
/// `None` when there was none.
pub(super) struct Judged {
    pub events: Vec<(i64, Option<i64>, Result<EventFire, String>)>,
    pub last: Option<i64>,
}

/// Read the events of `kind` after `cursor`, at most [`EVENTS_PER_PASS`],
/// and judge each for `r`. A `needs_you` notification that waits on nobody
/// is read past and not judged: it is not the routine's event.
pub(super) fn read_events(
    s: &Store,
    r: &RoutineRow,
    kind: &str,
    cursor: i64,
) -> Result<Judged, IpcError> {
    let mut out = Judged {
        events: Vec::new(),
        last: None,
    };
    if is_fleet_event(kind) {
        for e in s.fleet_events_of_kind_after(cursor, kind, EVENTS_PER_PASS)? {
            out.last = Some(e.id);
            out.events.push((e.id, None, fleet_event_fire(s, r, &e)?));
        }
        return Ok(out);
    }
    for (eid, sid, detail) in s.events_of_kind_after(cursor, stored_kind(kind), EVENTS_PER_PASS)? {
        out.last = Some(eid);
        if !reads_event(kind, sid, detail.as_deref()) {
            continue;
        }
        let verdict = event_fire(s, r, kind, eid, sid, detail.as_deref())?;
        out.events.push((eid, Some(sid), verdict));
    }
    Ok(out)
}

/// The filtered reasons one folded decision quotes; the rest are counted.
const FILTERED_QUOTED: usize = 3;

/// The events a pass read but its filters keep from firing `r`: one
/// `filtered` decision per session per pass (per pass for fleet events,
/// which have none), not one per event, so a burst of "not its event" rows
/// does not push the routine's real decisions out of its trace (review
/// w06-6). Folded per session, not across sessions: a reader sees only
/// the decisions about sessions they may see. One event keeps its own row;
/// `explain` still judges each recent event live.
fn record_filtered(
    s: &Store,
    r: &RoutineRow,
    kind: &str,
    filtered: &[(i64, Option<i64>, String)],
    now: i64,
) {
    let mut sessions: Vec<Option<i64>> = filtered.iter().map(|(_, sid, _)| *sid).collect();
    sessions.sort();
    sessions.dedup();
    for sid in sessions {
        let group: Vec<&(i64, Option<i64>, String)> =
            filtered.iter().filter(|(_, s, _)| *s == sid).collect();
        let (reason, event_id) = match group.as_slice() {
            [] => continue,
            [(eid, _, why)] => (format!("{kind} #{eid}: {why}"), Some(*eid)),
            many => {
                let quoted: Vec<String> = many
                    .iter()
                    .take(FILTERED_QUOTED)
                    .map(|(eid, _, why)| format!("#{eid}: {why}"))
                    .collect();
                let rest = many.len().saturating_sub(FILTERED_QUOTED);
                let more = if rest > 0 {
                    format!("; and {rest} more")
                } else {
                    String::new()
                };
                (
                    format!(
                        "{} {kind} events filtered: {}{more}",
                        many.len(),
                        quoted.join("; ")
                    ),
                    many.last().map(|(eid, _, _)| *eid),
                )
            }
        };
        decide(
            s,
            r,
            Decision {
                trigger: "event",
                verdict: "filtered",
                reason: Some(&reason),
                event_id,
                session_id: sid,
                ..Decision::default()
            },
            now,
        );
    }
}

/// One event routine, under its lease: fire once per new event of its
/// kind that it may see, then move its cursor past what it read.
pub(super) async fn tick_event(deps: &Deps, r: &RoutineRow, now: i64) -> Result<(), IpcError> {
    let (r, kind, fires) = {
        let s = lock(&deps.store)?;
        if !s.take_routine_lease(r.id, crate::service::tick::lease_clock(now))? {
            return Ok(());
        }
        // The row as it is now, under the lease: the pass read it before
        // earlier fires ran, and meanwhile it may have been turned off or
        // back on (a new cursor), or changed.
        let fresh = s
            .get_routine(r.id)?
            .filter(|f| f.enabled && f.trigger == "event");
        let Some((r, kind)) = fresh.and_then(|f| {
            let k = f.event.clone().filter(|k| EVENTS.contains(&k.as_str()))?;
            Some((f, k))
        }) else {
            s.release_routine_lease(r.id)?;
            return Ok(());
        };
        let judged = read_events(&s, &r, &kind, r.event_cursor)?;
        let Some(last) = judged.last else {
            // Nothing of this kind since the cursor: move it to the newest
            // event anyway (same lock, so nothing slipped in between), or a
            // rare kind rescans every event since the routine was made, on
            // every 20 s pass (review r16).
            let newest = super::start_cursor(&s, Some(&kind))?;
            if newest > r.event_cursor {
                s.set_routine_event_cursor(r.id, newest)?;
            }
            s.release_routine_lease(r.id)?;
            return Ok(());
        };
        s.set_routine_event_cursor(r.id, last)?;
        let mut fires = Vec::new();
        let mut filtered = Vec::new();
        for (eid, sid, verdict) in judged.events {
            match verdict {
                Ok(f) => fires.push((eid, sid, f)),
                Err(why) => filtered.push((eid, sid, why)),
            }
        }
        record_filtered(&s, &r, &kind, &filtered, now);
        (r, kind, fires)
    };
    let r = &r;
    let mut res = Ok(());
    for (eid, sid, f) in fires {
        // An error here ends the pass, not the lease: it is released below,
        // so the routine is not held for the lease's two minutes. A fire
        // inside the rate is dropped like a busy one; it reads the runs this
        // pass already started, so two events of one PR fire once. A drop
        // is a decision, not a run: it says why in the routine's trace.
        let busy = lock(&deps.store).and_then(|s| {
            let why = match r.event_rate_secs {
                Some(rate) if s.routine_fired_on_since(r.id, &f.subject, now - rate)? => {
                    Some(format!(
                        "it already ran for {} in the last {}",
                        f.subject.trim_end_matches(':'),
                        cap_words(rate)
                    ))
                }
                _ => match plan(&s, r, now)? {
                    Plan::Skip(why) => Some(why),
                    Plan::Start { .. } => None,
                },
            };
            if let Some(why) = &why {
                decide(
                    &s,
                    r,
                    Decision {
                        trigger: "event",
                        verdict: "dropped",
                        reason: Some(&format!("{kind} #{eid}: {why}")),
                        trigger_ref: Some(&f.reference),
                        event_id: Some(eid),
                        session_id: sid,
                        ..Decision::default()
                    },
                    now,
                );
            }
            Ok(why.is_some())
        });
        match busy {
            Ok(true) => continue,
            Ok(false) => {}
            Err(e) => {
                res = Err(e);
                break;
            }
        }
        let ctx = f.context.as_deref();
        if let Err(e) = fire_with(deps, r, "event", Some(&f.reference), None, ctx, now).await {
            res = Err(e);
        }
    }
    let s = lock(&deps.store)?;
    s.release_routine_lease(r.id)?;
    res
}

/// While Pause all holds, each event routine's cursor follows the newest
/// event, unjudged (review w27-2): on resume a routine does not fire on the
/// backlog, oldest first, as `set_enabled` and `save` already keep it from
/// firing on what happened while it was off. Best-effort.
fn skip_paused_events(s: &Store) {
    let routines = match s.event_routines() {
        Ok(r) => r,
        Err(e) => {
            tracing::debug!(error = %e.message, "[routines] reading event routines while paused failed");
            return;
        }
    };
    for r in routines {
        match super::start_cursor(s, r.event.as_deref()) {
            Ok(at) if at > r.event_cursor => {
                if let Err(e) = s.set_routine_event_cursor(r.id, at) {
                    tracing::debug!(routine = r.id, error = %e.message, "[routines] moving a paused cursor failed");
                }
            }
            Ok(_) => {}
            Err(e) => {
                tracing::debug!(routine = r.id, error = %e.message, "[routines] reading the newest event failed")
            }
        }
    }
}

/// One pass of the scheduler.
pub async fn tick_once(deps: &Deps, now: i64) {
    let next = Some(TICK_EVERY);
    // Settling only reads what happened (and stops a run past its time
    // cap), so it runs while paused too. Nothing below Pause all's gate
    // starts: no fire, no retry.
    let mut stop = Vec::new();
    let work = lock(&deps.store)
        .and_then(|s| {
            settle(&s, now, &mut stop)?;
            if !crate::service::loops::gate_in("routines", &s, next) {
                skip_paused_events(&s);
                return Ok(None);
            }
            // The controller is never closed unattended (`kill_session`
            // refuses it too, but then every pass would try again).
            let controller = s.get_controller()?;
            let mut close = s.routine_sessions_to_close(
                now - RUN_SESSION_IDLE_SECS,
                RUN_SESSIONS_KEPT,
                CLOSES_PER_PASS,
            )?;
            close.retain(|(_, h, t)| controller.as_ref() != Some(&(h.clone(), t.clone())));
            // A queued or Send later prompt would go with the row, and an
            // open task loses its worker or requester: the idle killer and
            // tidy keep such sessions, so does this close (review w35-1).
            let queued: std::collections::HashSet<i64> =
                s.sessions_with_deferred_prompts()?.into_iter().collect();
            let tasked: std::collections::HashSet<i64> = s
                .open_tasks()?
                .into_iter()
                .flat_map(|t| [t.worker_session_id, t.requester_session_id])
                .flatten()
                .collect();
            close.retain(|(sid, _, _)| !queued.contains(sid) && !tasked.contains(sid));
            let mut closing = Vec::with_capacity(close.len());
            for (sid, host, name) in close {
                // Written first: the kill reaps the row moments later.
                let _ = s.insert_session_event(sid, "gc_killed", Some(CLOSED_DETAIL));
                let claude = s
                    .get_session_by_id(sid)?
                    .and_then(|row| row.claude_session_id);
                closing.push((host, name, claude));
            }
            Ok(Some((s.routines_due(now)?, s.event_routines()?, closing)))
        })
        .map_err(|e| e.message);
    stop_turns(deps, stop).await;
    // The open runs' work goes into their traces, off this path; it only
    // reads, so it runs while paused too.
    if let Some(tools) = deps.spawn.tools() {
        super::work_steps::spawn_pass(&deps.store, tools, now);
    }
    // The finished runs' replies go into their routines' notebooks, off
    // this path; a run is only read, so it runs while paused too.
    if let Some(replies) = deps.spawn.replies() {
        super::memory::spawn_pass(&deps.store, replies, now);
    }
    let (due, events, close) = match work {
        Ok(Some(w)) => w,
        Ok(None) => return,
        Err(e) => {
            crate::service::loops::report("routines", Err(e), next);
            return;
        }
    };
    close_sessions(deps, close).await;
    let mut failed: Option<String> = None;
    if let Err(e) = retry_failed(deps, now).await {
        tracing::warn!(error = %e.message, "[routines] retry failed");
        failed = Some(format!("retry: {}", e.message));
    }
    for id in due {
        if let Err(e) = tick_cron(deps, id, now).await {
            tracing::warn!(routine = id, error = %e.message, "[routines] fire failed");
            failed = Some(format!("routine {id}: {}", e.message));
        }
    }
    for r in &events {
        if let Err(e) = tick_event(deps, r, now).await {
            tracing::warn!(routine = r.id, error = %e.message, "[routines] event fire failed");
            failed = Some(format!("routine {}: {}", r.id, e.message));
        }
    }
    // Jev reads what the runs that just finished came to, off this path.
    if let Some(panes) = deps.spawn.panes() {
        routine_run_outcome::spawn_pass(&deps.store, panes, now);
    }
    crate::service::loops::report("routines", failed.map_or(Ok(()), Err), next);
}

/// The `gc_killed` detail of a run's session the scheduler closed.
const CLOSED_DETAIL: &str = "routine run finished, idle 12 h";

/// Close the finished runs' idle sessions `(host, tmux name, claude
/// session id)`; a failure is logged, and the session is picked again on a
/// later pass while it still qualifies. The conversation's journal records
/// a close once the kill landed (reviews w35-2, w43-7), as gc's does: the
/// event goes with the reaped row, and a failing kill retried every pass
/// must not claim a close each time.
async fn close_sessions(deps: &Deps, close: Vec<(String, String, Option<String>)>) {
    for (host, name, claude) in close {
        match deps.spawn.close(&host, &name).await {
            Ok(()) => journal_close(deps, claude.as_deref(), &host, &name),
            Err(e) if crate::service::sessions::kill_landed(&e) => {
                journal_close(deps, claude.as_deref(), &host, &name)
            }
            Err(e) => {
                tracing::warn!(host = %host, session = %name, error = %e.message, "[routines] close session failed");
            }
        }
    }
}

fn journal_close(deps: &Deps, claude: Option<&str>, host: &str, name: &str) {
    if let Ok(s) = deps.store.lock() {
        crate::service::gc::journal_gc_close(&s, claude, host, name, CLOSED_DETAIL);
    }
}

/// Stop the turns of the runs past their time cap; a failure is logged,
/// the run is failed either way.
async fn stop_turns(deps: &Deps, stop: Vec<StopTurn>) {
    for (host, name) in stop {
        if let Err(e) = deps.spawn.stop_turn(&host, &name).await {
            tracing::warn!(host = %host, session = %name, error = %e.message, "[routines] stop turn failed");
        }
    }
}

/// The scheduler's periodic task, on the hub and on a standalone desktop.
pub fn spawn_routine_tick(
    deps: Deps,
    token: tokio_util::sync::CancellationToken,
) -> tokio::task::JoinHandle<()> {
    crate::rt::spawn(async move {
        let mut every = tokio::time::interval(TICK_EVERY);
        every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // A pass that panics is logged and the next tick runs (review r06 F7).
        crate::service::tick::run_cancellable_tick(every, token, || {
            tick_once(&deps, crate::store::now_unix())
        })
        .await;
    })
}
