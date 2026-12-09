//! Reconcile behaviour through the REAL reconcile path (W4 F1 / BE-7).
//!
//! Every test drives `reconcile_sessions_with` over `RemoteTmux<FakeSsh>`, so
//! the production probe (ONE delimited `---FLEET:` script per host —
//! identity, session list, oauth account, one pane capture per live
//! session — followed by a separate `claude agents --json` call), the
//! pane-intel analyzer, the transition detector in
//! `reconcile_write_one_host`, `Store::apply_host_reconcile` and the
//! bg-agent pruner all run exactly as they do in the app. Only ssh is
//! scripted.
//!
//! Covered here (and deliberately NOT in `fleet_e2e_tests`, which owns the
//! unreachable/hanging-host smoke test and the exact wire scripts):
//!
//! 1. status transitions → `session_events` rows + row events, with
//!    `idle_since` / `stuck_since` stamping and the identical-row no-op;
//! 2. the ghost lifecycle: ghost → un-ghost → dismiss, and the
//!    `probe_started_at` guard against a stale probe;
//! 3. bg-agent surfacing, pruning and the `known_agent_status` filter;
//! 4. a multi-host pass with a healthy, a timing-out and a garbage host.
//!
//! The four bugs these tests originally pinned with `#[ignore = "BUG: …"]`
//! are fixed; the tests now guard against regressions.

use crate::events::RecordingEventBus;
use crate::ipc_error::codes;
use crate::service::sessions::{
    dismiss_ghost_session, reconcile_one_host_with_for_test, reconcile_sessions_with,
    run_full_reconcile_for_test, DismissGhostSessionArgs, ReconcileDeps, ReconcileGate,
};
use crate::ssh_fake::{FakeSsh, Match, Reply};
use crate::store::{SessionRow, Store};
use crate::tmux::{RemoteTmux, TmuxExec};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Pane tails, each chosen to hit exactly one `pane_intel::analyze` branch.
const IDLE: &str = "All done.\n❯ \n? for shortcuts\n";
const WORKING: &str = "✻ Thinking… (esc to interrupt)\n";
const TRUST: &str = "Do you trust the files in this folder?\n ❯ 1. Yes, proceed\n   2. No\n";
const PRESS_ENTER: &str = "Update available.\nPress Enter to continue\n";
/// Tool output with no status signal at all (`derived_status == None`).
const NO_SIGNAL: &str = "   Compiling claude-fleet v0.2.4\n";

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Sleep until the unix second has advanced. The ghost guard compares whole
/// seconds (`last_reconciled_at < probe_started_at`), so a pass that must
/// ghost a row the previous pass stamped has to start in a later second.
async fn next_unix_second() {
    let start = now_unix();
    while now_unix() <= start {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// One host's scripted probe pieces, replayed onto ONE delimited
/// `---FLEET:` script reply every time a helper method changes them
/// (`FakeSsh`: later registrations win). `sessions: None` renders as tmux's
/// own "no server running" (rc=1); `Some(lines)` renders as a successful
/// list (rc=0), including an empty `lines` for "reachable, zero sessions".
#[derive(Default, Clone)]
struct Pieces {
    sessions: Option<String>,
    panes: Vec<(String, String)>,
    account: String,
}

/// A store with a recording bus, a scripted fleet and real reconcile deps.
struct Fleet {
    store: Mutex<Store>,
    bus: Arc<RecordingEventBus>,
    fake: FakeSsh,
    deps: Arc<ReconcileDeps>,
    pieces: Mutex<HashMap<String, Pieces>>,
}

impl Fleet {
    /// `hosts` are registered (reachable) besides `local`, which always
    /// answers "no tmux server". Seed events are drained.
    fn new(hosts: &[&str]) -> Self {
        let bus = Arc::new(RecordingEventBus::new());
        let store = Store::open_with_bus_in_memory(bus.clone()).expect("store");
        store.upsert_host("local").unwrap();
        for h in hosts {
            store.upsert_host(h).unwrap();
        }
        let fake = FakeSsh::new();
        let exec_fake = fake.clone();
        let deps = ReconcileDeps::fake(
            move |alias| {
                Box::new(RemoteTmux {
                    client: exec_fake.clone(),
                    host: alias.to_string(),
                })
            },
            Duration::from_secs(5),
        );
        bus.take();
        let f = Self {
            store: Mutex::new(store),
            bus,
            fake,
            deps,
            pieces: Mutex::new(HashMap::new()),
        };
        // `local` always answers "no tmux server" until a test overrides it.
        f.rebuild("local");
        f
    }

    /// Like `new`, but the agents probe follows `agents_every` instead of
    /// `fake`'s always-due zero cadence — for a test that must make a later
    /// pass skip `claude agents --json` (`agents_due` returns false because
    /// the previous pass's ask is still within the window).
    fn new_with_agents_cadence(hosts: &[&str], agents_every: Duration) -> Self {
        let mut f = Self::new(hosts);
        f.deps = f.deps.with_agents_every(agents_every);
        f
    }

    async fn pass(&self) {
        reconcile_sessions_with(&self.store, &self.deps)
            .await
            .expect("the pass completes");
    }

    /// Rebuild `host`'s ONE combined `---FLEET:` probe reply from its
    /// current `Pieces` and re-register it (later registrations win in
    /// `FakeSsh`).
    fn rebuild(&self, host: &str) {
        let p = self
            .pieces
            .lock()
            .unwrap()
            .get(host)
            .cloned()
            .unwrap_or_default();
        let mut text = String::from(
            "---FLEET:identity\nboot=boot-1\ntmuxrc=0\ntmuxout=100\n---FLEET:sessions\n",
        );
        match &p.sessions {
            Some(lines) => {
                text.push_str("rc=0\n");
                text.push_str(lines);
                text.push('\n');
            }
            None => text.push_str("rc=1\nno server running on /tmp/tmux-1000/default\n"),
        }
        text.push_str("---FLEET:account\n");
        text.push_str(if p.account.is_empty() {
            "{}"
        } else {
            &p.account
        });
        text.push_str("\n---FLEET:panes\n");
        for (name, tail) in &p.panes {
            text.push_str(&format!("---FLEET:pane {name}\n{tail}\n"));
        }
        text.push_str("---FLEET:end\n");
        self.fake.on_host(
            host,
            Match::script_contains("---FLEET:end"),
            Reply::ok(&text),
        );
    }

    /// Script `host`'s `tmux list-sessions` output (later calls win).
    fn list(&self, host: &str, lines: &str) {
        self.pieces
            .lock()
            .unwrap()
            .entry(host.to_string())
            .or_default()
            .sessions = Some(lines.to_string());
        self.rebuild(host);
    }

    /// Script `host`'s `claude agents --json` output.
    fn agents(&self, host: &str, json: &str) {
        self.fake.on_host(
            host,
            Match::script_contains("claude agents --json"),
            Reply::ok(json),
        );
    }

    /// Script the pane tail captured for `name` on `host`.
    fn pane(&self, host: &str, name: &str, tail: &str) {
        let mut g = self.pieces.lock().unwrap();
        let p = g.entry(host.to_string()).or_default();
        p.panes.retain(|(n, _)| n != name);
        p.panes.push((name.to_string(), tail.to_string()));
        drop(g);
        self.rebuild(host);
    }

    /// Script `host`'s `~/.claude.json` `oauthAccount` (compact JSON). No
    /// current test in this file exercises account linking (that lives in
    /// `fleet_e2e_tests`), kept for parity with `list`/`pane`/`agents`.
    #[allow(dead_code)]
    fn account(&self, host: &str, json: &str) {
        self.pieces
            .lock()
            .unwrap()
            .entry(host.to_string())
            .or_default()
            .account = json.to_string();
        self.rebuild(host);
    }

    /// Wait until the fake has recorded a call on `host` whose command
    /// contains `needle`. The fake records a call before its reply starts
    /// (e.g. before a `Reply::Hang` sleeps), so this gates a concurrent
    /// writer on "the probe is in flight" instead of a guessed timer.
    async fn called(&self, host: &str, needle: &str) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !self
            .fake
            .calls_for(host)
            .iter()
            .any(|c| c.command().contains(needle))
        {
            assert!(
                std::time::Instant::now() < deadline,
                "no {needle:?} call on {host}"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    fn try_row(&self, name: &str, host: &str) -> Option<SessionRow> {
        self.store.lock().unwrap().get_session(name, host).unwrap()
    }

    fn row(&self, name: &str, host: &str) -> SessionRow {
        self.try_row(name, host)
            .unwrap_or_else(|| panic!("row {host}/{name}"))
    }

    /// The session's `session_events` timeline, OLDEST first, as
    /// `(kind, detail)`.
    fn timeline(&self, session_id: i64) -> Vec<(String, Option<String>)> {
        let mut ev = self
            .store
            .lock()
            .unwrap()
            .list_session_events(session_id, 100)
            .unwrap();
        ev.reverse();
        ev.into_iter().map(|e| (e.kind, e.detail)).collect()
    }

    /// `session_events` rows for `session_id`, orphans included (a raw
    /// count, independent of whether the session row still exists).
    fn raw_event_count(&self, session_id: i64) -> i64 {
        self.store
            .lock()
            .unwrap()
            .conn_ref()
            .query_row(
                "SELECT COUNT(*) FROM session_events WHERE session_id=?1",
                [session_id],
                |r| r.get(0),
            )
            .unwrap()
    }

    /// Session row events (`session:created|updated|killed:<id>`) emitted
    /// since the last call; host/project events are dropped.
    /// Session ROW events only; the timeline's `session:event` pushes are
    /// asserted through [`Self::timeline`].
    fn session_row_events(&self) -> Vec<String> {
        self.bus
            .take()
            .into_iter()
            .filter(|e| e.starts_with("session:") && !e.starts_with("session:event:"))
            .collect()
    }

    fn reachable(&self, alias: &str) -> bool {
        self.store
            .lock()
            .unwrap()
            .list_hosts()
            .unwrap()
            .into_iter()
            .find(|h| h.alias == alias)
            .unwrap_or_else(|| panic!("host {alias}"))
            .reachable
    }
}

impl Fleet {
    /// Like `new`, but the hub has no `local` host (a `fleet-hub` daemon):
    /// no `local` row is created and the fake never answers for it.
    fn new_without_local(hosts: &[&str]) -> Self {
        let bus = Arc::new(RecordingEventBus::new());
        let store = Store::open_with_bus_in_memory(bus.clone()).expect("store");
        for h in hosts {
            store.upsert_host(h).unwrap();
        }
        let fake = FakeSsh::new();
        let exec_fake = fake.clone();
        let deps = ReconcileDeps::fake_without_local(
            move |alias| {
                Box::new(RemoteTmux {
                    client: exec_fake.clone(),
                    host: alias.to_string(),
                })
            },
            Duration::from_secs(5),
        );
        bus.take();
        Self {
            store: Mutex::new(store),
            bus,
            fake,
            deps,
            pieces: Mutex::new(HashMap::new()),
        }
    }
}

fn ev(kind: &str, detail: Option<&str>) -> (String, Option<String>) {
    (kind.to_string(), detail.map(str::to_string))
}

// ── 1. status transitions ───────────────────────────────────────────────────

#[tokio::test]
async fn status_transitions_emit_session_events_and_stamp_lifecycle_columns() {
    let f = Fleet::new(&["alpha"]);
    f.list("alpha", "work|1700000000|1700000100|0|/tmp/w\n");
    f.agents("alpha", "[]\n");

    // Pass 1 — first sighting, idle pane.
    f.pane("alpha", "work", IDLE);
    let t1 = now_unix();
    f.pass().await;
    let r1 = f.row("work", "alpha");
    let id = r1.id;
    assert_eq!(r1.claude_status.as_deref(), Some("idle"));
    let idle1 = r1.idle_since.expect("entering idle stamps idle_since");
    assert!(idle1 >= t1);
    assert_eq!((r1.stuck_kind.as_deref(), r1.stuck_since), (None, None));
    assert!(
        f.timeline(id).is_empty(),
        "a first sighting has no prior status to transition from"
    );
    assert_eq!(
        f.session_row_events(),
        vec![format!("session:created:{id}")]
    );

    // Pass 2 — nothing changed: identical row, zero events of either kind.
    // Compared modulo `row_version`, the counter a client orders by (since
    // migration 063 a no-op pass does not move it either).
    f.pass().await;
    assert!(
        f.row("work", "alpha").eq_ignoring_row_version(&r1),
        "an identical pass is a no-op"
    );
    assert!(
        f.session_row_events().is_empty(),
        "no-op pass emits no row event"
    );
    assert!(f.timeline(id).is_empty());

    // Pass 3 — idle → working: idle_since clears.
    f.pane("alpha", "work", WORKING);
    f.pass().await;
    let r3 = f.row("work", "alpha");
    assert_eq!(r3.claude_status.as_deref(), Some("working"));
    assert_eq!(r3.idle_since, None, "leaving idle clears idle_since");
    assert_eq!(f.timeline(id), vec![ev("status_change", Some("working"))]);
    assert_eq!(
        f.session_row_events(),
        vec![format!("session:updated:{id}")]
    );

    // Pass 4 — working → blocked on a trust prompt: stuck_since starts.
    f.pane("alpha", "work", TRUST);
    let t4 = now_unix();
    f.pass().await;
    let r4 = f.row("work", "alpha");
    assert_eq!(r4.claude_status.as_deref(), Some("blocked"));
    assert_eq!(r4.stuck_kind.as_deref(), Some("trust_prompt"));
    let stuck4 = r4.stuck_since.expect("a stuck episode stamps stuck_since");
    assert!(stuck4 >= t4);
    assert_eq!(r4.idle_since, None, "blocked is not an idle status");
    assert_eq!(
        f.timeline(id),
        vec![
            ev("status_change", Some("working")),
            ev("status_change", Some("blocked")),
            ev("stuck", Some("trust_prompt")),
        ]
    );
    assert_eq!(
        f.session_row_events(),
        vec![format!("session:updated:{id}")]
    );

    // Pass 5 — same stuck pane a second later: the episode start is kept and
    // the row is untouched.
    next_unix_second().await;
    f.pass().await;
    assert!(
        f.row("work", "alpha").eq_ignoring_row_version(&r4),
        "same stuck episode is a no-op"
    );
    assert!(f.session_row_events().is_empty());
    assert_eq!(f.timeline(id).len(), 3);

    // Pass 6 — the stuck KIND changes (still blocked): stuck_since restarts,
    // a new `stuck` event, but no status_change.
    f.pane("alpha", "work", PRESS_ENTER);
    f.pass().await;
    let r6 = f.row("work", "alpha");
    assert_eq!(r6.claude_status.as_deref(), Some("blocked"));
    assert_eq!(r6.stuck_kind.as_deref(), Some("press_enter"));
    assert!(
        r6.stuck_since.unwrap() > stuck4,
        "a new stuck kind is a new episode: {:?} vs {stuck4}",
        r6.stuck_since
    );
    assert_eq!(
        f.timeline(id).last(),
        Some(&ev("stuck", Some("press_enter")))
    );
    assert_eq!(f.timeline(id).len(), 4);
    assert_eq!(
        f.session_row_events(),
        vec![format!("session:updated:{id}")]
    );

    // Pass 7 — back to idle: stuck clears (not an event), idle_since re-stamps.
    f.pane("alpha", "work", IDLE);
    let t7 = now_unix();
    f.pass().await;
    let r7 = f.row("work", "alpha");
    assert_eq!(r7.claude_status.as_deref(), Some("idle"));
    assert_eq!((r7.stuck_kind.as_deref(), r7.stuck_since), (None, None));
    assert!(r7.idle_since.expect("re-entering idle re-stamps") >= t7);
    assert_eq!(
        f.timeline(id),
        vec![
            ev("status_change", Some("working")),
            ev("status_change", Some("blocked")),
            ev("stuck", Some("trust_prompt")),
            ev("stuck", Some("press_enter")),
            ev("status_change", Some("idle")),
        ],
        "clearing a stuck flag is not an alert-worthy event"
    );
    assert_eq!(
        f.session_row_events(),
        vec![format!("session:updated:{id}")]
    );
}

#[tokio::test]
async fn failed_pane_capture_preserves_status_and_stuck_flag() {
    // A pane that cannot be captured this pass (capture exits non-zero →
    // empty tail → no intel) must not clear a stuck flag or its episode start.
    let f = Fleet::new(&["alpha"]);
    f.list("alpha", "work|1|2|0|/tmp/w\n");
    f.agents("alpha", "[]\n");
    f.pane("alpha", "work", WORKING);
    f.pass().await;
    f.pane("alpha", "work", TRUST);
    f.pass().await;
    let before = f.row("work", "alpha");
    assert_eq!(before.stuck_kind.as_deref(), Some("trust_prompt"));
    assert_eq!(f.timeline(before.id).len(), 2, "status_change + stuck");
    f.session_row_events();

    // A pane capture that fails (`tmux capture-pane` exits non-zero) is
    // swallowed by the script's `2>/dev/null`, so it renders as an empty
    // tail — exactly like `f.pane(.., "")`.
    f.pane("alpha", "work", "");
    next_unix_second().await;
    f.pass().await;
    let after = f.row("work", "alpha");
    assert_eq!(
        (after.stuck_kind.as_deref(), after.stuck_since),
        (Some("trust_prompt"), before.stuck_since),
        "an unobserved pane keeps the stuck flag and its episode start"
    );
    assert_eq!(after.claude_status.as_deref(), Some("blocked"));
    assert_eq!(
        f.timeline(before.id).len(),
        2,
        "an unobserved pane changes no stored value, so no status_change"
    );
}

#[tokio::test]
async fn pane_without_a_status_signal_does_not_log_phantom_status_changes() {
    // The upsert COALESCEs a NULL claude_status onto the stored one, so the
    // row stays `idle`. The transition detector used to compare the prior row
    // against the pre-COALESCE `None` and queue `status_change` with a NULL
    // detail on EVERY such pass — the flap `SESSION_EVENTS_CAP` was added to
    // contain (200k rows per session). It now compares stored values.
    let f = Fleet::new(&["alpha"]);
    f.list("alpha", "work|1|2|0|/tmp/w\n");
    f.agents("alpha", "[]\n");
    f.pane("alpha", "work", IDLE);
    f.pass().await;
    let id = f.row("work", "alpha").id;

    f.pane("alpha", "work", NO_SIGNAL);
    f.pass().await;
    f.pass().await;
    assert_eq!(
        f.row("work", "alpha").claude_status.as_deref(),
        Some("idle"),
        "the stored status is preserved by COALESCE"
    );
    assert_eq!(
        f.timeline(id),
        Vec::<(String, Option<String>)>::new(),
        "no status actually changed, so no status_change may be recorded"
    );
}

#[tokio::test]
async fn no_phantom_status_change_when_the_last_hook_at_guard_wins() {
    // The #50 guard: a hook that lands while a probe is in flight keeps its
    // claude_status over the probe's pane guess. The detector used to compare
    // the (post-hook) stored row with the discarded pane value and log a
    // status_change although the row did not change.
    let f = Fleet::new(&["alpha"]);
    f.list("alpha", "work|1|2|0|/tmp/w\n");
    f.agents(
        "alpha",
        r#"[{"sessionId":"c1","name":"work","cwd":"/tmp/w"}]"#,
    );
    f.pane("alpha", "work", IDLE);
    f.pass().await;
    let r1 = f.row("work", "alpha");
    assert_eq!(r1.claude_session_id.as_deref(), Some("c1"));
    assert_eq!(r1.claude_status.as_deref(), Some("idle"));

    // Pass 2: the probe stalls on `claude agents` (after `started_at` is
    // taken) and a UserPromptSubmit hook lands meanwhile. The pane still
    // says idle.
    f.fake.on_host(
        "alpha",
        Match::script_contains("claude agents --json"),
        Reply::Hang {
            for_: Duration::from_millis(300),
        },
    );
    f.fake.clear_calls();
    let hook = async {
        f.called("alpha", "claude agents --json").await;
        f.store
            .lock()
            .unwrap()
            .record_prompt_submit_hook("c1")
            .unwrap()
            .expect("the hook matches the row");
    };
    tokio::join!(f.pass(), hook);
    assert_eq!(
        f.row("work", "alpha").claude_status.as_deref(),
        Some("working"),
        "the hook-stamped status wins over the pane"
    );
    // Pass 1's first sighting of `c1`, then the hook's OWN transition
    // (the hooks record theirs since the timeline-hygiene change) — and no
    // phantom `status_change` from the pass: the guard kept the stored
    // status, so reconcile transitioned nothing.
    assert_eq!(
        f.timeline(r1.id),
        vec![
            ev("conversation_started", Some("unknown")),
            ev("status_change", Some("working")),
        ],
        "the guard kept the stored status, so only the hook's transition is written"
    );
}

#[tokio::test]
async fn a_skipped_agents_pass_keeps_the_stored_status() {
    // A cadence-skipped (or unanswerable) agents pass must not let the pane
    // heuristic overwrite the stored `claude_status` — only a real
    // `Blocked` pane verdict (a dialog) is strong enough to surface
    // without a fresh agents read. See `status_candidate`.
    let f = Fleet::new_with_agents_cadence(&["alpha"], Duration::from_secs(60));
    f.list("alpha", "work|1|2|0|/tmp/w\n");
    f.agents(
        "alpha",
        r#"[{"sessionId":"t1","name":"work","status":"working","cwd":"/tmp/w"}]"#,
    );

    // Pass 1 — first contact: agents are always asked regardless of
    // cadence (`agents_due`'s first-sighting rule), so the authoritative
    // status wins.
    f.pass().await;
    let r1 = f.row("work", "alpha");
    let id = r1.id;
    assert_eq!(r1.claude_status.as_deref(), Some("working"));

    // Pass 2 — still inside the 60 s cadence window: agents are NOT asked
    // this pass. The pane now reads idle, but the stored `working` must
    // survive, and no status_change is recorded.
    f.pane("alpha", "work", IDLE);
    f.pass().await;
    assert_eq!(
        f.row("work", "alpha").claude_status.as_deref(),
        Some("working"),
        "a skipped-agents pass must not flip the status to a pane guess"
    );
    assert!(
        !f.timeline(id)
            .iter()
            .any(|(kind, _)| kind == "status_change"),
        "no status_change from a skipped-agents pass: {:?}",
        f.timeline(id)
    );

    // Pass 3 — still skipped, but the pane now shows a real permission
    // dialog: `Blocked` is strong enough evidence to surface immediately,
    // even without a fresh agents read.
    f.pane("alpha", "work", TRUST);
    f.pass().await;
    assert_eq!(
        f.row("work", "alpha").claude_status.as_deref(),
        Some("blocked")
    );
}

// ── 1b. conversations (fallback rebind, spec §1.4) ──────────────────────────

impl Fleet {
    /// `(claude_session_id, start_source, end_reason, current)`, newest first.
    fn conversations(&self, session_id: i64) -> Vec<(String, String, Option<String>, bool)> {
        self.store
            .lock()
            .unwrap()
            .list_conversations(session_id, 10)
            .unwrap()
            .into_iter()
            .map(|c| (c.claude_session_id, c.start_source, c.end_reason, c.current))
            .collect()
    }
}

#[tokio::test]
async fn reconcile_records_the_pane_id_and_rebinds_on_an_agent_id_change() {
    let f = Fleet::new(&["alpha"]);
    f.list("alpha", "work|1|2|0|/tmp/w|%3\n");
    f.pane("alpha", "work", IDLE);
    f.agents(
        "alpha",
        r#"[{"sessionId":"aaa","name":"work","cwd":"/tmp/w"}]"#,
    );
    f.pass().await;
    let r = f.row("work", "alpha");
    assert_eq!(r.context.tmux_pane_id.as_deref(), Some("%3"));
    // First sighting with an id opens its conversation.
    assert_eq!(
        f.conversations(r.id),
        vec![("aaa".to_string(), "unknown".to_string(), None, true)]
    );

    // `claude agents` now reports another conversation for the same name.
    f.agents(
        "alpha",
        r#"[{"sessionId":"bbb","name":"work","cwd":"/tmp/w"}]"#,
    );
    f.pass().await;
    assert_eq!(
        f.row("work", "alpha").claude_session_id.as_deref(),
        Some("bbb")
    );
    assert_eq!(
        f.conversations(r.id),
        vec![
            ("bbb".to_string(), "unknown".to_string(), None, true),
            (
                "aaa".to_string(),
                "unknown".to_string(),
                Some("replaced".to_string()),
                false
            ),
        ]
    );
    assert_eq!(
        f.timeline(r.id)
            .into_iter()
            .filter(|(k, _)| k == "conversation_started")
            .count(),
        2
    );

    // An unchanged id opens nothing more.
    f.pass().await;
    assert_eq!(f.conversations(r.id).len(), 2);
}

#[tokio::test]
async fn a_pass_that_probed_before_a_hook_rebind_does_not_undo_it() {
    let f = Fleet::new(&["alpha"]);
    f.list("alpha", "work|1|2|0|/tmp/w|%3\n");
    f.pane("alpha", "work", IDLE);
    f.agents(
        "alpha",
        r#"[{"sessionId":"aaa","name":"work","cwd":"/tmp/w"}]"#,
    );
    f.pass().await;
    let r = f.row("work", "alpha");
    assert_eq!(r.claude_session_id.as_deref(), Some("aaa"));

    // Pass 2: alpha's whole probe (batched script + the separate `claude
    // agents` call, still reporting `aaa`) answers fast and real — it is
    // fully computed, `claude_session_id: Some("aaa")` included, well before
    // any write happens. What stalls is a DIFFERENT host: every host's probe
    // runs as its own spawned task (`JoinSet`), and the hanging `local`
    // probe holds the pass at the collection step (these fake deps have no
    // pass budget) while the /clear hooks land on alpha's row:
    // SessionEnd(clear) closes `aaa`, SessionStart(clear) rebinds it to
    // `bbb` and stamps `last_hook_at`. By the time the reconcile WRITE
    // finally runs for alpha (after `local`'s hang resolves),
    // `last_hook_at >= probe.started_at` — the `NEW_ID` in-flight guard in
    // `store/reconcile.rs` must keep the row's id at `bbb`, not the `aaa`
    // this pass actually read.
    f.fake.on_host(
        "local",
        Match::script_contains("---FLEET:end"),
        Reply::Hang {
            for_: Duration::from_millis(300),
        },
    );
    f.fake.clear_calls();
    let hook = async {
        f.called("local", "---FLEET:end").await;
        let s = f.store.lock().unwrap();
        s.close_conversation(r.id, "aaa", "clear").unwrap();
        s.rebind_conversation(
            r.id,
            "bbb",
            crate::store::StartSource::Clear,
            Some("/t/bbb.jsonl"),
            None,
        )
        .unwrap();
        s.record_hook_seen(r.id).unwrap();
    };
    tokio::join!(f.pass(), hook);

    let row = f.row("work", "alpha");
    assert_eq!(row.claude_session_id.as_deref(), Some("bbb"));
    assert!(!row.context.context_stale, "the Clear reset stands");
    assert_eq!(row.context_pct, Some(0.0));
    assert_eq!(
        f.store
            .lock()
            .unwrap()
            .session_transcript_path(r.id)
            .unwrap()
            .as_deref(),
        Some("/t/bbb.jsonl")
    );
    assert_eq!(
        f.conversations(r.id),
        vec![
            ("bbb".to_string(), "clear".to_string(), None, true),
            (
                "aaa".to_string(),
                "unknown".to_string(),
                Some("clear".to_string()),
                false
            ),
        ]
    );
    assert_eq!(
        f.timeline(r.id)
            .into_iter()
            .filter(|e| *e == ev("conversation_started", Some("unknown")))
            .count(),
        1,
        "only pass 1's first sighting"
    );
}

#[tokio::test]
async fn reconcile_opens_the_conversation_of_a_row_whose_id_was_null() {
    let f = Fleet::new(&["alpha"]);
    f.list("alpha", "work|1|2|0|/tmp/w|%3\n");
    f.pane("alpha", "work", IDLE);
    f.agents("alpha", "[]");
    f.pass().await;
    let r = f.row("work", "alpha");
    assert_eq!(r.claude_session_id, None);
    assert!(f.conversations(r.id).is_empty());

    f.agents(
        "alpha",
        r#"[{"sessionId":"aaa","name":"work","cwd":"/tmp/w"}]"#,
    );
    f.pass().await;
    assert_eq!(
        f.conversations(r.id),
        vec![("aaa".to_string(), "unknown".to_string(), None, true)]
    );
}

#[tokio::test]
async fn reconcile_never_moves_a_held_claude_id_onto_a_second_row() {
    let f = Fleet::new(&["alpha"]);
    f.list("alpha", "a|1|2|0|/tmp/a|%1\nb|1|2|0|/tmp/b|%2\n");
    f.pane("alpha", "a", IDLE);
    f.pane("alpha", "b", IDLE);
    f.agents(
        "alpha",
        r#"[{"sessionId":"aaa","name":"a","cwd":"/tmp/a"}]"#,
    );
    f.pass().await;
    let a = f.row("a", "alpha");
    assert_eq!(a.claude_session_id.as_deref(), Some("aaa"));

    // An agent row now names `b` with `a`'s conversation.
    f.agents(
        "alpha",
        r#"[{"sessionId":"aaa","name":"b","cwd":"/tmp/b"}]"#,
    );
    f.pass().await;
    let b = f.row("b", "alpha");
    assert_eq!(b.claude_session_id, None);
    assert!(f.conversations(b.id).is_empty());
    assert_eq!(
        f.row("a", "alpha").claude_session_id.as_deref(),
        Some("aaa")
    );
}

// ── 2. ghost lifecycle ──────────────────────────────────────────────────────

#[tokio::test]
async fn ghost_lifecycle_ghosts_unghosts_and_dismissed_rows_stay_gone() {
    let f = Fleet::new(&["alpha"]);
    f.agents("alpha", "[]\n");

    // Live.
    f.list("alpha", "s1|1|2|0|/tmp/s1\n");
    f.pass().await;
    let id = f.row("s1", "alpha").id;
    assert_eq!(
        f.session_row_events(),
        vec![format!("session:created:{id}")]
    );

    // Gone from tmux → ghost with lost_at.
    next_unix_second().await;
    f.list("alpha", "");
    let t = now_unix();
    f.pass().await;
    let g = f.row("s1", "alpha");
    assert_eq!(g.status, "ghost");
    assert!(g.lost_at.expect("ghosting stamps lost_at") >= t);
    assert_eq!(
        f.session_row_events(),
        vec![format!("session:updated:{id}")]
    );

    // Back in tmux → un-ghosted in place (same id, lost_at cleared). The
    // reviving pass must start in a later second than the loss: a ghost is
    // revived only by an observation strictly newer than its `lost_at`
    // (#170), and whole seconds are the resolution of both stamps.
    next_unix_second().await;
    f.list("alpha", "s1|1|3|0|/tmp/s1\n");
    f.pass().await;
    let u = f.row("s1", "alpha");
    assert_eq!((u.id, u.status.as_str(), u.lost_at), (id, "running", None));
    assert_eq!(
        f.session_row_events(),
        vec![format!("session:updated:{id}")]
    );

    // Gone again → ghost; the user dismisses it.
    next_unix_second().await;
    f.list("alpha", "");
    f.pass().await;
    assert_eq!(f.row("s1", "alpha").status, "ghost");
    f.session_row_events();
    dismiss_ghost_session(DismissGhostSessionArgs { session_id: id }, &f.store)
        .expect("dismiss a ghost");
    assert_eq!(f.session_row_events(), vec![format!("session:killed:{id}")]);
    assert!(f.try_row("s1", "alpha").is_none());

    // Later passes (session still absent) never bring it back.
    for _ in 0..2 {
        next_unix_second().await;
        f.pass().await;
        assert!(
            f.try_row("s1", "alpha").is_none(),
            "dismissed row resurrected"
        );
        assert!(f.session_row_events().is_empty());
    }
}

#[tokio::test]
async fn dismissing_a_ghost_reaps_its_session_events() {
    // `session_events` has no FK cascade, and `sessions.id` is a plain
    // INTEGER PRIMARY KEY (no AUTOINCREMENT), so the next session can reuse
    // the id. `Store::delete_session` (behind `dismiss_ghost_session`) must
    // reap the timeline or the new session inherits the dead one's.
    let f = Fleet::new(&["alpha"]);
    f.agents("alpha", "[]\n");
    f.list("alpha", "s1|1|2|0|/tmp/s1\n");
    f.pane("alpha", "s1", IDLE);
    f.pass().await;
    f.pane("alpha", "s1", WORKING);
    f.pass().await;
    let id = f.row("s1", "alpha").id;
    assert_eq!(f.timeline(id).len(), 1, "one status_change recorded");

    next_unix_second().await;
    f.list("alpha", "");
    f.pass().await;
    dismiss_ghost_session(DismissGhostSessionArgs { session_id: id }, &f.store).unwrap();
    assert_eq!(f.raw_event_count(id), 0, "dismissal must reap the timeline");

    f.list("alpha", "s2|5|6|0|/tmp/s2\n");
    f.pass().await;
    let s2 = f.row("s2", "alpha");
    assert!(
        f.timeline(s2.id).is_empty(),
        "a new session (id {} vs dismissed {id}) must not inherit a timeline",
        s2.id
    );
}

#[tokio::test]
async fn stale_probe_does_not_ghost_a_row_stamped_after_it_started() {
    // BE-3 through the real fan-out: alpha's batched `---FLEET:` probe
    // answers "no sessions" right away, but the SEPARATE `claude agents`
    // call that follows it is slow. While it is in flight, a concurrent
    // writer (standing in for `new_session`'s own single-host reconcile)
    // creates and stamps `fresh`. The stale pass must ghost the genuinely
    // stale `old` row but leave `fresh` alone.
    let f = Fleet::new(&["alpha"]);
    f.list("alpha", "");
    f.agents("alpha", "[]\n");
    {
        let s = f.store.lock().unwrap();
        s.upsert_session("old", "alpha", None, None, 1, 1, "running", None)
            .unwrap();
        s.mark_sessions_reconciled("alpha", &["old".to_string()], now_unix() - 10)
            .unwrap();
    }
    f.fake.on_host(
        "alpha",
        Match::script_contains("claude agents --json"),
        Reply::Hang {
            for_: Duration::from_millis(600),
        },
    );
    f.fake.clear_calls();
    let concurrent_create = async {
        // The probe has taken `started_at`, read the batched script (0
        // sessions), and is now blocked in `claude agents --json`.
        f.called("alpha", "claude agents --json").await;
        let s = f.store.lock().unwrap();
        s.upsert_session("fresh", "alpha", None, None, 1, 1, "running", None)
            .unwrap();
        let stamp = now_unix();
        s.mark_sessions_reconciled("alpha", &["fresh".to_string()], stamp)
            .unwrap();
        stamp
    };
    let (res, fresh_stamp) = tokio::join!(
        reconcile_sessions_with(&f.store, &f.deps),
        concurrent_create
    );
    res.expect("pass completes");
    assert_eq!(f.row("old", "alpha").status, "ghost", "stale row ghosted");
    let fresh = f.row("fresh", "alpha");
    assert_eq!(
        (fresh.status.as_str(), fresh.lost_at),
        ("running", None),
        "a row stamped after the probe started is not this probe's to ghost"
    );

    // A probe that starts in a later second is authoritative for it. Waited
    // for against `fresh`'s own stamp, not "a second after now": a wall
    // clock stepped back meanwhile (a WSL2 runner's Hyper-V time sync) would
    // otherwise start this pass in the stamp's second, where the guard
    // rightly protects the row (CI, 2026-12-03, on APOLLO).
    while now_unix() <= fresh_stamp {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    f.list("alpha", "");
    f.pass().await;
    assert_eq!(
        f.row("fresh", "alpha").status,
        "ghost",
        "fresh stamped {fresh_stamp}; this pass started at {:?}",
        f.deps.newest_written("alpha")
    );
}

// ── 3. bg agents ────────────────────────────────────────────────────────────

#[tokio::test]
async fn bg_agents_surface_prune_and_filter_unknown_statuses() {
    let f = Fleet::new(&["alpha"]);
    f.list("alpha", "work|1|2|0|/tmp/w\n");
    f.pane("alpha", "work", IDLE);
    // `work` has a tmux pane and a matching agent whose status is outside the
    // vocabulary; `nightly` and `report` are pane-less `claude --bg` agents.
    f.agents(
        "alpha",
        r#"[{"sessionId":"t1","name":"work","status":"awaiting_input","cwd":"/tmp/w"},
            {"sessionId":"bg1","name":"nightly","status":"working","cwd":"/tmp/bg"},
            {"sessionId":"bg2","name":"report","status":"completed","cwd":"/tmp/r"}]"#,
    );
    f.pass().await;

    let work = f.row("work", "alpha");
    assert_ne!(work.kind, "bg");
    assert_eq!(work.claude_session_id.as_deref(), Some("t1"));
    assert_eq!(
        work.claude_status.as_deref(),
        Some("idle"),
        "unknown agent status is dropped and the pane heuristic wins"
    );
    assert!(
        f.try_row("bg:t1", "alpha").is_none(),
        "matched agent is not bg"
    );
    let bg1 = f.row("bg:bg1", "alpha");
    assert_eq!((bg1.kind.as_str(), bg1.status.as_str()), ("bg", "running"));
    assert_eq!(bg1.claude_session_id.as_deref(), Some("bg1"));
    assert_eq!(bg1.claude_status.as_deref(), Some("working"));
    assert_eq!(bg1.idle_since, None);
    let bg2 = f.row("bg:bg2", "alpha");
    assert_eq!(bg2.claude_status.as_deref(), Some("completed"));
    assert!(bg2.idle_since.is_some(), "completed is an idle status");
    let bg1_id = bg1.id;

    // Pass 2: a known agent status is authoritative over the pane; both bg
    // agents are gone → ghosted (one-cycle grace), tmux row untouched.
    f.agents(
        "alpha",
        r#"[{"sessionId":"t1","name":"work","status":"working","cwd":"/tmp/w"}]"#,
    );
    f.pass().await;
    assert_eq!(
        f.row("work", "alpha").claude_status.as_deref(),
        Some("working"),
        "a vocabulary status from `claude agents` beats the pane"
    );
    for name in ["bg:bg1", "bg:bg2"] {
        let r = f.row(name, "alpha");
        assert_eq!(r.status, "ghost", "{name}");
        assert!(r.lost_at.is_some(), "{name}");
    }
    assert_eq!(f.row("work", "alpha").status, "running");

    // Pass 3: unknown status again → pane fallback; bg rows still absent →
    // hard-deleted.
    f.session_row_events();
    f.agents(
        "alpha",
        r#"[{"sessionId":"t1","name":"work","status":"thinking_hard","cwd":"/tmp/w"}]"#,
    );
    f.pass().await;
    assert_eq!(
        f.row("work", "alpha").claude_status.as_deref(),
        Some("idle")
    );
    assert!(f.try_row("bg:bg1", "alpha").is_none());
    assert!(f.try_row("bg:bg2", "alpha").is_none());
    assert!(
        f.session_row_events()
            .contains(&format!("session:killed:{bg1_id}")),
        "the prune is announced to the frontend"
    );
}

/// One unreachable `claude agents --json` (ssh 255) must not ghost a single
/// background row: the pruner is skipped, not fed an empty list.
#[tokio::test]
async fn a_failed_agents_call_does_not_ghost_bg_rows() {
    let f = Fleet::new(&["alpha"]);
    f.list("alpha", "");
    f.agents(
        "alpha",
        r#"[{"sessionId":"bg1","name":"nightly","status":"working","cwd":"/tmp/bg"}]"#,
    );
    f.pass().await;
    let before = {
        let s = f.store.lock().unwrap();
        s.list_sessions_for_host("alpha").unwrap()
    };
    assert!(
        !before.is_empty(),
        "the bg row exists after the first pass: {before:?}"
    );
    f.fake.on_host(
        "alpha",
        Match::script_contains("claude agents --json"),
        Reply::Unreachable,
    );
    f.pass().await;
    let after = {
        let s = f.store.lock().unwrap();
        s.list_sessions_for_host("alpha").unwrap()
    };
    assert_eq!(
        after.iter().filter(|r| r.status != "ghost").count(),
        before.len(),
        "no row was ghosted: {after:?}"
    );
}

#[tokio::test]
async fn bg_agent_with_unknown_status_is_not_stored_verbatim() {
    // bg rows (`reconcile_agent_rows` → `upsert_bg_session`) run the agent
    // status through `known_agent_status` like tmux rows, so an
    // out-of-vocabulary value never lands in `claude_status` and never
    // reaches the MCP/UI contract.
    let f = Fleet::new(&["alpha"]);
    f.list("alpha", "");
    f.agents(
        "alpha",
        r#"[{"sessionId":"bg9","name":"x","status":"awaiting_input","cwd":"/tmp/x"}]"#,
    );
    f.pass().await;
    let bg = f.row("bg:bg9", "alpha");
    assert_eq!(bg.kind, "bg");
    assert_eq!(
        bg.claude_status, None,
        "an unknown status must be dropped for bg rows too"
    );
}

// ── 4. multi-host ───────────────────────────────────────────────────────────

#[tokio::test]
async fn multi_host_pass_isolates_timeout_and_garbage_hosts_and_frees_the_gate() {
    let f = Fleet::new(&["alpha", "gamma", "delta"]);
    {
        let s = f.store.lock().unwrap();
        for (name, host) in [
            ("alpha-stale", "alpha"),
            ("gamma-old", "gamma"),
            ("delta-old", "delta"),
        ] {
            s.upsert_session(name, host, None, None, 1, 1, "running", None)
                .unwrap();
        }
    }
    f.fake.set_wall_clock(Duration::from_millis(150));
    // alpha: healthy tmux, garbage agents JSON (degrades to "no agents").
    f.list("alpha", "alpha-live|1700000000|1700000100|0|/tmp/a\n");
    f.agents("alpha", "{\"not\": json at all\n");
    f.pane("alpha", "alpha-live", IDLE);
    // gamma: ssh black-holes; the ssh wall clock (E_SSH_TIMEOUT) gets us out.
    f.fake.hanging("gamma");
    // delta: every command exits non-zero with binary junk.
    f.fake.on_host(
        "delta",
        Match::Any,
        Reply::Exit {
            code: 1,
            stdout: b"\x1b[31m%%\xff\xfe segfault \x00 garbage\n".to_vec(),
            stderr: b"??".to_vec(),
        },
    );

    // Preconditions: the failure modes are what the test claims they are.
    let gamma_err = RemoteTmux {
        client: f.fake.clone(),
        host: "gamma".to_string(),
    }
    .list_sessions()
    .await
    .unwrap_err();
    assert_eq!(gamma_err.code, "E_SSH_TIMEOUT");
    let delta_err = RemoteTmux {
        client: f.fake.clone(),
        host: "delta".to_string(),
    }
    .list_sessions()
    .await
    .unwrap_err();
    assert_eq!(delta_err.code, "E_TMUX");
    f.fake.clear_calls();

    let gamma_before = f.row("gamma-old", "gamma");
    let delta_before = f.row("delta-old", "delta");
    f.session_row_events();

    // The pass runs through the real gate entry point (`run_full_reconcile`).
    // A second call made while the first is in flight (gamma's probe is
    // hanging on the ssh wall clock) must not queue a second pass.
    let gate = ReconcileGate::new();
    assert!(!gate.is_fresh(Duration::from_secs(60)));
    let concurrent = async {
        f.called("gamma", "list-sessions").await;
        run_full_reconcile_for_test(&f.store, &f.deps, &gate).await
    };
    let start = std::time::Instant::now();
    let (first, second) = tokio::join!(
        run_full_reconcile_for_test(&f.store, &f.deps, &gate),
        concurrent
    );
    let elapsed = start.elapsed();
    assert!(first.expect("the pass completes"), "a free gate runs");
    assert!(
        !second.expect("a skipped call is not an error"),
        "a concurrent call is skipped while a pass runs"
    );
    assert_eq!(gate.passes(), 1, "only the completed pass is counted");
    assert!(gate.is_fresh(Duration::from_secs(60)));
    assert!(
        gate.try_begin().is_some(),
        "gate released after a pass with erroring probes"
    );
    assert!(
        elapsed < Duration::from_secs(3),
        "bounded by the ssh wall clock, not the 5 s probe cap: {elapsed:?}"
    );

    // Reachability.
    assert!(f.reachable("local"));
    assert!(f.reachable("alpha"));
    assert!(!f.reachable("gamma"), "timed out → unreachable");
    assert!(!f.reachable("delta"), "unparseable failure → unreachable");

    // Only alpha's rows changed.
    assert_eq!(f.row("gamma-old", "gamma"), gamma_before);
    assert_eq!(f.row("delta-old", "delta"), delta_before);
    let live = f.row("alpha-live", "alpha");
    assert_eq!(live.status, "running");
    assert_eq!(live.claude_status.as_deref(), Some("idle"));
    assert_eq!(
        live.claude_session_id, None,
        "garbage agents JSON → no match"
    );
    let stale = f.row("alpha-stale", "alpha");
    assert_eq!(stale.status, "ghost");
    let mut touched: Vec<i64> = f
        .session_row_events()
        .iter()
        .map(|e| e.rsplit(':').next().unwrap().parse().unwrap())
        .collect();
    touched.sort_unstable();
    touched.dedup();
    let mut expected = vec![live.id, stale.id];
    expected.sort_unstable();
    assert_eq!(touched, expected, "row events only for alpha's rows");
    for id in [gamma_before.id, delta_before.id] {
        assert_eq!(f.raw_event_count(id), 0);
    }
    // A failed probe never fans out into a separate `claude agents` call:
    // exactly the one batched `---FLEET:` script is sent (its own literal
    // text always names `capture-pane`, whether or not any session existed
    // to capture — the loop that would run it simply iterates zero times
    // on the real host), and nothing more.
    for host in ["gamma", "delta"] {
        assert_eq!(f.fake.calls_for(host).len(), 1, "{host}");
    }
}

#[tokio::test]
async fn a_failed_full_pass_is_not_marked_fresh_and_frees_the_gate() {
    let f = Fleet::new(&[]);
    // Poison the store mutex so the pass fails at its first lock.
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = f.store.lock().unwrap();
        panic!("poison the store mutex");
    }));
    assert!(f.store.is_poisoned());
    let gate = ReconcileGate::new();
    let err = run_full_reconcile_for_test(&f.store, &f.deps, &gate)
        .await
        .expect_err("a poisoned store fails the pass");
    assert_eq!(err.code, crate::ipc_error::IpcError::lock().code);
    assert!(
        !gate.is_fresh(Duration::from_secs(60)),
        "a failed pass must not make the fleet look fresh"
    );
    assert_eq!(gate.passes(), 0);
    assert!(gate.try_begin().is_some(), "a failed pass frees the gate");
}

#[tokio::test]
async fn garbage_list_output_with_exit_zero_does_not_ghost_host_rows() {
    // A success exit whose stdout is not the `-F` format at all (a tmux
    // wrapper/alias, a banner-only reply, a version whose format vars
    // differ) must not read as "the host has no sessions" — the reconcile
    // would ghost (then delete) all of them. `list_sessions` returns E_TMUX
    // and the host counts as unreachable for the pass.
    let f = Fleet::new(&["delta"]);
    {
        let s = f.store.lock().unwrap();
        s.upsert_session("delta-old", "delta", None, None, 1, 1, "running", None)
            .unwrap();
    }
    f.list(
        "delta",
        "Welcome to delta!\nsession list unavailable: ???\n",
    );
    f.agents("delta", "[]\n");
    let before = f.row("delta-old", "delta");
    f.pass().await;
    assert_eq!(
        f.row("delta-old", "delta").status,
        before.status,
        "unparseable list output is not evidence the sessions are gone"
    );
    assert!(!f.reachable("delta"), "unparseable output → unreachable");
}

// ── 5. hub.local_host opt-out ───────────────────────────────────────────────

#[tokio::test]
async fn reconcile_without_local_host_never_creates_or_probes_local() {
    let f = Fleet::new_without_local(&["mefistos"]);
    f.list("mefistos", "");
    reconcile_sessions_with(&f.store, &f.deps).await.unwrap();
    let hosts = f.store.lock().unwrap().list_hosts().unwrap();
    assert!(
        hosts.iter().all(|h| h.alias != "local"),
        "no local row: {hosts:?}"
    );
    assert!(
        f.fake.calls().iter().all(|c| c.host != "local"),
        "local must never be probed"
    );
    assert!(f.reachable("mefistos"));
}

#[tokio::test]
async fn reconcile_without_local_host_skips_a_copied_local_row() {
    // A state.db copied from a desktop carries a `local` row; the daemon
    // leaves it alone and never probes it.
    let f = Fleet::new_without_local(&["local", "mefistos"]);
    f.list("mefistos", "");
    reconcile_sessions_with(&f.store, &f.deps).await.unwrap();
    assert!(f.fake.calls().iter().all(|c| c.host != "local"));
    let hosts = f.store.lock().unwrap().list_hosts().unwrap();
    assert!(
        hosts.iter().any(|h| h.alias == "local"),
        "the copied local row is left alone, not deleted: {hosts:?}"
    );
}

#[tokio::test]
async fn reconcile_one_host_refuses_local_when_hub_local_host_is_off() {
    // A state.db copied from a desktop carries a `local` row; a single-host
    // reconcile for it (e.g. after a mutation) must refuse instead of
    // probing the local machine.
    let f = Fleet::new_without_local(&["local", "mefistos"]);
    let err = reconcile_one_host_with_for_test(&f.store, &f.deps, "local")
        .await
        .unwrap_err();
    assert_eq!(err.code, codes::E_NOTFOUND);
    assert!(f.fake.calls_for("local").is_empty());
}

// ── 5. ownership: a reconcile pass never names an owner ─────────────────────

/// Multi-user M1, T5 and its review. `new_session` inserts no row of its own:
/// it starts tmux and lets the reconcile upsert create the row — the SAME
/// statement that creates a row for a session somebody started by hand (spec
/// §3.1 / §3.2). The mechanism that used to tell the two apart at the moment
/// of writing was a name-keyed owner intent, and it is deleted: a tmux name is
/// not an identity.
///
/// So BOTH rows land `unclaimed`, which is the safe holding state (spec §4.3)
/// and not a guess, and the create's owner is written afterwards against the
/// row id. This drives the race the intent existed for — the FULL pass (the
/// background tick) inserts the row before the create path's own single-host
/// pass gets there, `reconcile_one_host` being deliberately ungated against
/// the tick — and the answer is the same either way.
#[tokio::test]
async fn every_row_a_reconcile_pass_inserts_is_nobodys() {
    let f = Fleet::new(&["alpha"]);
    let ann = {
        let s = f.store.lock().unwrap();
        s.create_person("ann", None).unwrap().id
    };
    // `dev-o-r` is the session ann is creating through fleet; `by-hand` is one
    // somebody started on the host themselves. One statement inserts both.
    f.list(
        "alpha",
        "dev-o-r|1|2|0|/tmp/w|%3\nby-hand|1|2|0|/tmp/h|%4\n",
    );
    f.agents("alpha", "[]\n");

    f.pass().await;
    for name in ["dev-o-r", "by-hand"] {
        let row = f.row(name, "alpha");
        assert_eq!(
            row.owner_person_id, None,
            "{name}: a reconcile pass must name no owner"
        );
        assert_eq!(row.visibility, crate::store::VISIBILITY_UNCLAIMED);
    }

    // The create path's own pass, second: still nobody's.
    reconcile_one_host_with_for_test(&f.store, &f.deps, "alpha")
        .await
        .unwrap();
    let row = f.row("dev-o-r", "alpha");
    assert_eq!(row.owner_person_id, None);

    // What `finalize_new_session` then does, and the ONE mechanism that
    // stamps an owner: keyed on the row id, so it cannot reach `by-hand`.
    {
        let s = f.store.lock().unwrap();
        assert!(s.claim_if_unclaimed(row.id, Some(ann)).unwrap());
    }
    let owned = f.row("dev-o-r", "alpha");
    assert_eq!(owned.owner_person_id, Some(ann));
    assert_eq!(owned.visibility, crate::store::VISIBILITY_PRIVATE);
    assert_eq!(f.row("by-hand", "alpha").owner_person_id, None);

    // And no later pass moves either row.
    f.pass().await;
    f.pass().await;
    assert_eq!(f.row("dev-o-r", "alpha").owner_person_id, Some(ann));
    assert_eq!(
        f.row("dev-o-r", "alpha").visibility,
        crate::store::VISIBILITY_PRIVATE
    );
    assert_eq!(f.row("by-hand", "alpha").owner_person_id, None);
}

/// **The hole the intent kept re-opening, now closed by construction.** Person
/// B asks to start a session named after person A's existing `unclaimed` row.
/// With the intent, the upsert's `COALESCE(owner_person_id, ?28)` on its
/// `DO UPDATE` branch stamped B onto A's row on the very next pass —
/// deterministically, no race — and whether B's create then succeeded or
/// failed made no difference.
///
/// There is nothing left to drive: no call can file such a statement, so the
/// test asserts the consequence. The row stays nobody's through any number of
/// passes, and `new_session` refuses the name outright rather than reaching
/// the row at all (`reject_adoptable_session_name`, pinned in
/// `lifecycle_tests`).
#[tokio::test]
async fn naming_an_existing_unclaimed_row_never_acquires_it() {
    let f = Fleet::new(&["alpha"]);
    f.list("alpha", "theirs|1|2|0|/tmp/w|%3\n");
    f.agents("alpha", "[]\n");
    f.pass().await;
    let before = f.row("theirs", "alpha");
    assert_eq!(before.owner_person_id, None);
    assert_eq!(before.visibility, crate::store::VISIBILITY_UNCLAIMED);

    // Everything bob's `new_session { name: "theirs" }` could do to the store
    // before touching tmux — which is now exactly one thing: be refused.
    {
        let s = f.store.lock().unwrap();
        let _bob = s.create_person("bob", None).unwrap().id;
        let err = crate::service::sessions::reject_adoptable_session_name(&s, "alpha", "theirs")
            .expect_err("a name with a row must be refused, not adopted");
        assert_eq!(err.code, codes::E_EXISTS);
    }

    for _ in 0..3 {
        f.pass().await;
    }
    let after = f.row("theirs", "alpha");
    assert_eq!(
        after.owner_person_id, None,
        "asking to start a session under an unclaimed row's name must not claim it: {after:?}"
    );
    assert_eq!(after.visibility, crate::store::VISIBILITY_UNCLAIMED);
    assert_eq!(after.id, before.id, "still the same row");
}

/// The case the last guard could not reach: a tmux session that is LIVE on the
/// host and has no `sessions` row yet. `reserve_session_owner`'s final form
/// refused a name that already had a row, which is precisely no help here —
/// there is no row to find, so the intent stood, and the pass that discovered
/// the hand-started session inserted it as the asking person's.
///
/// Now the discovery is one statement with no owner in it, so being named
/// changes nothing about the row.
#[tokio::test]
async fn a_live_tmux_session_with_no_row_does_not_become_somebodys_by_being_named() {
    let f = Fleet::new(&["alpha"]);
    let bob = {
        let s = f.store.lock().unwrap();
        s.create_person("bob", None).unwrap().id
    };
    // Nothing has reconciled yet: `by-hand` is live on the host, fleet has no
    // row for it, and bob asks for a session of that name. Nothing he can do
    // leaves a statement about the name behind.
    {
        let s = f.store.lock().unwrap();
        assert!(
            s.get_session("by-hand", "alpha").unwrap().is_none(),
            "the premise: no row yet, so the row-exists guard is no guard"
        );
    }
    // The one thing his create path writes about the name — the kill memory,
    // which says nothing about ownership. It takes the lock itself, so the
    // guard above is dropped first (`std::sync::Mutex` is not reentrant).
    crate::service::sessions::record_tmux_created(&f.store, "alpha", "by-hand");
    f.list("alpha", "by-hand|1|2|0|/tmp/h|%4\n");
    f.agents("alpha", "[]\n");
    f.pass().await;
    let row = f.row("by-hand", "alpha");
    assert_eq!(
        row.owner_person_id, None,
        "a live session fleet did not start is nobody's, however it was named: {row:?}"
    );
    assert_eq!(row.visibility, crate::store::VISIBILITY_UNCLAIMED);
    let _ = bob;
}

/// Two creates of ONE name, in flight together. The intent was a map with one
/// slot per `(host, name)`, so the second reservation overwrote the first and
/// whichever pass ran next stamped the LAST writer onto the row — ann's
/// session coming up owned by bob, or the reverse, by nothing more than
/// timing.
///
/// Against a row id there is no slot to overwrite: the row is claimed once,
/// and the loser's claim is REFUSED rather than silently applied, so its
/// create fails instead of handing back a session that is not its caller's.
#[tokio::test]
async fn two_concurrent_creates_of_one_name_do_not_cross_stamp() {
    let f = Fleet::new(&["alpha"]);
    let (ann, bob) = {
        let s = f.store.lock().unwrap();
        (
            s.create_person("ann", None).unwrap().id,
            s.create_person("bob", None).unwrap().id,
        )
    };
    f.list("alpha", "dev-o-r|1|2|0|/tmp/w|%3\n");
    f.agents("alpha", "[]\n");
    f.pass().await;
    let row = f.row("dev-o-r", "alpha");
    assert_eq!(row.owner_person_id, None);

    {
        let s = f.store.lock().unwrap();
        // ann's create finalises first.
        assert!(s.claim_if_unclaimed(row.id, Some(ann)).unwrap());
        // bob's arrives second and is refused outright — the row is not his,
        // and his `new_session` fails with it (`finalize_new_session` uses
        // `?`).
        let err = s
            .claim_if_unclaimed(row.id, Some(bob))
            .expect_err("the second claim on one row must be refused");
        assert_eq!(err.code, codes::E_FORBIDDEN);
    }

    let after = f.row("dev-o-r", "alpha");
    assert_eq!(after.owner_person_id, Some(ann), "no cross-stamp");
    assert_eq!(after.visibility, crate::store::VISIBILITY_PRIVATE);
    // Order-independent: the same two calls the other way round claim for bob
    // and refuse ann. What must never happen is the row changing hands.
    f.pass().await;
    assert_eq!(f.row("dev-o-r", "alpha").owner_person_id, Some(ann));
}

/// One wedged host used to hold the whole pass — and the tick, and every
/// other host's rows — for `HOST_PROBE_TIMEOUT`. With a pass budget the pass
/// completes without it, the next pass leaves it alone while its probe is
/// still running, and its result (and a fresh probe) land once it answers.
#[tokio::test]
async fn a_single_host_reconcile_outdates_a_parked_late_probe() {
    // A full pass parks a slow host's probe as late; `new_session`'s own
    // single-host reconcile then writes a newer view of that host. The late
    // probe, written at the next pass's start, must not put the older view
    // back: the single-host write is recorded as the newest for the host.
    let (f, _) = parked_late_probe_then(true).await;
    let row = f.row("job", "slow");
    assert_eq!(row.status, "running", "the late probe was skipped: {row:?}");
    assert!(f.reachable("slow"));
}

/// The control for the test above: with no newer write, the same late probe
/// IS written at the next pass's start — so that test's assertions would see
/// it if the skip broke. Only that write can stamp `slow`: the first pass
/// parked it unwritten and the drain pass's own probe hangs past its budget.
#[tokio::test]
async fn a_parked_late_probe_is_written_when_nothing_newer_was() {
    let (f, parked_from) = parked_late_probe_then(false).await;
    let newest = f
        .deps
        .newest_written("slow")
        .expect("the drain pass wrote the late probe");
    assert!(
        (parked_from..=now_unix()).contains(&newest),
        "the stamp is the parked probe's start ({parked_from}..): {newest}"
    );
    let probe_view = (
        f.try_row("job", "slow").map(|r| r.status),
        f.reachable("slow"),
    );
    assert_ne!(
        probe_view,
        (Some("running".to_string()), true),
        "the late probe's (empty) view lands"
    );
}

/// Park `slow`'s probe as late (it hangs past the pass budget, then answers
/// with nothing), optionally run a single-host reconcile of `slow` in a
/// later second while it is parked, wait for the late probe to answer, and
/// run the pass that drains it — with that pass's own fresh probe of `slow`
/// hanging too, so whatever it finds is not written in that pass. The
/// single-host write must record itself as `slow`'s newest. Returns the unix
/// second before the parked probe started.
async fn parked_late_probe_then(single_host: bool) -> (Fleet, i64) {
    let mut f = Fleet::new(&["slow"]);
    f.deps = f.deps.with_pass_budget(Duration::from_millis(100));
    f.list("slow", "job|1|2|0|/tmp/j|%4\n");
    f.pane("slow", "job", IDLE);
    f.fake.on_host_once(
        "slow",
        Match::script_contains("---FLEET:end"),
        Reply::Hang {
            for_: Duration::from_millis(400),
        },
    );
    let parked_from = now_unix();
    f.pass().await;
    assert!(f.deps.probe_in_flight("slow"));
    assert_eq!(f.deps.newest_written("slow"), None, "nothing written yet");

    if single_host {
        next_unix_second().await;
        let before = now_unix();
        reconcile_one_host_with_for_test(&f.store, &f.deps, "slow")
            .await
            .unwrap();
        let newest = f.deps.newest_written("slow").expect("stamped");
        assert!(newest >= before, "the single-host write is the newest");
        let row = f.row("job", "slow");
        assert_eq!(row.status, "running", "{row:?}");
        assert!(f.reachable("slow"));
    }

    // Wait out the late probe, then hang the drain pass's own fresh probe.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while f.deps.probe_in_flight("slow") {
        assert!(std::time::Instant::now() < deadline, "late probe answered");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    f.fake.on_host_once(
        "slow",
        Match::script_contains("---FLEET:end"),
        Reply::Hang {
            for_: Duration::from_secs(3),
        },
    );
    f.pass().await;
    (f, parked_from)
}

#[tokio::test]
async fn a_slow_host_does_not_hold_the_pass_or_the_next_one() {
    let mut f = Fleet::new(&["alpha", "slow"]);
    f.deps = f.deps.with_pass_budget(Duration::from_millis(100));
    f.list("alpha", "work|1|2|0|/tmp/w|%3\n");
    f.pane("alpha", "work", IDLE);
    f.list("slow", "job|1|2|0|/tmp/j|%4\n");
    f.pane("slow", "job", IDLE);
    // A wide gap between the hang and the bound (review 23b w19-5): a
    // 250 ms margin for a whole pass with store writes failed on a loaded
    // box. A pass that waited for the host would take the full 3 s.
    f.fake.on_host_once(
        "slow",
        Match::script_contains("---FLEET:end"),
        Reply::Hang {
            for_: Duration::from_secs(3),
        },
    );

    let started = std::time::Instant::now();
    f.pass().await;
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "the pass did not wait for the slow host: {:?}",
        started.elapsed()
    );
    assert!(
        f.try_row("work", "alpha").is_some(),
        "the fast host is written"
    );
    assert!(
        f.try_row("job", "slow").is_none(),
        "the slow one is not, yet"
    );
    assert!(f.deps.probe_in_flight("slow"));

    // While its probe still runs, the next pass leaves the host alone.
    let calls = f.fake.calls_for("slow").len();
    f.pass().await;
    assert_eq!(
        f.fake.calls_for("slow").len(),
        calls,
        "not probed twice at once"
    );

    // Once it answered, the next pass writes it and probes it again.
    tokio::time::sleep(Duration::from_millis(3_100).saturating_sub(started.elapsed())).await;
    assert!(!f.deps.probe_in_flight("slow"));
    f.pass().await;
    assert!(
        f.try_row("job", "slow").is_some(),
        "the host is back in the pass"
    );
}
